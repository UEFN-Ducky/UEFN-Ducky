//! Portable runtimes for sandboxes (`backend/sandbox/runtimes.py`): Node, uv (and Python
//! through it), Git. Pinned versions, each zip checked against its publisher's SHA-256 before
//! it is unpacked into the one shared folder (`tools/sandbox`) every sandbox's PATH includes.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::{fetch, paths};

pub struct Runtime {
    pub name: &'static str,
    pub version: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub folder: &'static str,
    pub strip: &'static str,
    pub check: &'static str,
}

pub const RUNTIMES: [Runtime; 3] = [
    Runtime {
        name: "node",
        version: "24.21.0",
        url: "https://nodejs.org/dist/v24.21.0/node-v24.21.0-win-x64.zip",
        sha256: "158f7685b44de51f6c0df1d153526cbcd3e1bc739a8dfc607721cef75de9e541",
        folder: "node-24.21.0",
        strip: "node-v24.21.0-win-x64",
        check: "node.exe",
    },
    Runtime {
        name: "uv",
        version: "0.12.23",
        url: "https://github.com/astral-sh/uv/releases/download/0.12.23/uv-x86_64-pc-windows-msvc.zip",
        sha256: "75d05de6762778c31ee183398de7dd15093fad0ed90b1f236d8205ea5ec00c90",
        folder: "uv-0.12.23",
        strip: "",
        check: "uv.exe",
    },
    Runtime {
        name: "git",
        version: "2.56.0.2",
        url: "https://github.com/git-for-windows/git/releases/download/v2.56.0.windows.2/MinGit-2.56.0.2-64-bit.zip",
        sha256: "da35e72aa21c005a5a0d298cfbae110bc1609a815730ea0dde84b01a1b3cd3be",
        folder: "git-2.56.0.2",
        strip: "",
        check: "cmd/git.exe",
    },
];
pub const PYTHON_VERSION: &str = "3.12";
static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The newest uv-installed Python, or "". Call from `spawn_blocking`.
#[allow(clippy::disallowed_methods)]
pub fn python_exe() -> String {
    let mut found: Vec<PathBuf> = std::fs::read_dir(paths::tools_root().join("uv-python"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("cpython-"))
        .map(|entry| entry.path().join("python.exe"))
        .filter(|exe| exe.is_file())
        .collect();
    found.sort();
    found.pop().map(|exe| exe.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Runtimes ready now: name to folder. Call from `spawn_blocking`.
#[allow(clippy::disallowed_methods)]
pub fn installed() -> Map<String, Value> {
    let base = paths::tools_root();
    let mut out = Map::new();
    for spec in &RUNTIMES {
        if base.join(spec.folder).join(spec.check).is_file() {
            out.insert(spec.name.into(), json!(base.join(spec.folder).to_string_lossy()));
        }
    }
    let python = python_exe();
    if !python.is_empty() {
        out.insert("python".into(), json!(python));
    }
    out
}

/// Unpack `archive` into `dest` (through `dest.part`), refusing any entry that would land
/// outside it; `strip` is the one top folder to lift out.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn unzip(archive: &Path, dest: &Path, strip: &str) -> Result<(), String> {
    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(".part");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|error| error.to_string())?;
    let file = std::fs::File::open(archive).map_err(|error| error.to_string())?;
    let mut package = zip::ZipArchive::new(file).map_err(|error| error.to_string())?;
    for at in 0..package.len() {
        let entry = package.by_index(at).map_err(|error| error.to_string())?;
        if entry.enclosed_name().is_none() {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(format!("unsafe path in the archive: {}", entry.name()));
        }
    }
    package.extract(&tmp).map_err(|error| error.to_string())?;
    let src = if strip.is_empty() { tmp.clone() } else { tmp.join(strip) };
    if dest.exists() {
        let _ = std::fs::remove_dir_all(dest);
    }
    std::fs::rename(&src, dest).map_err(|error| error.to_string())?;
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

/// Make `runtime` (node, uv, python, git) ready; does nothing when it already is.
pub async fn setup(runtime: &str) -> Value {
    let name = runtime.trim().to_lowercase();
    if name == "python" {
        let uv = setup_zip("uv").await;
        if uv["ok"] != true {
            return uv;
        }
        let found = tokio::task::spawn_blocking(python_exe).await.unwrap_or_default();
        if !found.is_empty() {
            return json!({"ok": true, "runtime": "python", "path": found, "already": true});
        }
        let uv_exe = Path::new(uv["path"].as_str().unwrap_or_default()).join("uv.exe");
        let mut command = tokio::process::Command::new(uv_exe);
        command
            .args(["python", "install", PYTHON_VERSION])
            .env("UV_PYTHON_INSTALL_DIR", paths::tools_root().join("uv-python"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let said = match tokio::time::timeout(Duration::from_secs(900), command.output()).await {
            Ok(Ok(out)) if out.status.success() => String::new(),
            Ok(Ok(out)) => {
                let (err, out) = (String::from_utf8_lossy(&out.stderr).into_owned(), String::from_utf8_lossy(&out.stdout).into_owned());
                if !err.is_empty() { err } else if !out.is_empty() { out } else { "uv python install failed".into() }
            }
            Ok(Err(error)) => error.to_string(),
            Err(_) => "uv python install took longer than 900 s".into(),
        };
        let found = tokio::task::spawn_blocking(python_exe).await.unwrap_or_default();
        if !said.is_empty() || found.is_empty() {
            let said = if said.is_empty() { "uv python install failed".to_string() } else { said };
            let said = said.trim();
            return json!({"ok": false, "error": said.chars().skip(said.chars().count().saturating_sub(800)).collect::<String>()});
        }
        return json!({"ok": true, "runtime": "python", "path": found, "version": PYTHON_VERSION});
    }
    setup_zip(&name).await
}

/// One of [`RUNTIMES`], from its pinned zip.
async fn setup_zip(name: &str) -> Value {
    let Some(spec) = RUNTIMES.iter().find(|spec| spec.name == name) else {
        return json!({"ok": false, "error": "runtime must be node, python, uv or git."});
    };
    if !cfg!(windows) {
        return json!({"ok": false, "error": "Portable runtimes are set up on Windows only."});
    }
    let base = paths::tools_root();
    let folder = base.join(spec.folder);
    let _held = LOCK.lock().await;
    let probe = folder.join(spec.check);
    #[allow(clippy::disallowed_methods)] // a blocking thread
    let ready = tokio::task::spawn_blocking(move || probe.is_file()).await.unwrap_or(false);
    if ready {
        return json!({"ok": true, "runtime": name, "path": folder.to_string_lossy(), "version": spec.version, "already": true});
    }
    let archive = base.join(format!("{}.zip", spec.folder));
    let got = fetch::download(spec.url, &archive, 300 * 1024 * 1024, spec.sha256, 1800.0).await;
    let (zip_at, dest, strip) = (archive.clone(), folder.clone(), spec.strip);
    let unpacked = match got {
        Ok(got) => tokio::task::spawn_blocking(move || unzip(&zip_at, &dest, strip)).await.map_err(|error| error.to_string()).and_then(|done| done).map(|()| got),
        Err(error) => Err(error),
    };
    #[allow(clippy::disallowed_methods)] // a blocking thread
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(archive)).await;
    match unpacked {
        Ok(got) => json!({"ok": true, "runtime": name, "path": folder.to_string_lossy(), "version": spec.version, "sha256": got["sha256"]}),
        Err(error) => json!({"ok": false, "error": format!("Setting up {name} failed: {error}")}),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::io::Write;

    fn archive(dir: &Path, entries: &[&str]) -> PathBuf {
        let path = dir.join("a.zip");
        let mut out = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        for name in entries {
            out.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            out.write_all(b"x").unwrap();
        }
        out.finish().unwrap();
        path
    }

    #[test]
    fn a_zip_unpacks_with_its_top_folder_lifted_and_never_outside() {
        let dir = std::env::temp_dir().join(format!("ducky-runtimes-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = archive(&dir, &["top/bin/tool.exe"]);
        unzip(&good, &dir.join("tool"), "top").unwrap();
        assert!(dir.join("tool/bin/tool.exe").is_file());
        let bad = archive(&dir, &["../evil.txt"]);
        assert_eq!(unzip(&bad, &dir.join("bad"), "").unwrap_err(), "unsafe path in the archive: ../evil.txt");
        assert!(!dir.join("evil.txt").exists() && !dir.join("bad").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn unknown_runtimes_are_refused() {
        assert_eq!(setup("ruby").await["error"], "runtime must be node, python, uv or git.");
    }
}

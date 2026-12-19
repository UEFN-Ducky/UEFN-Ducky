//! The built panel page is whole, and this release's panel comes back when an installed
//! file is missing or damaged (`frontend/ui_web/panel_dist.py`, `panel_assets.py`).
//!
//! A release carries `panel-dist.zip` beside the panel: stored (not deflated), so the
//! installer's solid stream finds the same bytes and the copy costs nothing to download.

#![allow(clippy::disallowed_methods)] // sync file work only: async callers wrap it in spawn_blocking

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::{json, Value};
use sha1::{Digest, Sha1};

static ASSET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:src|href)=["'](\./[^"']+)["']"#).unwrap());
/// Panels rebuilt from the archive this run, by the installed folder they stand in for.
static RECOVERED: LazyLock<Mutex<HashMap<PathBuf, PathBuf>>> = LazyLock::new(Mutex::default);

/// `root / "a/b.js"` with this system's separators, as Python's `Path` joins it.
fn under(root: &Path, rel: &str) -> PathBuf {
    rel.split('/').filter(|part| !part.is_empty()).fold(root.to_path_buf(), |path, part| path.join(part))
}

/// `verify_panel_dist`: `index.html` is there and every `./` asset it names is on disk.
pub fn verify_panel_dist(dist: &Path) -> Result<(), String> {
    let index = dist.join("index.html");
    let text = std::fs::read_to_string(&index).map_err(|_| format!("Panel dist missing: {}", index.display()))?;
    for found in ASSET.captures_iter(&text) {
        let rel = found[1].trim_start_matches("./");
        let asset = under(dist, rel);
        if !asset.is_file() {
            return Err(format!(
                "Panel build incomplete: index.html references {rel} but file is missing at {}. Run: cd ducky_app/frontend/ui_web/web && npm run build",
                asset.display()
            ));
        }
    }
    Ok(())
}

/// zlib's CRC-32 (the one zip entries carry).
fn crc32(crc: u32, data: &[u8]) -> u32 {
    static TABLE: LazyLock<[u32; 256]> = LazyLock::new(|| {
        let mut table = [0u32; 256];
        for (n, slot) in table.iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            }
            *slot = c;
        }
        table
    });
    !data.iter().fold(!crc, |c, byte| TABLE[((c ^ u32::from(*byte)) & 0xFF) as usize] ^ (c >> 8))
}

/// One archive entry: its name, size and CRC.
struct Entry {
    name: String,
    size: u64,
    crc: u32,
}

/// `_entries`: every entry is a plain relative file, once, and `index.html` is one of them.
fn entries(bundle: &mut zip::ZipArchive<File>) -> Result<Vec<Entry>, String> {
    let mut out: Vec<Entry> = Vec::new();
    for i in 0..bundle.len() {
        let entry = bundle.by_index_raw(i).map_err(|e| e.to_string())?;
        let name = entry.name().map_err(|e| e.to_string())?.to_string();
        let symlink = entry.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000);
        let bad = entry.is_dir()
            || name.starts_with('/')
            || name.split('/').any(|part| part == "..")
            || name.contains('\\')
            || name.contains(':')
            || out.iter().any(|seen| seen.name == name)
            || symlink;
        if bad {
            return Err(format!("Invalid panel archive entry: {name}"));
        }
        out.push(Entry { name, size: entry.size(), crc: entry.crc32() });
    }
    if !out.iter().any(|entry| entry.name == "index.html") {
        return Err("Panel recovery archive has no index.html".into());
    }
    Ok(out)
}

/// `_matches`: every installed file has its entry's size and CRC.
fn matches(root: &Path, entries: &[Entry]) -> bool {
    entries.iter().all(|entry| {
        let path = under(root, &entry.name);
        let Ok(meta) = path.metadata() else { return false };
        if meta.len() != entry.size {
            return false;
        }
        let Ok(mut file) = File::open(&path) else { return false };
        let (mut crc, mut chunk) = (0u32, vec![0u8; 1024 * 1024]);
        loop {
            match file.read(&mut chunk) {
                Ok(0) => break crc == entry.crc,
                Ok(n) => crc = crc32(crc, &chunk[..n]),
                Err(_) => break false,
            }
        }
    })
}

/// `testzip`: every entry reads back whole (the zip reader checks each one's CRC).
fn test_zip(bundle: &mut zip::ZipArchive<File>) -> bool {
    (0..bundle.len()).all(|i| bundle.by_index(i).is_ok_and(|mut entry| std::io::copy(&mut entry, &mut std::io::sink()).is_ok()))
}

fn open(archive: &Path) -> Result<zip::ZipArchive<File>, String> {
    zip::ZipArchive::new(File::open(archive).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

/// `create_panel_archive`: the built panel as a stored zip, in name order.
pub fn create_panel_archive(dist: &Path, archive: &Path) -> Result<(), String> {
    verify_panel_dist(dist)?;
    let mut files = Vec::new();
    let mut folders = vec![dist.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).map_err(|e| e.to_string())?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else if path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut bundle = zip::ZipWriter::new(File::create(archive).map_err(|e| e.to_string())?);
    let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for path in files {
        let rel = path.strip_prefix(dist).map_err(|e| e.to_string())?.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
        bundle.start_file(rel, stored).map_err(|e| e.to_string())?;
        bundle.write_all(&std::fs::read(&path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    }
    bundle.finish().map_err(|e| e.to_string())?;
    Ok(())
}

/// `verify_bundled_panel`: the release gate, every installed file matches the archive.
pub fn verify_bundled_panel(root: &Path, archive: &Path) -> Result<(), String> {
    verify_panel_dist(root)?;
    let mut bundle = open(archive)?;
    let entries = entries(&mut bundle)?;
    if !test_zip(&mut bundle) || !matches(root, &entries) {
        return Err("Packaged panel differs from its recovery archive".into());
    }
    Ok(())
}

/// `check_installed_panel`: the headless installer gate. Writes `{ok}` or `{ok, error}` to
/// `output`; the exit code is 0 when the panel is whole. `data_root` is the packaged data
/// folder, None when this is no packaged runtime.
pub fn check_installed_panel(output: &Path, data_root: Option<&Path>) -> i32 {
    let checked = data_root.ok_or_else(|| "ValueError: Installer verification requires a packaged runtime".to_string()).and_then(|data| {
        let panel = data.join("frontend").join("ui_web");
        verify_bundled_panel(&panel.join("web").join("dist"), &panel.join("panel-dist.zip")).map_err(|e| format!("ValueError: {e}"))
    });
    let report = match &checked {
        Ok(()) => json!({"ok": true}),
        Err(why) => json!({"ok": false, "error": why}),
    };
    let _ = std::fs::write(output, report.to_string());
    i32::from(checked.is_err())
}

fn stamp_path() -> PathBuf {
    crate::app_data_dir().join("cache").join("panel-dist.stamp.json")
}

fn mtime_ns(meta: &std::fs::Metadata) -> Option<u64> {
    meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().and_then(|at| u64::try_from(at.as_nanos()).ok())
}

/// `_stamp_key`: what the last full check saw, the archive and every installed file's size
/// and time. Any file rewritten, removed or resized changes it.
fn stamp_key(root: &Path, archive: &Path, entries: &[Entry]) -> Option<Value> {
    let st = archive.metadata().ok()?;
    let mut files = Sha1::new();
    for entry in entries {
        let fs = under(root, &entry.name).metadata().ok()?;
        files.update(format!("{}\0{}\0{}\0{}\n", entry.name, fs.len(), mtime_ns(&fs)?, entry.crc).as_bytes());
    }
    let archive = std::path::absolute(archive).ok()?;
    Some(json!({
        "root": root.display().to_string(),
        "archive": archive.display().to_string(),
        "size": st.len(),
        "mtime_ns": mtime_ns(&st)?,
        "entries": entries.len(),
        "files": format!("{:x}", files.finalize()),
    }))
}

fn stamp_matches(key: &Option<Value>) -> bool {
    let Some(key) = key else { return false };
    std::fs::read_to_string(stamp_path()).ok().and_then(|raw| serde_json::from_str::<Value>(&raw).ok()).is_some_and(|saved| &saved == key)
}

fn write_stamp(key: Option<Value>) {
    if let Some(key) = key {
        let path = stamp_path();
        if let Some(folder) = path.parent() {
            let _ = std::fs::create_dir_all(folder);
        }
        let _ = std::fs::write(path, key.to_string());
    }
}

/// `ensure_panel_dist`: a whole panel to serve. The installed one when it matches its
/// archive (or there is none: a source checkout), else a copy rebuilt from the archive.
/// ponytail: the rebuilt copy stays in the temp folder after exit (Python removes it at
/// exit); one copy per damaged install, removed by the OS's temp cleanup.
pub fn ensure_panel_dist(root: &Path, archive: Option<&Path>) -> Result<PathBuf, String> {
    let root = std::path::absolute(root).map_err(|e| e.to_string())?;
    let archive = archive.map(Path::to_path_buf).unwrap_or_else(|| root.parent().and_then(Path::parent).unwrap_or(&root).join("panel-dist.zip"));
    if !archive.is_file() {
        verify_panel_dist(&root)?;
        return Ok(root);
    }
    let mut recovered = RECOVERED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(copy) = recovered.get(&root) {
        return Ok(copy.clone());
    }
    let mut bundle = open(&archive)?;
    let entries = entries(&mut bundle)?;
    // Boot path: the full CRC of ~20 MB cost ~0.16 s every start; skipped while nothing
    // installed changed since the last full check.
    let key = stamp_key(&root, &archive, &entries);
    if stamp_matches(&key) {
        verify_panel_dist(&root)?;
        return Ok(root);
    }
    if matches(&root, &entries) {
        verify_panel_dist(&root)?;
        write_stamp(key);
        return Ok(root);
    }
    let copy = std::env::temp_dir().join(format!("uefn-ducky-panel-recovery-{}-{}", std::process::id(), crate::api::uuid4()));
    let rebuilt = (|| {
        for entry in &entries {
            let target = under(&copy, &entry.name);
            if let Some(folder) = target.parent() {
                std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
            }
            let mut source = bundle.by_name(&entry.name).map_err(|e| e.to_string())?;
            std::io::copy(&mut source, &mut File::create(&target).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        }
        verify_bundled_panel(&copy, &archive)
    })();
    if let Err(failed) = rebuilt {
        let _ = std::fs::remove_dir_all(&copy);
        return Err(failed);
    }
    eprintln!("Recovered incomplete installed panel: {}", root.display());
    recovered.insert(root, copy.clone());
    Ok(copy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel(base: &Path) -> PathBuf {
        let dist = base.join("web").join("dist");
        std::fs::create_dir_all(dist.join("assets")).unwrap();
        std::fs::write(dist.join("index.html"), r#"<script src="./assets/app.js"></script><link href="./assets/app.css">"#).unwrap();
        std::fs::write(dist.join("assets").join("app.js"), "console.log(1)").unwrap();
        std::fs::write(dist.join("assets").join("app.css"), "body{}").unwrap();
        dist
    }

    #[test]
    fn crc_matches_zlib() {
        assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xCBF4_3926);
    }

    #[test]
    fn a_damaged_panel_comes_back_from_its_archive() {
        let base = std::env::temp_dir().join(format!("ducky-panel-test-{}", crate::api::uuid4()));
        let dist = panel(&base);
        let archive = base.join("panel-dist.zip");
        create_panel_archive(&dist, &archive).unwrap();
        verify_bundled_panel(&dist, &archive).unwrap();
        std::fs::write(dist.join("assets").join("app.js"), "damaged!!!!!!!").unwrap();
        assert_eq!(verify_bundled_panel(&dist, &archive).unwrap_err(), "Packaged panel differs from its recovery archive");
        let copy = ensure_panel_dist(&dist, Some(&archive)).unwrap();
        assert_ne!(copy, dist);
        assert_eq!(std::fs::read_to_string(copy.join("assets").join("app.js")).unwrap(), "console.log(1)");
        std::fs::remove_file(dist.join("assets").join("app.css")).unwrap();
        assert!(verify_panel_dist(&dist).unwrap_err().starts_with("Panel build incomplete: index.html references assets/app.css"));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&copy);
    }
}

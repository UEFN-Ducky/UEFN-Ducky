//! Linux and macOS: CLIs (claude, codex, gemini, npx, uvx) found the way a login shell finds
//! them (`backend/mcp_plugins/login_path.py`). A desktop-launched app gets a bare PATH: no
//! nvm, no ~/.local/bin, no ~/.npm-global/bin, on macOS no Homebrew. Windows never calls
//! these (callers gate on [`IS_POSIX`]). Reading the login shell's PATH starts a shell:
//! call from a blocking thread.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{json, Value};

pub const IS_POSIX: bool = !cfg!(windows);
const PATH_MARK: &str = "__DUCKY_PATH__";
/// macOS: Homebrew's folders (Apple Silicon, Intel).
const MAC_EXTRA_PATH: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];
const SEP: char = if cfg!(windows) { ';' } else { ':' };

fn home_dir() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_default()
}

/// `_nvm_bins`: each installed node's `bin`, newest version first.
fn nvm_bins(home: &Path) -> Vec<String> {
    let nvm = std::env::var_os("NVM_DIR").filter(|d| !d.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".nvm"));
    node_bins(&nvm)
}

/// Each `<nvm>/versions/node/*/bin`, newest version first.
fn node_bins(nvm: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(nvm.join("versions").join("node")) else { return Vec::new() };
    let key = |p: &Path| -> Vec<u64> { p.file_name().unwrap_or_default().to_string_lossy().trim_start_matches('v').split('.').map(|x| if !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()) { x.parse().unwrap_or(0) } else { 0 }).collect() };
    let mut versions: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.join("bin").is_dir()).collect();
    versions.sort_by_key(|p| std::cmp::Reverse(key(p)));
    versions.iter().map(|v| v.join("bin").to_string_lossy().into_owned()).collect()
}

/// `login_dirs`: the folders a login shell usually adds, newest nvm node first; only those that exist.
pub fn login_dirs(home: Option<&Path>) -> Vec<String> {
    let h = home.map(Path::to_path_buf).unwrap_or_else(home_dir);
    let s = |p: PathBuf| p.to_string_lossy().into_owned();
    let mut dirs = vec![s(h.join(".local").join("bin")), s(h.join(".npm-global").join("bin"))];
    dirs.extend(nvm_bins(&h));
    dirs.extend([s(h.join(".cargo").join("bin")), s(h.join("bin")), "/usr/local/bin".into(), "/usr/bin".into(), "/bin".into()]);
    dirs.into_iter().filter(|d| Path::new(d).is_dir()).collect()
}

/// `path_env.posix_login_path`: PATH as the person's interactive login shell sets it ("" when
/// it can't say), read once.
fn shell_login_path() -> &'static str {
    static READ: OnceLock<String> = OnceLock::new();
    READ.get_or_init(|| {
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/zsh".into());
        let mut cmd = std::process::Command::new(shell);
        cmd.args(["-ilc", &format!("printf \"{PATH_MARK}%s{PATH_MARK}\" \"$PATH\"")]).stdin(std::process::Stdio::null());
        #[cfg(unix)]
        {
            // Its own session: an interactive shell takes over a controlling terminal it shares.
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        // ponytail: no 10 s limit as Python has; a login shell that hangs holds this blocking thread.
        let out = cmd.output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        let parts: Vec<&str> = out.split(PATH_MARK).collect();
        if parts.len() >= 3 {
            parts[parts.len() - 2].to_string()
        } else {
            String::new()
        }
    })
}

/// `login_path`: `path` (default: this process's PATH) with [`login_dirs`] appended once.
/// macOS: the login shell's PATH first, then `path`, then Homebrew's folders.
pub fn login_path(path: Option<&str>, home: Option<&Path>) -> String {
    let base = path.map(str::to_string).unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
    let chunks: Vec<String> = if cfg!(target_os = "macos") { [shell_login_path().to_string(), base].into_iter().chain(MAC_EXTRA_PATH.map(String::from)).collect() } else { vec![base] };
    let mut parts: Vec<String> = Vec::new();
    for chunk in &chunks {
        for p in chunk.split(SEP) {
            if !p.is_empty() && !parts.iter().any(|q| q == p) {
                parts.push(p.to_string());
            }
        }
    }
    for d in login_dirs(home) {
        if !parts.contains(&d) {
            parts.push(d);
        }
    }
    parts.join(&SEP.to_string())
}

/// `which`: `name`'s absolute path on the login PATH, or "".
pub fn which(name: &str, path: Option<&str>) -> String {
    crate::terminals::shells::which_in(name, std::ffi::OsStr::new(&login_path(path, None))).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `posix_stdio_block`: a stdio server block made runnable on Linux / macOS: a Windows
/// `cmd /c X …` wrapper unwrapped, the command resolved on the login PATH, and that PATH
/// passed to the child. argv stays a list (no shell, no quoting).
pub fn posix_stdio_block(block: &Value) -> Value {
    let pystr = crate::store::pyjson::pystr;
    let mut cmd = if crate::store::pyjson::truthy(&block["command"]) { pystr(&block["command"]) } else { String::new() };
    let mut args: Vec<String> = block["args"].as_array().into_iter().flatten().map(pystr).collect();
    let exe = Path::new(&cmd).file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    if (exe == "cmd" || exe == "cmd.exe") && args.first().is_some_and(|a| a.to_lowercase() == "/c") && args.len() > 1 {
        cmd = args[1].clone();
        args = args[2..].to_vec();
    }
    let lower = cmd.to_lowercase();
    if lower.ends_with(".exe") || lower.ends_with(".cmd") {
        cmd.truncate(cmd.len() - 4);
    }
    let mut env = block["env"].as_object().cloned().unwrap_or_default();
    let path = login_path(env.get("PATH").and_then(Value::as_str), None);
    env.insert("PATH".into(), json!(path));
    let resolved = crate::terminals::shells::which_in(&cmd, std::ffi::OsStr::new(&path)).map(|p| p.to_string_lossy().into_owned()).unwrap_or(cmd);
    let mut out = block.clone();
    out["command"] = json!(resolved);
    out["args"] = json!(args);
    out["env"] = Value::Object(env);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_folders_come_after_the_path_once_and_newest_node_first() {
        let home = std::env::temp_dir().join(format!("ducky-login-{}", std::process::id()));
        for d in [".local/bin", ".nvm/versions/node/v9.1.0/bin", ".nvm/versions/node/v20.3.0/bin"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        let dirs = login_dirs(Some(&home));
        let s = |p: &str| p.split('/').fold(home.clone(), |a, c| a.join(c)).to_string_lossy().into_owned();
        assert_eq!(dirs[0], s(".local/bin"));
        // A runner's own NVM_DIR wins over ~/.nvm, so the order is checked on the folder itself.
        assert_eq!(node_bins(&home.join(".nvm")), [s(".nvm/versions/node/v20.3.0/bin"), s(".nvm/versions/node/v9.1.0/bin")]);
        if !cfg!(target_os = "macos") {
            let base = format!("/a{SEP}/a{SEP}{}", s(".local/bin"));
            let joined = login_path(Some(&base), Some(&home));
            assert!(joined.starts_with(&format!("/a{SEP}{}{SEP}", s(".local/bin"))));
            assert_eq!(joined.matches(&s(".local/bin")).count(), 1);
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_windows_cmd_wrapper_is_unwrapped() {
        let out = posix_stdio_block(&json!({"command": "cmd", "args": ["/c", "npx.cmd", "-y", "pkg"], "env": {"A": "1"}, "label": "x"}));
        assert_eq!(out["args"], json!(["-y", "pkg"]));
        // Windows resolves through PATHEXT (npx.cmd); the stem is what was unwrapped.
        assert_eq!(Path::new(out["command"].as_str().unwrap()).file_stem().unwrap(), "npx");
        assert_eq!((out["env"]["A"].clone(), out["label"].clone()), (json!("1"), json!("x")));
        assert!(out["env"]["PATH"].is_string());
    }
}

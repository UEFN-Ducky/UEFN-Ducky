//! A terminal's environment with today's PATH (`frontend/ui_web/terminal/path_env.py`):
//! a program installed after Ducky started is found in a new terminal.
//!
//! Windows: Machine then User `Path` from the registry, as written (not the process's stale
//! copy). Linux/macOS: the login shell's PATH (nvm, ~/.local/bin and pyenv live in its rc
//! files), then this process's entries it lacks, then (macOS) Homebrew's folders. Then
//! Ducky's own ffmpeg goes last on PATH, and `BROWSER` points at a real Chrome/Edge.

use std::path::Path;
use std::sync::OnceLock;

const PATH_MARK: &str = "__DUCKY_PATH__";

/// Machine then User Path: parts trimmed, empty ones and repeats (any casing) dropped.
pub fn merge_windows(machine: &str, user: &str) -> String {
    let mut seen = std::collections::HashSet::new();
    let parts: Vec<&str> = [machine, user].iter().flat_map(|chunk| chunk.split(';')).map(str::trim).filter(|part| !part.is_empty() && seen.insert(part.to_lowercase())).collect();
    parts.join(";")
}

/// The chunks' parts in order, empty ones and exact repeats dropped.
pub fn merge_posix(chunks: &[&str], sep: char) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in chunks.iter().flat_map(|chunk| chunk.split(sep)) {
        if !part.is_empty() && !parts.contains(&part) {
            parts.push(part);
        }
    }
    parts.join(&sep.to_string())
}

/// The PATH between the last pair of marks the login shell printed, "" when there is none.
pub fn login_value(stdout: &str) -> String {
    let parts: Vec<&str> = stdout.split(PATH_MARK).collect();
    if parts.len() >= 3 { parts[parts.len() - 2].to_string() } else { String::new() }
}

/// One PATH entry, whatever casing the copy had: "Path" and "PATH" both in a terminal's
/// environment block kept Git from starting its credential helper (every `git push` died
/// with exit 128 and no message).
fn set_path(env: &mut Vec<(String, String)>, value: String) {
    env.retain(|(key, _)| !key.eq_ignore_ascii_case("path"));
    env.push(("PATH".into(), value));
}

/// `env` with `merged` as its PATH (when not empty), Ducky's ffmpeg (`DUCKY_FFMPEG`,
/// `DUCKY_FFPROBE`, its folder last on PATH so the person's own ffmpeg still wins), and a
/// `BROWSER` from `browser` when it has none (an embedded terminal often can't open the
/// default browser for a sign-in link).
pub fn fresh_env(mut env: Vec<(String, String)>, merged: &str, ffmpeg: Option<(String, String)>, browser: impl FnOnce() -> String, sep: char) -> Vec<(String, String)> {
    if !merged.is_empty() {
        set_path(&mut env, merged.to_string());
    }
    if let Some((ffmpeg, ffprobe)) = ffmpeg {
        let folder = Path::new(&ffmpeg).parent().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default();
        env.retain(|(key, _)| key != "DUCKY_FFMPEG" && key != "DUCKY_FFPROBE");
        env.push(("DUCKY_FFMPEG".into(), ffmpeg));
        env.push(("DUCKY_FFPROBE".into(), ffprobe));
        let current = env.iter().find(|(key, _)| key.eq_ignore_ascii_case("path")).map(|(_, value)| value.clone()).unwrap_or_default();
        let wanted = folder.to_lowercase();
        if !current.split(sep).any(|part| part.trim().to_lowercase() == wanted) {
            let value = if current.is_empty() { folder } else { format!("{current}{sep}{folder}") };
            set_path(&mut env, value);
        }
    }
    let named = |key: &str| if cfg!(windows) { key.eq_ignore_ascii_case("BROWSER") } else { key == "BROWSER" };
    if !env.iter().any(|(key, value)| named(key) && !value.trim().is_empty()) {
        let browser = browser();
        if !browser.is_empty() {
            env.retain(|(key, _)| !named(key));
            env.push(("BROWSER".into(), browser));
        }
    }
    env
}

/// Windows: the first Chrome or Edge installed; "" elsewhere or when none is.
#[allow(clippy::disallowed_methods)] // a handful of stats when a terminal opens
fn browser_exe() -> String {
    if !cfg!(windows) {
        return String::new();
    }
    let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
    let under_local = |rest: &str| if local.is_empty() { String::new() } else { Path::new(&local).join(rest).to_string_lossy().into_owned() };
    [
        under_local(r"Google\Chrome\Application\chrome.exe"),
        r"C:\Program Files\Google\Chrome\Application\chrome.exe".into(),
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe".into(),
        under_local(r"Microsoft\Edge\Application\msedge.exe"),
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".into(),
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe".into(),
    ]
    .into_iter()
    .find(|path| !path.is_empty() && Path::new(path).is_file())
    .unwrap_or_default()
}

#[cfg(windows)]
fn registry_path(root: windows_sys::Win32::System::Registry::HKEY, subkey: &str) -> String {
    use windows_sys::Win32::System::Registry::{RegGetValueW, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, name) = (wide(subkey), wide("Path"));
    // ponytail: 32,767 characters, the most an environment variable holds.
    let (mut text, mut bytes) = (vec![0u16; 32_768], 65_536u32);
    // SAFETY: `key` and `name` end in NUL; `text` holds `bytes` bytes.
    let status = unsafe { RegGetValueW(root, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND, std::ptr::null_mut(), text.as_mut_ptr().cast(), &mut bytes) };
    if status != 0 {
        return String::new();
    }
    String::from_utf16_lossy(&text[..(bytes as usize / 2).min(text.len())]).trim_end_matches('\0').to_string()
}

/// Today's PATH: the registry's on Windows, the login shell's merge elsewhere.
pub fn merged_path() -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
        merge_windows(&registry_path(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment"), &registry_path(HKEY_CURRENT_USER, "Environment"))
    }
    #[cfg(not(windows))]
    {
        // macOS: Homebrew's folders (Apple Silicon, Intel); a GUI app starts with a bare PATH.
        let extra = if cfg!(target_os = "macos") { "/opt/homebrew/bin:/usr/local/bin" } else { "" };
        merge_posix(&[posix_login_path(&login_shell()), &std::env::var("PATH").unwrap_or_default(), extra], ':')
    }
}

/// The shell whose rc files set PATH: bash on Linux; $SHELL or zsh on macOS.
pub fn login_shell() -> String {
    if !cfg!(target_os = "macos") {
        return "bash".into();
    }
    std::env::var("SHELL").ok().filter(|shell| !shell.is_empty()).unwrap_or_else(|| "/bin/zsh".into())
}

/// PATH as the person's interactive login shell sets it ("" when it can't say), read once:
/// -i because nvm's lines sit after .bashrc's interactive-only guard; 10 s at most.
pub fn posix_login_path(shell: &str) -> &'static str {
    static LOGIN: OnceLock<String> = OnceLock::new();
    LOGIN.get_or_init(|| read_login_path(shell))
}

#[allow(clippy::disallowed_methods)] // read once, the first time a terminal opens
fn read_login_path(shell: &str) -> String {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut command = Command::new(shell);
    command.args(["-ilc", &format!("printf \"{PATH_MARK}%s{PATH_MARK}\" \"$PATH\"")]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        extern "C" {
            fn setsid() -> i32;
        }
        // Its own session: an interactive bash takes over a controlling terminal it shares,
        // and Ducky (then a background job on it) was stopped by SIGTTOU.
        // SAFETY: setsid is async-signal-safe, the one call made between fork and exec.
        unsafe {
            command.pre_exec(|| {
                setsid();
                Ok(())
            });
        }
    }
    let Ok(mut child) = command.spawn() else { return String::new() };
    let Some(mut stdout) = child.stdout.take() else { return String::new() };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    let out = rx.recv_timeout(std::time::Duration::from_secs(10));
    if out.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    out.map(|text| login_value(&text)).unwrap_or_default()
}

/// Ducky's ffmpeg (`agent/video/ffmpeg_install.binaries`): the copy bundled with the app,
/// else the app data install once its marker is written.
/// ponytail: the same lookup as `tools_web::media::binaries`, which is not compiled into the
/// backend yet; call that one once it is.
#[allow(clippy::disallowed_methods)] // a few stats when a terminal opens
fn ffmpeg_pair() -> Option<(String, String)> {
    use std::path::PathBuf;
    let mut roots: Vec<(PathBuf, bool)> = Vec::new();
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() {
        roots.extend(std::env::var_os("DUCKY_FFMPEG_DIR").filter(|dir| !dir.is_empty()).map(|dir| (PathBuf::from(dir), false)));
    }
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        roots.push((crate::bundle_dir(&exe_dir).join("tools").join("ffmpeg"), false));
        roots.push((exe_dir.join("tools").join("ffmpeg"), false));
    }
    roots.push((crate::app_data_dir().join("tools").join("ffmpeg").join("n9.0.1-11-ge47273f4d9"), true));
    roots.into_iter().find(|(dir, marked)| (!marked || dir.join(".installed").is_file()) && dir.join("ffmpeg.exe").is_file() && dir.join("ffprobe.exe").is_file()).map(|(dir, _)| {
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        (path("ffmpeg.exe"), path("ffprobe.exe"))
    })
}

/// `base` (this process's environment when `None`) with today's PATH, Ducky's ffmpeg and a
/// browser. Blocking the first time on Linux/macOS (the login shell, 10 s at most).
pub fn env_with_fresh_path(base: Option<Vec<(String, String)>>) -> Vec<(String, String)> {
    let base = base.unwrap_or_else(|| std::env::vars().collect());
    let ffmpeg = ffmpeg_pair();
    let sep = if cfg!(windows) { ';' } else { ':' };
    fresh_env(base, &merged_path(), ffmpeg, browser_exe, sep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn one_path_with_ffmpeg_last_and_a_browser_when_none_is_set() {
        assert_eq!(merge_windows(r" C:\A ;c:\a;;C:\B", r"C:\b;C:\C"), r"C:\A;C:\B;C:\C");
        assert_eq!(merge_posix(&["/a:/b", "/b::/c", ""], ':'), "/a:/b:/c");
        assert_eq!(login_value("noise__DUCKY_PATH__/x:/y__DUCKY_PATH__tail"), "/x:/y");
        assert_eq!(login_value("no marks"), "");
        let env = fresh_env(pairs(&[("Path", "old"), ("HOME", "h")]), "/a:/b", Some(("/ff/ffmpeg".into(), "/ff/ffprobe".into())), || "chrome".into(), ':');
        assert_eq!(env, pairs(&[("HOME", "h"), ("DUCKY_FFMPEG", "/ff/ffmpeg"), ("DUCKY_FFPROBE", "/ff/ffprobe"), ("PATH", "/a:/b:/ff"), ("BROWSER", "chrome")]));
        let kept = fresh_env(pairs(&[("PATH", "/ff"), ("BROWSER", "mine")]), "", Some(("/ff/ffmpeg".into(), "/ff/ffprobe".into())), || unreachable!(), ':');
        assert_eq!(kept, pairs(&[("PATH", "/ff"), ("BROWSER", "mine"), ("DUCKY_FFMPEG", "/ff/ffmpeg"), ("DUCKY_FFPROBE", "/ff/ffprobe")]));
    }
}

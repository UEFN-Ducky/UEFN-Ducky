//! An update whose backend said hello and later crash-looped stays on the new version.
//!
//! Dec 2026: 1.2.544 upgraded ducky.db to schema 29, its backend later crashed three times in a
//! minute, and the launcher rolled back to 1.2.542, which refuses schema 29: no projects, and
//! 1.2.544 marked bad, so no update came back. This runs the real launcher and its real backend
//! as an update start (`UEFN_DUCKY_SWITCHED_FROM`, a ready previous version), kills the backend
//! three times after its hello, and checks nothing was rolled back.
#![cfg(windows)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

/// The pid of the backend that last published its `/mcp` (each start does, after its hello).
fn published_pid(data: &Path) -> Option<i64> {
    let raw = std::fs::read(data.join("rust_mcp.json")).ok()?;
    serde_json::from_slice::<Value>(&raw).ok()?["pid"].as_i64()
}

/// The next backend that said hello and published, other than `not`.
fn next_backend(data: &Path, not: Option<i64>, deadline: Instant) -> i64 {
    loop {
        if let Some(pid) = published_pid(data).filter(|pid| Some(*pid) != not) {
            return pid;
        }
        assert!(Instant::now() < deadline, "no backend said hello and published its /mcp in time");
        thread::sleep(Duration::from_millis(100));
    }
}

/// Ends the launcher if the test stops half way (its backend ends with its stdin).
struct Launcher(std::process::Child);

impl Drop for Launcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

#[test]
fn an_update_whose_backend_ran_then_crash_looped_is_not_rolled_back() {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("update-crash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let data = tmp.join("UEFN-Ducky");
    let versions = data.join("versions");
    // The version the update came from, ready to roll back to; never a real EXE, so nothing starts.
    let previous = versions.join("app.previous");
    std::fs::create_dir_all(&previous).unwrap();
    std::fs::write(previous.join(".ready"), r#"{"version":"0.0.1"}"#).unwrap();
    std::fs::write(previous.join("Ducky-Launcher.exe"), b"MZ").unwrap();
    let current = format!(r#"{{"version":"{}","dir":"versions/app"}}"#, ducky_launcher::APP_VERSION);
    std::fs::write(versions.join("current.json"), &current).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_Ducky-Launcher"));
    // A run from a Ducky terminal inherits that app's hand-off, ports and services: none here.
    for (name, _) in std::env::vars() {
        if name.starts_with("UEFN_DUCKY_") || name.starts_with("DUCKY_") {
            cmd.env_remove(name);
        }
    }
    // Its own data folder and home: the real app's files are never touched.
    for name in ["LOCALAPPDATA", "APPDATA", "USERPROFILE", "HOME"] {
        cmd.env(name, &tmp);
    }
    // No site calls, no UEFN revived, no workflows run from a test.
    for name in ["DUCKY_PRESENCE_OWNER", "DUCKY_USAGE_SENDER", "DUCKY_UEFN_WATCH", "DUCKY_APP_SERVICES", "DUCKY_START_SWEEP_OWNER", "DUCKY_TEAM_KEEPER", "DUCKY_WORKFLOW_SCHEDULER"] {
        cmd.env(name, "off");
    }
    cmd.env("UEFN_DUCKY_SWITCHED_FROM", "0.0.1").env("UEFN_DUCKY_LAUNCHER_HOP", "1").env("UEFN_DUCKY_NO_DIALOGS", "1");
    let mut launcher = Launcher(cmd.arg("--background").stdin(Stdio::null()).spawn().unwrap());

    // The update's backend says hello (from then on it may upgrade ducky.db), then crashes three times in a minute.
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut last = None;
    for _ in 0..3 {
        let pid = next_backend(&data, last, deadline);
        let killed = Command::new("taskkill").args(["/F", "/PID", &pid.to_string()]).output().unwrap();
        assert!(killed.status.success(), "taskkill {pid}: {}", String::from_utf8_lossy(&killed.stderr));
        last = Some(pid);
    }
    let code = loop {
        if let Some(status) = launcher.0.try_wait().unwrap() {
            break status.code();
        }
        assert!(Instant::now() < deadline, "the launcher never ended after its backend's crash loop");
        thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(code, Some(supervisor::exit::CRASH_LOOP));

    // The crash loop reached the fallback, and the fallback left the update where it was.
    let starts: Value = serde_json::from_slice(&std::fs::read(data.join("launcher").join("starts.json")).unwrap()).unwrap();
    let row = starts["starts"].as_array().and_then(|rows| rows.last()).cloned().unwrap_or_default();
    assert!(row["fallback"].as_str().is_some_and(|f| f.starts_with("crash_loop")), "{starts}");
    assert_eq!(std::fs::read_to_string(versions.join("current.json")).unwrap(), current, "current.json went back");
    let boot: Value = std::fs::read(versions.join("boot.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    assert_ne!(boot[ducky_launcher::APP_VERSION]["bad"], Value::Bool(true), "the update was marked bad: {boot}");
    drop(launcher);
    let _ = std::fs::remove_dir_all(&tmp);
}

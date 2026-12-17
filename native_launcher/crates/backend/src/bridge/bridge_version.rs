//! Old-version bridges exit (`backend/bridge/bridge_version.py`): only the running app's
//! version talks to the listener.
//!
//! - The app records its version and pid in `bridges/app.json`, every bridge its own in
//!   `bridges/<pid>.json` (`%LOCALAPPDATA%/UEFN-Ducky`).
//! - Before a bridge's first listener POST, [`ensure_current`] compares its version with the
//!   running app's: an older bridge refuses the call and exits (the IDE starts the current
//!   EXE again on the next tool call).
//! - The app calls [`stop_old_bridges`]: every live process registered with an older
//!   version, and every Ducky tool bridge older than the installed EXE, is stopped.
//!
//! Never stops this process, the app, a Ducky window or agent host, or anything that is not
//! a Ducky EXE. A test copy (`DUCKY_SANDBOX`) only stops bridges registered in its profile.
//! Everything here blocks (files, the process table): callers run it in `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub const APP_FILE: &str = "app.json";
pub const DIR_ENV: &str = "UEFN_DUCKY_BRIDGE_DIR";
const EXIT_DELAY: Duration = Duration::from_millis(500);

static CHECKED: AtomicBool = AtomicBool::new(false);

/// The running app's version (`frontend.__version__`).
pub fn own_version() -> String {
    std::env::var("UEFN_DUCKY_APP_VERSION").ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| env!("CARGO_PKG_VERSION").into())
}

/// `version_tuple`: every run of digits, in order.
pub fn version_tuple(version: &str) -> Vec<u64> {
    version.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).filter_map(|p| p.parse().ok()).collect()
}

/// True when `version` is a known version strictly older than `than`.
pub fn is_older(version: &str, than: &str) -> bool {
    let (mut a, mut b) = (version_tuple(version), version_tuple(than));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let width = a.len().max(b.len());
    a.resize(width, 0);
    b.resize(width, 0);
    a < b
}

pub fn registry_dir() -> PathBuf {
    match std::env::var(DIR_ENV).ok().filter(|d| !d.trim().is_empty()) {
        Some(dir) => PathBuf::from(dir.trim()),
        None => crate::app_data_dir().join("bridges"),
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

/// When `pid` started (seconds since 1970); 0 when it does not run.
fn create_time(pid: i64) -> f64 {
    crate::proc::table().get(&pid).map_or(0.0, |p| p.started)
}

/// The record's process still runs: same pid and same start time (no pid reuse).
fn alive(record: &Value) -> bool {
    let pid = record["pid"].as_i64().unwrap_or(0);
    if pid <= 0 {
        return false;
    }
    let started = create_time(pid);
    if started == 0.0 {
        return false;
    }
    // A record without its start time can't tell its process from a newer one that got
    // the same pid: not alive (it counted as alive, and the old-bridge sweep could kill it).
    let want = record["create_time"].as_f64().unwrap_or(0.0);
    want != 0.0 && (started - want).abs() < 2.0
}

fn write(path: &Path, record: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let part = path.with_file_name(format!("{}.{}.part", path.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    std::fs::write(&part, record.to_string())?;
    std::fs::rename(&part, path)
}

fn read(path: &Path) -> Option<Value> {
    let data: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    data.is_object().then_some(data)
}

fn record(role: &str, version: &str) -> Value {
    let pid = i64::from(std::process::id());
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    json!({"pid": pid, "version": version, "role": role, "exe": exe, "create_time": create_time(pid), "registered_at": now()})
}

/// The app says which version is running now.
pub fn note_running_app(version: &str, root: &Path) -> std::io::Result<Value> {
    let record = record("app", version);
    write(&root.join(APP_FILE), &record)?;
    Ok(record)
}

pub fn register_bridge(version: &str, role: &str, root: &Path) -> std::io::Result<Value> {
    let record = record(role, version);
    write(&root.join(format!("{}.json", record["pid"])), &record)?;
    Ok(record)
}

pub fn unregister_bridge(pid: i64, root: &Path) {
    let _ = std::fs::remove_file(root.join(format!("{pid}.json")));
}

/// The live app's record, or None when no app runs (a bridge alone stays up).
pub fn running_app(root: &Path) -> Option<Value> {
    read(&root.join(APP_FILE)).filter(alive)
}

pub fn registered_bridges(root: &Path) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "json") && p.file_name().is_some_and(|n| n != APP_FILE)).collect();
    paths.sort();
    paths.iter().filter_map(|p| read(p)).collect()
}

/// An installed EXE: not a build under a cargo `target` folder.
fn packaged() -> bool {
    std::env::current_exe().is_ok_and(|exe| !exe.components().any(|c| c.as_os_str() == "target"))
}

/// Only an installed EXE (or an explicit registry folder) compares versions: source runs
/// and test suites share no install, so they never stop anything.
pub fn registry_active(explicit_root: bool) -> bool {
    explicit_root || std::env::var(DIR_ENV).is_ok_and(|d| !d.trim().is_empty()) || packaged()
}

pub fn outdated_reason(version: &str, app_version: &str) -> String {
    format!(
        "This Ducky tool server is {version} but the running Ducky app is {app_version}: an old bridge left over from before \
         the update. It exits now; the next tool call starts the current one. Retry the call."
    )
}

/// The process's part: "app" (this process serves the window) or a bridge role.
pub fn role() -> &'static str {
    if super::island_host::app().is_some() {
        "app"
    } else {
        "tool_server"
    }
}

/// `ensure_current`, once per process before the first listener POST. The app records
/// itself and stops older bridges; a bridge registers, and an older one unregisters, exits
/// soon and refuses the call (`Err`: the words it refuses with). `root` and `exit` are a
/// test's own; a registry that can't be read or written never refuses a call.
pub fn ensure_current(role: &str, version: &str, root: Option<&Path>, exit: Option<fn()>) -> Result<(), String> {
    if CHECKED.swap(true, Ordering::SeqCst) || !registry_active(root.is_some()) {
        return Ok(());
    }
    let root = root.map(Path::to_path_buf).unwrap_or_else(registry_dir);
    if role == "app" {
        let _ = note_running_app(version, &root);
        let version = version.to_string();
        std::thread::Builder::new().name("ducky-stop-old-bridges".into()).spawn(move || stop_old_bridges(&version, &root, None, None, None)).ok();
        return Ok(());
    }
    if let Some(app) = running_app(&root) {
        let app_version = app["version"].as_str().unwrap_or_default();
        if is_older(version, app_version) {
            unregister_bridge(i64::from(std::process::id()), &root);
            match exit {
                Some(exit) => exit(),
                None => {
                    std::thread::spawn(|| {
                        std::thread::sleep(EXIT_DELAY);
                        std::process::exit(0);
                    });
                }
            }
            return Err(outdated_reason(version, app_version));
        }
    }
    let _ = register_bridge(version, role, &root);
    Ok(())
}

pub fn checked() -> bool {
    CHECKED.load(Ordering::SeqCst)
}

pub fn reset_for_tests() {
    CHECKED.store(false, Ordering::SeqCst);
}

/// A running Ducky EXE: `{pid, name, exe, cmdline, create_time}`.
#[derive(Clone, Debug, Default)]
pub struct DuckyProc {
    pub pid: i64,
    pub name: String,
    pub exe: String,
    pub cmdline: Vec<String>,
    pub create_time: f64,
}

/// `exe_name_matches`: a `UEFN-Ducky*.exe` file name (Setup excluded by the caller).
fn ducky_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.starts_with("uefn-ducky") && (lower.ends_with(".exe") || !cfg!(windows))
}

/// Each running `UEFN-Ducky*.exe` but Setup.
fn ducky_processes() -> Vec<DuckyProc> {
    crate::proc::table()
        .into_values()
        .filter(|p| ducky_name(&p.name) && !p.name.to_lowercase().contains("setup"))
        .map(|p| {
            let (cmdline, exe) = crate::proc::cmdline(p.pid);
            DuckyProc { pid: p.pid, name: p.name, exe, cmdline, create_time: p.started }
        })
        .collect()
}

/// `_is_bridge`: a Ducky tool bridge (`UEFN-Ducky-Bridge*.exe`, or the app EXE run as
/// `bridge`). Anything else is a Ducky window or an agent host: never a stale bridge.
pub fn is_bridge(proc: &DuckyProc) -> bool {
    let exe_name = Path::new(&proc.exe).file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let name = if proc.name.is_empty() { exe_name.clone() } else { proc.name.to_lowercase() };
    if name.starts_with("ducky-launcher") || exe_name.starts_with("ducky-launcher") {
        return false;
    }
    if proc.cmdline.iter().skip(1).any(|a| a.trim().eq_ignore_ascii_case("--backend")) {
        return false;
    }
    if name.starts_with("uefn-ducky-bridge") {
        return true;
    }
    proc.cmdline.get(1).is_some_and(|a| a.trim().eq_ignore_ascii_case("bridge"))
}

/// When the EXE landed on disk: the later of its change and creation times.
fn installed_at(exe: &str) -> f64 {
    let Ok(meta) = std::fs::metadata(exe) else { return 0.0 };
    let secs = |t: std::io::Result<SystemTime>| t.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64());
    let born = if cfg!(windows) { secs(meta.created()) } else { 0.0 };
    secs(meta.modified()).max(born)
}

fn terminate(pid: i64) -> bool {
    let name = crate::proc::table().get(&pid).map(|p| p.name.clone()).unwrap_or_default();
    // Only ever one of Ducky's own programs: a pid reused by anything else is left alone.
    ducky_name(&name) && crate::proc::terminate(pid, &name)
}

fn same_file(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.replace('/', "\\").eq_ignore_ascii_case(&b.replace('/', "\\"))
    } else {
        a == b
    }
}

/// `stop_old_bridges`: every bridge older than `version`; the pids stopped.
///
/// 1. Registered bridges with an older version that are still alive.
/// 2. Ducky tool bridges started before the current EXE was installed, or running another
///    file: bridges from the old install that predate the registry (an installed EXE only).
///
/// `processes`, `kill` and `exe` are a test's own.
pub fn stop_old_bridges(version: &str, root: &Path, processes: Option<Vec<DuckyProc>>, kill: Option<&dyn Fn(i64) -> bool>, exe: Option<&str>) -> Vec<i64> {
    let kill: &dyn Fn(i64) -> bool = kill.unwrap_or(&terminate);
    let me = i64::from(std::process::id());
    let app_pid = running_app(root).and_then(|app| app["pid"].as_i64()).unwrap_or(0);
    let keep = [me, app_pid];
    let (mut current, mut stopped) = (Vec::new(), Vec::new());
    for record in registered_bridges(root) {
        let pid = record["pid"].as_i64().unwrap_or(0);
        if keep.contains(&pid) {
            continue;
        }
        if !alive(&record) {
            unregister_bridge(pid, root);
            continue;
        }
        if is_older(record["version"].as_str().unwrap_or_default(), version) {
            if kill(pid) {
                stopped.push(pid);
            }
            unregister_bridge(pid, root);
        } else {
            current.push(pid);
        }
    }
    let own_exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let exe = exe.map(str::to_string).unwrap_or(own_exe);
    let file_name = Path::new(&exe).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // A test copy has its own registry and a fresh install time: every Ducky would look old to it.
    let packaged = !exe.is_empty() && ducky_name(&file_name) && std::env::var_os("DUCKY_SANDBOX").is_none();
    if packaged {
        let installed = installed_at(&exe);
        for proc in processes.unwrap_or_else(ducky_processes) {
            let pid = proc.pid;
            if pid <= 0 || keep.contains(&pid) || current.contains(&pid) || stopped.contains(&pid) || !is_bridge(&proc) {
                continue;
            }
            let other_file = !proc.exe.is_empty() && !same_file(&proc.exe, &exe);
            let before_install = installed > 0.0 && proc.create_time < installed;
            if (other_file || before_install) && kill(pid) {
                stopped.push(pid);
            }
        }
    }
    stopped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_by_their_numbers() {
        assert!(is_older("1.2.467", "1.2.470") && !is_older("1.2.470", "1.2.470"));
        assert!(is_older("1.2", "1.2.1") && !is_older("1.2.0", "1.2"));
        assert!(is_older("1.2.9-beta", "1.2.10") && !is_older("", "1.2.3") && !is_older("x", "1.0"));
    }

    #[test]
    fn a_window_or_backend_is_never_a_bridge() {
        let p = |name: &str, args: &[&str]| DuckyProc { pid: 9, name: name.into(), exe: format!("C:/x/{name}"), cmdline: args.iter().map(|a| a.to_string()).collect(), create_time: 0.0 };
        assert!(is_bridge(&p("UEFN-Ducky-Bridge.exe", &["x"])));
        assert!(is_bridge(&p("UEFN-Ducky.exe", &["UEFN-Ducky.exe", "bridge"])));
        assert!(!is_bridge(&p("UEFN-Ducky.exe", &["UEFN-Ducky.exe"])));
        assert!(!is_bridge(&p("UEFN-Ducky.exe", &["UEFN-Ducky.exe", "bridge", "--backend"])));
        assert!(!is_bridge(&p("Ducky-Launcher.exe", &["x", "bridge"])));
    }

    #[test]
    fn older_registered_bridges_are_stopped_and_dead_ones_forgotten() {
        let root = std::env::temp_dir().join(format!("ducky-bridges-{}-{}", std::process::id(), now()));
        std::fs::create_dir_all(&root).unwrap();
        // This process stands in for a live bridge: its record, under another pid file name.
        let me = i64::from(std::process::id());
        let started = create_time(me);
        let live = |version: &str| json!({"pid": me, "version": version, "create_time": started});
        write(&root.join("old.json"), &live("1.0.0")).unwrap();
        write(&root.join("424242.json"), &json!({"pid": 424242, "version": "1.0.0", "create_time": 1.0})).unwrap();
        // This process is never stopped, whatever its record says.
        let killed = std::cell::RefCell::new(Vec::new());
        let kill = |pid: i64| {
            killed.borrow_mut().push(pid);
            true
        };
        assert!(stop_old_bridges("2.0.0", &root, Some(Vec::new()), Some(&kill), Some("")).is_empty());
        assert!(killed.borrow().is_empty());
        assert!(!root.join("424242.json").exists(), "a dead bridge's record is dropped");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_record_without_its_start_time_never_vouches_for_a_reused_pid() {
        let me = i64::from(std::process::id());
        let started = create_time(me);
        assert!(alive(&json!({"pid": me, "create_time": started})));
        assert!(!alive(&json!({"pid": me, "create_time": 0.0})), "no start time: could be anyone's pid");
        assert!(!alive(&json!({"pid": me})));
        assert!(!alive(&json!({"pid": me, "create_time": started - 60.0})), "another process's start");
        assert!(!ducky_name("explorer.exe") && ducky_name("UEFN-Ducky-Bridge.exe"));
    }
}

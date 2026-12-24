//! The app's [`Host`] for the island watch (`urc/island_watch.py`'s seams): which island
//! UEFN has open, whether the person is away, and the alert.
//!
//! The listener's health GET names the island once per watch; later rounds reuse that
//! answer while a UEFN process runs (a process check, no request), so an idle UEFN gets
//! no listener requests from the watch. [`wake`] asks again.
//!
//! The watch runs only in the app process: [`install`] marks it, and the first UEFN call
//! that works starts the watch ([`on_uefn_call_ok`]). A process that never installs (a
//! tool server) never runs one.

use std::path::{Component, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use super::listener::listener;
use crate::api::Api;
use crate::verse_editor::island_watch::{Host, WATCH};

/// `notifications.AWAY_S`: no keyboard or mouse input for this long is "away".
pub const AWAY_S: f64 = 120.0;
const HEALTH_TIMEOUT_S: f64 = 1.0;

static APP: OnceLock<Arc<Api>> = OnceLock::new();
/// The island the listener named for this watch ("" until asked).
static KNOWN: Mutex<String> = Mutex::new(String::new());
/// R6's notification (the toast and the account's bell), once it is set.
static ALERT: OnceLock<fn(&str, &str, &str)> = OnceLock::new();
/// A test's word on whether UEFN runs, so no test reads this PC's processes for it.
static RUNNING_FOR_TESTS: Mutex<Option<bool>> = Mutex::new(None);

fn known() -> std::sync::MutexGuard<'static, String> {
    KNOWN.lock().unwrap_or_else(|e| e.into_inner())
}

/// This is the app process: its UEFN calls start the island watch, and the bridge's lock
/// guard reads the watch's list through `api`.
pub fn install(api: Arc<Api>) {
    let _ = APP.set(api);
}

pub fn app() -> Option<&'static Arc<Api>> {
    APP.get()
}

/// Where the watch's alerts go. ponytail: until R6 sets it they show only as the watch's
/// `island_updates` panel event and in `ducky_get_status`.
pub fn set_alert(alert: fn(&str, &str, &str)) {
    let _ = ALERT.set(alert);
}

pub fn set_uefn_running_for_tests(running: Option<bool>) {
    *RUNNING_FOR_TESTS.lock().unwrap_or_else(|e| e.into_inner()) = running;
}

/// `editor_presence.uefn_running`: an `UnrealEditorFortnite*` process runs on this PC.
pub async fn uefn_running() -> bool {
    if let Some(running) = *RUNNING_FOR_TESTS.lock().unwrap_or_else(|e| e.into_inner()) {
        return running;
    }
    let scan = || crate::proc::recent().values().any(|p| p.name.to_lowercase().starts_with("unrealeditorfortnite"));
    tokio::task::spawn_blocking(scan).await.unwrap_or(false)
}

/// `os.path.normpath`: `.` and `..` folded, the OS's own separators. The disk is not read.
fn normpath(path: &str) -> String {
    let path = if cfg!(windows) { path.replace('/', "\\") } else { path.to_string() };
    let mut out = PathBuf::new();
    for part in std::path::Path::new(&path).components() {
        match part {
            Component::ParentDir if out.file_name().is_some() => drop(out.pop()),
            Component::CurDir => {}
            part => out.push(part),
        }
    }
    out.to_string_lossy().into_owned()
}

/// The app's host: the listener's health answer, the idle time, R6's alert.
pub struct AppHost;

impl Host for AppHost {
    async fn open_island(&self) -> String {
        let running = uefn_running().await;
        {
            let mut known = known();
            if !known.is_empty() {
                if running {
                    return known.clone();
                }
                known.clear(); // UEFN closed: the next UEFN may open another island
            }
        }
        if !running {
            return String::new(); // nothing listens: no connection at all
        }
        let Some(health) = listener().health(HEALTH_TIMEOUT_S).await else { return String::new() };
        if health["status"] != "ok" {
            return String::new();
        }
        let island = health["island_dir"].as_str().filter(|dir| !dir.is_empty()).map(normpath).unwrap_or_default();
        *known() = island.clone();
        island
    }

    fn away(&self) -> bool {
        idle_seconds().is_some_and(|idle| idle >= AWAY_S)
    }

    fn alert(&self, title: &str, status: &str, detail: &str) {
        if let Some(alert) = ALERT.get() {
            alert(title, status, detail);
        }
    }
}

/// The island UEFN has open, as the watch sees it (asks the listener only when needed).
pub async fn open_island() -> String {
    AppHost.open_island().await
}

/// A UEFN call just worked: UEFN is open, so watch its island. Nothing when the watch
/// runs already, or outside the app process.
pub fn on_uefn_call_ok() {
    let Some(api) = APP.get() else { return };
    if WATCH.running() {
        return;
    }
    known().clear(); // a new watch asks the listener once
    let api = Arc::clone(api);
    tokio::spawn(async move { WATCH.run(api, AppHost).await });
}

/// Check again now (after a pull or push made from this process), asking the listener
/// which island is open too.
pub fn wake() {
    known().clear();
    WATCH.wake();
}

/// `notifications._idle_seconds`: since the last keyboard or mouse input (None: unknown).
#[cfg(windows)]
pub fn idle_seconds() -> Option<f64> {
    #[repr(C)]
    struct LastInputInfo {
        size: u32,
        time: u32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetLastInputInfo(info: *mut LastInputInfo) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetTickCount() -> u32;
    }
    let mut info = LastInputInfo { size: std::mem::size_of::<LastInputInfo>() as u32, time: 0 };
    // SAFETY: `info` is a live, sized LASTINPUTINFO for the whole call.
    let ok = unsafe { GetLastInputInfo(&mut info) } != 0;
    // SAFETY: no arguments.
    let now = unsafe { GetTickCount() };
    ok.then(|| f64::from(now.wrapping_sub(info.time)) / 1000.0)
}

// ponytail: macOS reads Quartz's idle time in Python; never "away" here until it is ported.
#[cfg(not(windows))]
pub fn idle_seconds() -> Option<f64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normpath_folds_dots_like_python() {
        let sep = if cfg!(windows) { "\\" } else { "/" };
        assert_eq!(normpath("a/./b/../c"), format!("a{sep}c"));
        assert_eq!(normpath("a/b/"), format!("a{sep}b"));
    }
}

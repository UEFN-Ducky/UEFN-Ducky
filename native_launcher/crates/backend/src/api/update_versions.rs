//! The version folders Ducky downloads and switches to by itself (`frontend/app_versions.py`):
//!
//! ```text
//! %LOCALAPPDATA%\UEFN-Ducky\versions\
//!     app\              the version that runs (.ready written last, once every file checked out)
//!     app.next\         the downloaded update
//!     app.next.partial\ that download in progress
//!     app.previous\     the version before, the rollback
//!     boot.json         starts per version that never reached ready, and bad versions
//!     handover.json     window state left by the version that switched to a newer one
//!     current.json      the folder a start lands on, for Ducky-Launcher.exe
//! ```
//!
//! Every function here touches the disk: call them from `spawn_blocking`.
#![allow(clippy::disallowed_methods)] // blocking by design, see above

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::store::pyjson::{pystr, truthy};

pub const READY_MARKER: &str = ".ready";
pub const PARTIAL_SUFFIX: &str = ".partial";
pub const STABLE_DIR_NAME: &str = "app";
pub const NEXT_DIR_NAME: &str = "app.next";
pub const PREVIOUS_DIR_NAME: &str = "app.previous";
pub const APP_EXE: &str = "UEFN-Ducky.exe";
const BOOT_FILE: &str = "boot.json";
const HANDOVER_FILE: &str = "handover.json";
const CURRENT_FILE: &str = "current.json";
/// A version started this many times without reaching ready is bad: starts skip it.
const MAX_UNREADY_STARTS: i64 = 2;
/// The programs an app folder runs; a running one keeps the folder from being swapped.
/// Both layouts: `UEFN-Ducky.exe` is the Python app (older) or the launcher, with the Python
/// app in `host/` (newer); `Ducky-Launcher.exe` is the window (older) or its old name.
/// `Ducky-Sandbox-Exec.exe` is the walls helper an open sandbox terminal runs.
const EXE_NAMES: [&str; 7] = [
    APP_EXE,
    "UEFN-Ducky-Bridge.exe",
    "Ducky-Launcher.exe",
    "Ducky-Backend.exe",
    crate::sandbox::walls::CONSOLE_HELPER,
    "host/UEFN-Ducky.exe",
    "host/UEFN-Ducky-Bridge.exe",
];

/// `parse_version`: `major.minor.patch`, nothing else.
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let mut parts = text.trim().split('.');
    let mut next = || parts.next().filter(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())).and_then(|part| part.parse().ok());
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

fn now() -> f64 {
    crate::store::now()
}

/// An older `app-<version>` folder's version.
fn dashed(name: &str) -> Option<&str> {
    name.strip_prefix("app-").filter(|version| parse_version(version).is_some() && !version.contains(char::is_whitespace))
}

fn read_json(path: &Path) -> Option<Map<String, Value>> {
    serde_json::from_str::<Value>(&fs::read_to_string(path).ok()?).ok()?.as_object().cloned()
}

/// `_write_json`: written whole and flushed to disk before it takes the name.
pub fn write_json(path: &Path, data: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!("{}.{}.tmp", path.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    {
        use std::io::Write;
        let mut file = fs::File::create(&tmp)?;
        file.write_all(data.to_string().as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// `folder_version`: from an older `app-<v>` name, else its `.ready` marker; "" when unknown.
pub fn folder_version(folder: &Path) -> String {
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    if let Some(version) = dashed(&name) {
        return version.to_string();
    }
    let version = read_json(&folder.join(READY_MARKER)).map(|marker| marker.get("version").filter(|v| truthy(v)).map(pystr).unwrap_or_default()).unwrap_or_default();
    if parse_version(&version).is_some() && version == version.trim() { version } else { String::new() }
}

pub fn is_ready(folder: &Path) -> bool {
    folder.join(READY_MARKER).is_file() && folder.join(APP_EXE).is_file()
}

/// `in_use`: a Ducky program runs from `folder` (Windows refuses to open a running EXE
/// for writing).
pub fn in_use(folder: &Path) -> bool {
    EXE_NAMES.iter().any(|name| match fs::OpenOptions::new().read(true).write(true).open(folder.join(name)) {
        Ok(_) => false,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    })
}

/// `discard`: delete `folder`, renamed aside first so a half-deleted copy never keeps its name.
pub fn discard(folder: &Path) {
    if !folder.exists() {
        return;
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let doomed = folder.with_file_name(format!("{STABLE_DIR_NAME}.remove-{}-{stamp}", std::process::id()));
    if fs::rename(folder, &doomed).is_ok() {
        let _ = fs::remove_dir_all(&doomed);
    }
}

/// The versions folder of one app data folder.
#[derive(Clone, Debug)]
pub struct Versions {
    pub root: PathBuf,
}

impl Versions {
    pub fn of(app_data: &Path) -> Self {
        Versions { root: app_data.join("versions") }
    }

    pub fn stable(&self) -> PathBuf {
        self.root.join(STABLE_DIR_NAME)
    }

    pub fn next(&self) -> PathBuf {
        self.root.join(NEXT_DIR_NAME)
    }

    pub fn previous(&self) -> PathBuf {
        self.root.join(PREVIOUS_DIR_NAME)
    }

    /// `version_dir`: app, app.next or app.previous when it holds `version`, else the
    /// `app-<version>` name it would have had.
    pub fn version_dir(&self, version: &str) -> PathBuf {
        [self.stable(), self.next(), self.previous()]
            .into_iter()
            .find(|folder| !version.is_empty() && folder_version(folder) == version)
            .unwrap_or_else(|| self.root.join(format!("app-{version}")))
    }

    /// `ready_versions`: ready folders, newest first, one per version (app, then app.next,
    /// then app.previous, then an older `app-<v>`).
    pub fn ready_versions(&self) -> Vec<(String, PathBuf)> {
        let Ok(entries) = fs::read_dir(&self.root) else { return Vec::new() };
        let mut found: Vec<(String, usize, (u64, u64, u64), PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let rank = match name.as_str() {
                STABLE_DIR_NAME => 0,
                NEXT_DIR_NAME => 1,
                PREVIOUS_DIR_NAME => 2,
                other if dashed(other).is_some() => 3,
                _ => continue,
            };
            let path = entry.path();
            let version = folder_version(&path);
            let Some(key) = parse_version(&version) else { continue };
            if !path.is_dir() || !is_ready(&path) {
                continue;
            }
            match found.iter_mut().find(|row| row.0 == version) {
                Some(row) if rank < row.1 => *row = (version, rank, key, path),
                Some(_) => {}
                None => found.push((version, rank, key, path)),
            }
        }
        found.sort_by(|a, b| b.2.cmp(&a.2));
        found.into_iter().map(|(version, _, _, path)| (version, path)).collect()
    }

    pub fn read_boot(&self) -> Map<String, Value> {
        read_json(&self.root.join(BOOT_FILE)).unwrap_or_default()
    }

    fn boot_row(boot: &Map<String, Value>, version: &str) -> Map<String, Value> {
        boot.get(version).and_then(Value::as_object).cloned().unwrap_or_default()
    }

    pub fn is_bad(&self, version: &str) -> bool {
        Self::boot_row(&self.read_boot(), version).get("bad").is_some_and(truthy)
    }

    /// `record_start`: count a start of `version`; false, and the version marked bad, when
    /// it already failed to start [`MAX_UNREADY_STARTS`] times.
    pub fn record_start(&self, version: &str) -> bool {
        let mut boot = self.read_boot();
        let mut row = Self::boot_row(&boot, version);
        if row.get("bad").is_some_and(truthy) {
            return false;
        }
        let starts = row.get("starts").and_then(|starts| starts.as_i64().or_else(|| starts.as_f64().map(|f| f as i64))).unwrap_or(0);
        let ok = starts < MAX_UNREADY_STARTS;
        if ok {
            row.insert("starts".into(), json!(starts + 1));
        } else {
            row.insert("bad".into(), json!(true));
            row.insert("reason".into(), json!(format!("did not start {starts} times")));
            row.insert("at".into(), json!(now()));
        }
        boot.insert(version.to_string(), Value::Object(row));
        let _ = write_json(&self.root.join(BOOT_FILE), &Value::Object(boot));
        ok
    }

    /// `clear_starts`: `version` started fine, so its failed-start count goes back to zero.
    /// A bad mark stays. Without this every hop onto a version (an old build's start hand-off,
    /// an update switch) counted, and the third launch marked a healthy version bad: PCs on
    /// 1.2.498 saw '1.2.549 isn't ready.' and stayed on the old build.
    pub fn clear_starts(&self, version: &str) {
        let mut boot = self.read_boot();
        let mut row = Self::boot_row(&boot, version);
        if !row.get("starts").is_some_and(truthy) {
            return;
        }
        row.insert("starts".into(), json!(0));
        boot.insert(version.to_string(), Value::Object(row));
        let _ = write_json(&self.root.join(BOOT_FILE), &Value::Object(boot));
    }

    /// `write_handover`: window state for the version this one switches to.
    pub fn write_handover(&self, state: &Value) -> std::io::Result<()> {
        let mut state = state.as_object().cloned().unwrap_or_default();
        state.insert("at".into(), json!(now()));
        write_json(&self.root.join(HANDOVER_FILE), &Value::Object(state))
    }

    /// `take_handover`'s chats: the chats the previous version stopped for its switch, read
    /// once (the rest of the handover stays for the window). None past two minutes.
    pub fn take_handover_chats(&self) -> Vec<Value> {
        let path = self.root.join(HANDOVER_FILE);
        let Some(mut state) = read_json(&path) else { return Vec::new() };
        let Some(chats) = state.remove("chats") else { return Vec::new() };
        let _ = write_json(&path, &Value::Object(state.clone()));
        let fresh = now() - state.get("at").and_then(Value::as_f64).unwrap_or(0.0) < 120.0;
        if fresh { chats.as_array().cloned().unwrap_or_default() } else { Vec::new() }
    }

    /// `write_current`: point current.json at `version`'s folder when it is ready and not
    /// bad, else at the installed EXE's folder (`installed_dir`). Never fails.
    pub fn write_current(&self, version: &str, installed: &str, installed_dir: &Path) {
        let old = read_json(&self.root.join(CURRENT_FILE)).unwrap_or_default();
        let installed = if installed.is_empty() { old.get("installed").map(pystr).unwrap_or_default() } else { installed.to_string() };
        let folder = parse_version(version).map(|_| self.version_dir(version));
        let (version, place) = match folder.filter(|folder| is_ready(folder) && !self.is_bad(version)) {
            Some(folder) => (version.to_string(), format!("versions/{}", folder.file_name().unwrap_or_default().to_string_lossy())),
            None => (installed.clone(), installed_dir.to_string_lossy().to_string()),
        };
        let data = json!({"version": version, "dir": place, "installed": installed});
        if ["version", "dir", "installed"].iter().all(|key| old.get(*key) == data.get(*key)) {
            return;
        }
        let mut written = data.as_object().cloned().unwrap_or_default();
        written.insert("written".into(), json!(now()));
        let _ = write_json(&self.root.join(CURRENT_FILE), &Value::Object(written));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn temp(name: &str) -> Versions {
        let root = std::env::temp_dir().join(format!("ducky-versions-{name}-{}", std::process::id())).join("versions");
        let _ = fs::remove_dir_all(root.parent().unwrap());
        fs::create_dir_all(&root).unwrap();
        Versions { root }
    }

    pub(crate) fn ready(folder: &Path, version: &str) {
        fs::create_dir_all(folder).unwrap();
        fs::write(folder.join(APP_EXE), b"exe").unwrap();
        fs::write(folder.join(READY_MARKER), json!({"version": version}).to_string()).unwrap();
    }

    #[test]
    fn versions_are_read_from_names_and_markers_newest_first() {
        assert_eq!(parse_version(" 1.2.3 "), Some((1, 2, 3)));
        assert!(parse_version("1.2").is_none() && parse_version("1.2.3.4").is_none() && parse_version("1.2.x").is_none() && parse_version("1..3").is_none());
        let versions = temp("ready");
        ready(&versions.stable(), "1.0.0");
        ready(&versions.next(), "1.1.0");
        ready(&versions.root.join("app-0.9.0"), "");
        ready(&versions.root.join("app-1.1.0"), "1.1.0");
        fs::create_dir_all(versions.previous()).unwrap(); // no marker: not ready
        let names: Vec<_> = versions.ready_versions().into_iter().map(|(v, p)| (v, p.file_name().unwrap().to_string_lossy().to_string())).collect();
        assert_eq!(names, [("1.1.0".into(), "app.next".into()), ("1.0.0".into(), "app".into()), ("0.9.0".into(), "app-0.9.0".into())]);
        assert_eq!(versions.version_dir("1.1.0"), versions.next());
        assert_eq!(versions.version_dir("2.0.0"), versions.root.join("app-2.0.0"));
        assert!(!in_use(&versions.stable()));
        discard(&versions.next());
        assert!(!versions.next().exists());
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    /// An update from the older layout (the Python app at the root) to the newer one (the
    /// launcher is `UEFN-Ducky.exe`, the Python app in `host/`): both are ready versions, and
    /// a program running from either keeps its folder from being swapped.
    #[cfg(windows)]
    #[test]
    fn the_old_and_the_new_layout_are_both_versions_and_both_held_while_running() {
        use std::os::windows::fs::OpenOptionsExt;
        let versions = temp("layouts");
        let (old, new) = (versions.stable(), versions.next());
        ready(&old, "1.0.0");
        fs::write(old.join("Ducky-Launcher.exe"), b"exe").unwrap();
        ready(&new, "1.1.0");
        fs::create_dir_all(new.join("host")).unwrap();
        fs::write(new.join("host").join(APP_EXE), b"exe").unwrap();
        assert!(is_ready(&old) && is_ready(&new));
        assert_eq!(versions.ready_versions()[0].1, new);
        // Windows holds a running EXE: no write access, as a share mode of 0 here.
        let hold = |path: PathBuf| fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap();
        assert!(!in_use(&old) && !in_use(&new));
        let running = hold(old.join("Ducky-Launcher.exe"));
        assert!(in_use(&old) && !in_use(&new));
        drop(running);
        let plugin_host = hold(new.join("host").join(APP_EXE));
        assert!(in_use(&new) && !in_use(&old), "the plugin host in host/ holds the new folder");
        drop(plugin_host);
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn a_version_that_never_reached_ready_twice_is_bad() {
        let versions = temp("boot");
        assert!(versions.record_start("2.0.0") && versions.record_start("2.0.0") && !versions.is_bad("2.0.0"));
        assert!(!versions.record_start("2.0.0") && versions.is_bad("2.0.0") && !versions.record_start("2.0.0"));
        assert_eq!(versions.read_boot()["2.0.0"]["reason"], "did not start 2 times");

        let installed = versions.root.parent().unwrap().join("Programs");
        ready(&versions.next(), "3.0.0");
        versions.write_current("3.0.0", "1.0.0", &installed);
        let current = read_json(&versions.root.join(CURRENT_FILE)).unwrap();
        assert_eq!((&current["version"], &current["dir"], &current["installed"]), (&json!("3.0.0"), &json!("versions/app.next"), &json!("1.0.0")));
        versions.write_current("2.0.0", "", &installed); // bad: the install it is
        let current = read_json(&versions.root.join(CURRENT_FILE)).unwrap();
        assert_eq!((&current["version"], &current["dir"]), (&json!("1.0.0"), &json!(installed.to_string_lossy())));
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn a_version_that_started_fine_clears_its_count_and_a_bad_one_stays_bad() {
        let versions = temp("clear");
        versions.clear_starts("2.0.0"); // no row: nothing written
        assert!(versions.read_boot().is_empty());
        for _ in 0..3 {
            assert!(versions.record_start("2.0.0") && versions.record_start("2.0.0"));
            versions.clear_starts("2.0.0");
            assert_eq!(versions.read_boot()["2.0.0"]["starts"], 0);
        }
        assert!(!versions.is_bad("2.0.0"), "launches that each started fine never make it bad");
        assert!(versions.record_start("3.0.0") && versions.record_start("3.0.0") && !versions.record_start("3.0.0"));
        versions.clear_starts("3.0.0");
        assert!(versions.is_bad("3.0.0") && !versions.record_start("3.0.0"));
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn the_stopped_chats_are_taken_once_and_the_window_state_stays() {
        let versions = temp("handover");
        assert!(versions.take_handover_chats().is_empty());
        versions.write_handover(&json!({"hidden": true, "chats": [{"conv_id": "c1", "mode": "agent"}]})).unwrap();
        assert_eq!(versions.take_handover_chats(), [json!({"conv_id": "c1", "mode": "agent"})]);
        assert!(versions.take_handover_chats().is_empty(), "read once");
        assert_eq!(read_json(&versions.root.join(HANDOVER_FILE)).unwrap()["hidden"], true);
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }
}

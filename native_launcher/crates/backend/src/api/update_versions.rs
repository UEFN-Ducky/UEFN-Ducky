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

/// The uninstaller Setup puts beside the app (`release/installer/host/Uninstall.cs`), the
/// program Windows' Apps list runs.
pub const UNINSTALLER_EXE: &str = "Uninstall UEFN Ducky.exe";

/// The programs Setup puts in the install folder, which updates never rewrite (they only add
/// version folders): the starter that shortcuts, the Run key and `uefn-ducky://` open, its
/// older name, the backend and the uninstaller. PCs set up with 1.2.544 kept starting its
/// unsigned starter; and the one DLL the launcher loads, as `LAUNCHER_FILES` had it.
/// Second: copied in even when the install has none (a starter an antivirus took comes back,
/// or the next start from a shortcut fails). Third: a program of ours, so only a Windows
/// program signed by the publisher replaces it (the DLL is Microsoft's).
const INSTALL_FILES: [(&str, bool, bool); 5] = [
    (APP_EXE, true, true),
    ("Ducky-Launcher.exe", false, true),
    ("Ducky-Backend.exe", false, true),
    (UNINSTALLER_EXE, true, true),
    ("WebView2Loader.dll", false, false),
];

/// `install_health`'s folder in the app data folder: `install_health.json` (the install's
/// programs as the last ready start saw them, and the problem already told) and its log.
const HEALTH_DIR: &str = "launcher";
/// The old app's `good/Ducky-Launcher.exe` (the last whole root launcher): only its Python
/// `repair_launcher` read it, at a `UEFN-Ducky.exe bridge` start, which the forwarder now
/// sends to the Rust launcher; and the root `Ducky-Launcher.exe` is that forwarder, put back
/// by the refresh. Removed when found.
const OLD_GOOD_DIR: &str = "good";
const HEALTH_STATE: &str = "install_health.json";
const HEALTH_LOG: &str = "install_health.log";
const HEALTH_LOG_MAX: u64 = 256 * 1024;
const LAUNCHER_EXE: &str = "Ducky-Launcher.exe";
/// `install_health.FILES`: the root programs whose fingerprints are recorded.
const HEALTH_FILES: [&str; 3] = [LAUNCHER_EXE, APP_EXE, "UEFN-Ducky-Bridge.exe"];
const DAMAGED: &str = "Some installed files are damaged.";
const REPAIR: &str = "Run the latest UEFN Ducky Setup from uefnducky.org again to repair the installation. Your chats and settings are kept.";
/// The notice waits this long, so the window that shows it is up (Python told at ready).
const NOTICE_DELAY_S: u64 = 30;

/// Setup's uninstall entry, as `app_info::install` reads it (`MyAppId` of
/// `release/installer/UEFN-Ducky.iss` plus Inno's `_is1`). NEVER change.
#[cfg(windows)]
const UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{EAD694ED-E221-40B0-909B-AFFD7F683C9E}_is1";

/// `refresh_root_launcher` and `uninstaller_link.ensure`, for every program the install
/// folder starts: once this version started well, the install's starter, launcher, backend
/// and uninstaller become this version's signed ones, and the Apps list's Uninstall points
/// at that uninstaller. Blocking, never panics, never fails; does nothing in a test, a
/// sandbox copy, or a copy that doesn't run from the installed versions folder.
pub fn refresh_install() {
    let sandboxed = std::env::var_os("DUCKY_SANDBOX").is_some_and(|set| !set.is_empty());
    if cfg!(test) || !cfg!(windows) || sandboxed || std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() {
        return;
    }
    let refreshed = std::panic::catch_unwind(|| {
        let app_data = crate::app_data_dir();
        let versions = Versions::of(&app_data);
        let own = std::env::current_exe().ok()?.parent()?.to_path_buf();
        let info = installed_info(crate::api::app_info::install::info(&versions.root));
        let install = targets(&own, &info, &versions)?;
        let done = refresh_at(&own, &install, &info, &app_data.join(HEALTH_DIR), &publisher_signed, &mut write_uninstall_string, &mut tell_damaged);
        Some((install, done))
    });
    if let Ok(Some((install, Refreshed { replaced, registered, told }))) = refreshed {
        if !replaced.is_empty() || registered || told.is_some() {
            eprintln!("install refresh: {} replaced {replaced:?}, uninstaller registered: {registered}, told: {told:?}", install.display());
        }
    }
}

/// What [`refresh_at`] did.
#[derive(Debug, Default, PartialEq)]
struct Refreshed {
    replaced: Vec<&'static str>,
    registered: bool,
    /// The damage the person was told of this time (`stub_missing`, `stub_broken`).
    told: Option<&'static str>,
}

/// [`refresh_install`] on folders: refresh `install` from `own`, point the Apps list at its
/// uninstaller, then look after the install (the refresh often repairs the starter, so this
/// comes last). `health`: [`HEALTH_DIR`].
fn refresh_at(own: &Path, install: &Path, info: &Value, health: &Path, signed: &dyn Fn(&Path) -> bool, write: &mut dyn FnMut(&str) -> bool, notice: &mut dyn FnMut(&'static str)) -> Refreshed {
    let replaced = refresh_folder(own, install, signed);
    // Per-user installs only: the PC's entry and Program Files need administrator rights.
    let user = info.get("install_scope").and_then(Value::as_str) == Some("user");
    let registered = user && register_uninstaller(install, info.get("uninstall_command").and_then(Value::as_str).unwrap_or_default(), write);
    let told = look_after(install, health, &replaced, notice);
    Refreshed { replaced, registered, told }
}

/// `install::info` reads a copy whose install has no starter as portable (the starter is how
/// it knows the install): the registered folder still counts then, so its loss is told.
#[cfg(windows)]
fn installed_info(mut info: Value) -> Value {
    if info.get("installed") != Some(&Value::Bool(true)) {
        if let Some(location) = crate::api::app_info::install::location().filter(|location| location.is_dir() && !location.join(APP_EXE).exists()) {
            info["installed"] = true.into();
            info["install_location"] = location.to_string_lossy().to_string().into();
        }
    }
    info
}

#[cfg(not(windows))]
fn installed_info(info: Value) -> Value {
    info
}

/// `install_health.exe_ok`: `MZ`, a `PE` header, and every section's bytes inside the file.
/// A zero-filled or cut-short EXE (Windows: "This app can't run on your PC") is false.
fn exe_ok(path: &Path) -> bool {
    use std::io::Read;
    let Ok(file) = fs::File::open(path) else { return false };
    let Ok(size) = file.metadata().map(|meta| meta.len()) else { return false };
    let mut head = Vec::new();
    if file.take(64 * 1024).read_to_end(&mut head).is_err() || head.len() < 64 || !head.starts_with(b"MZ") {
        return false;
    }
    // Little-endian `n` bytes at `from`; 0 past the end.
    let at = |from: usize, n: usize| head.get(from..from + n).map_or(0, |bytes| bytes.iter().rev().fold(0u64, |sum, byte| (sum << 8) | u64::from(*byte)));
    let pe = at(60, 4) as usize;
    if pe + 24 > head.len() || &head[pe..pe + 4] != b"PE\0\0" {
        return false;
    }
    let sections = at(pe + 6, 2) as usize;
    let table = pe + 24 + at(pe + 20, 2) as usize;
    if sections == 0 || table + 40 * sections > head.len() {
        return false;
    }
    let end = (0..sections).map(|n| table + 40 * n).filter(|row| at(row + 16, 4) > 0).map(|row| at(row + 16, 4) + at(row + 20, 4)).max().unwrap_or(0);
    0 < end && end <= size
}

/// `install_health.fingerprint`: size, mtime, the first 4 KB's hash, whole program or not,
/// a zero-filled head; null when the file is not there.
fn fingerprint(path: &Path) -> Value {
    use sha1::{Digest, Sha1};
    use std::io::Read;
    let Ok(meta) = fs::metadata(path) else { return Value::Null };
    let mut head = Vec::new();
    if fs::File::open(path).and_then(|file| file.take(4096).read_to_end(&mut head)).is_err() {
        return Value::Null;
    }
    let mtime = meta.modified().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0.0, |at| (at.as_secs_f64() * 1000.0).round() / 1000.0);
    let sha: String = Sha1::digest(&head).iter().map(|byte| format!("{byte:02x}")).collect();
    json!({"size": meta.len(), "mtime": mtime, "head_sha1": sha, "ok": exe_ok(path), "zeros": !head.is_empty() && head.iter().all(|byte| *byte == 0)})
}

/// `install_health.stub_broken`, and a missing starter too: the problem's key (one notice
/// per key), None when the starter is a whole program.
fn starter_problem(install: &Path) -> Option<String> {
    let starter = install.join(APP_EXE);
    if !starter.exists() {
        return Some("missing".into());
    }
    if exe_ok(&starter) {
        return None;
    }
    let print = fingerprint(&starter);
    Some(format!("broken:{}:{}", print["size"], print["head_sha1"].as_str().unwrap_or_default()))
}

/// `install_health._log`: one JSON line, the log moved to `.1` past [`HEALTH_LOG_MAX`].
fn health_log(health: &Path, mut row: Value) {
    use std::io::Write;
    let path = health.join(HEALTH_LOG);
    if fs::create_dir_all(health).is_err() {
        return;
    }
    if fs::metadata(&path).is_ok_and(|meta| meta.len() > HEALTH_LOG_MAX) {
        let _ = fs::rename(&path, health.join(format!("{HEALTH_LOG}.1")));
    }
    row["at"] = json!(now());
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{row}");
    }
}

/// `install_health.after_ready` and `record("ready")`: log what the refresh replaced, drop
/// the old app's good-launcher folder, record the root programs, and tell of a missing or broken starter (only
/// Setup can put it back) once per problem: the same damage at the next start says nothing,
/// a healthy starter forgets it. Returns what was told.
fn look_after(install: &Path, health: &Path, replaced: &[&str], notice: &mut dyn FnMut(&'static str)) -> Option<&'static str> {
    let root = install.to_string_lossy().to_string();
    let state = read_json(&health.join(HEALTH_STATE)).unwrap_or_default();
    let same_root = state.get("root").and_then(Value::as_str) == Some(root.as_str());
    let noticed = state.get("noticed").and_then(Value::as_str).filter(|_| same_root).unwrap_or_default().to_string();
    if !replaced.is_empty() {
        health_log(health, json!({"event": "refreshed", "files": replaced}));
    }
    let good = health.join(OLD_GOOD_DIR);
    if good.is_dir() {
        let _ = fs::remove_dir_all(&good);
    }
    let problem = starter_problem(install);
    let told = match &problem {
        Some(key) if *key != noticed => {
            let event = if key == "missing" { "stub_missing" } else { "stub_broken" };
            health_log(health, json!({"event": event, "starter": fingerprint(&install.join(APP_EXE))}));
            notice(event);
            Some(event)
        }
        _ => None,
    };
    let files: Map<String, Value> = HEALTH_FILES.iter().map(|name| (name.to_string(), fingerprint(&install.join(name)))).collect();
    let body = json!({"root": root, "files": files, "by": "ready", "at": now(), "pid": std::process::id(), "noticed": problem.unwrap_or_default()});
    let _ = write_json(&health.join(HEALTH_STATE), &body);
    told
}

/// The notice (`notifications.alert` in Python) and its `error.code` count, on the app's
/// runtime once the window is up. Without the app (a CLI run) nothing is said.
fn tell_damaged(event: &'static str) {
    let (Some(api), Ok(runtime)) = (crate::bridge::island_host::app(), tokio::runtime::Handle::try_current()) else { return };
    let api = std::sync::Arc::clone(api);
    let (code, kind) = if event == "stub_missing" { ("install_stub_missing", "not_found") } else { ("install_stub_broken", "crash") };
    runtime.spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(NOTICE_DELAY_S)).await;
        let notice = crate::notify::Alert { title: "UEFN Ducky".into(), status: DAMAGED.into(), level: "error".into(), detail: REPAIR.into(), ..Default::default() };
        crate::notify::alert(&api, notice);
        // `install_health._track`: which program, as the site's list spells it.
        let row = json!({"code": code, "where": "other", "kind": kind, "reason": "uefn_ducky", "version": crate::api::site::app_version()});
        crate::api::usage::track(&api, "error.code", row.as_object().expect("an object")).await;
    });
}

/// The install folder to refresh from `own` (the folder this program runs from), or None:
/// only an install Setup made, only from a ready version in the installed versions folder,
/// and only between two folders of the newer layout (`host/` beside the starter; an older
/// install's root `UEFN-Ducky.exe` is the Python app, which the launcher can't replace).
fn targets(own: &Path, info: &Value, versions: &Versions) -> Option<PathBuf> {
    if info.get("installed") != Some(&Value::Bool(true)) {
        return None;
    }
    let location = info.get("install_location").and_then(Value::as_str).map(str::trim).filter(|location| !location.is_empty())?;
    let (install, own, root) = (Path::new(location).canonicalize().ok()?, own.canonicalize().ok()?, versions.root.canonicalize().ok()?);
    let a_version = versions.ready_versions().iter().any(|(_, folder)| folder.canonicalize().is_ok_and(|folder| folder == own));
    let layout = |folder: &Path| folder.join("host").is_dir();
    (a_version && install != own && !install.starts_with(&root) && layout(&install) && layout(&own)).then(|| PathBuf::from(location))
}

/// Replace each of [`INSTALL_FILES`] in `install` that differs from `own`'s, when `own`'s is
/// a Windows program and `signed` (`WebView2Loader.dll`, Microsoft's, needs neither). Returns
/// the names replaced; a failure leaves that file as it was (a folder that can't be written
/// keeps every file). Public for the launcher's test of a whole update.
pub fn refresh_folder(own: &Path, install: &Path, signed: &dyn Fn(&Path) -> bool) -> Vec<&'static str> {
    refresh_files(own, install, signed, &read_file)
}

fn read_file(path: &Path) -> std::io::Result<Vec<u8>> {
    fs::read(path)
}

/// [`refresh_folder`], with the reads through `read`. Each start after the first finds
/// every file the size and modified time of its source (a copy takes its source's time), and
/// reads nothing: these are several hundred MB while the window loads. The same size at
/// another time is compared once; equal bytes then get the source's time.
fn refresh_files(own: &Path, install: &Path, signed: &dyn Fn(&Path) -> bool, read: &dyn Fn(&Path) -> std::io::Result<Vec<u8>>) -> Vec<&'static str> {
    let mut done = Vec::new();
    for (name, add, exe) in INSTALL_FILES {
        let (src, dst, old) = (own.join(name), install.join(name), install.join(format!("{name}.old")));
        let _ = fs::remove_file(&old); // set aside by the last refresh while it ran
        let (Ok(source), installed) = (fs::metadata(&src), fs::metadata(&dst).ok()) else { continue };
        if !source.is_file() || (!add && !installed.as_ref().is_some_and(fs::Metadata::is_file)) {
            continue;
        }
        let time = source.modified().ok();
        let same_size = installed.as_ref().is_some_and(|installed| installed.len() == source.len());
        if same_size && time.is_some() && installed.as_ref().and_then(|installed| installed.modified().ok()) == time {
            continue;
        }
        let Ok(data) = read(&src) else { continue };
        if exe && !data.starts_with(b"MZ") {
            continue;
        }
        if same_size && read(&dst).is_ok_and(|now| now == data) {
            if let Some(time) = time {
                let _ = stamp(&dst, time);
            }
            continue;
        }
        if exe && !signed(&src) {
            continue;
        }
        match swap_in(&data, &dst, &old, time) {
            Ok(()) => done.push(name),
            Err(error) => eprintln!("install refresh: could not replace {}: {error}", dst.display()),
        }
    }
    done
}

/// Give `path` the modified time `time`. Only its attributes are opened, which Windows
/// allows on a running EXE.
fn stamp(path: &Path, time: std::time::SystemTime) -> std::io::Result<()> {
    let mut open = fs::OpenOptions::new();
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        open.access_mode(0x0100); // FILE_WRITE_ATTRIBUTES
    }
    #[cfg(not(windows))]
    open.write(true);
    open.open(path)?.set_modified(time)
}

/// Never writes over `dst` in place (a half-copied starter and Ducky won't start): the bytes
/// go to this process's own name, are flushed and read back, and only then take the name. A
/// running EXE can be renamed but not replaced, so it moves aside to `old` first, and comes
/// back when the swap fails. `time`: the copy's modified time (its source's).
fn swap_in(data: &[u8], dst: &Path, old: &Path, time: Option<std::time::SystemTime>) -> std::io::Result<()> {
    let tmp = dst.with_file_name(format!("{}.{}.new", dst.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    let swapped = copy_then_rename(data, &tmp, dst, old, time);
    if swapped.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    swapped
}

fn copy_then_rename(data: &[u8], tmp: &Path, dst: &Path, old: &Path, time: Option<std::time::SystemTime>) -> std::io::Result<()> {
    use std::io::Write;
    {
        let mut file = fs::File::create(tmp)?;
        file.write_all(data)?;
        if let Some(time) = time {
            file.set_modified(time)?;
        }
        file.sync_all()?;
    }
    if fs::read(tmp)? != data {
        return Err(std::io::Error::other("the copy does not match"));
    }
    match fs::rename(tmp, dst) {
        Ok(()) => Ok(()),
        Err(_) if dst.exists() => {
            fs::rename(dst, old)?;
            fs::rename(tmp, dst).inspect_err(|_| {
                let _ = fs::rename(old, dst);
            })
        }
        Err(error) => Err(error),
    }
}

/// Point the Apps list's Uninstall at the install's uninstaller when it names anything else;
/// `write` sets the entry's `UninstallString`. True when it was written.
fn register_uninstaller(install: &Path, current: &str, write: impl FnOnce(&str) -> bool) -> bool {
    let uninstaller = install.join(UNINSTALLER_EXE);
    let command = format!("\"{}\"", uninstaller.display());
    uninstaller.is_file() && current.trim() != command && write(&command)
}

/// Setup's per-user entry gets `command` as its `UninstallString`; an entry that isn't there
/// stays away. Inno's quiet uninstall command is left alone, so scripted uninstalls never
/// see a window.
#[cfg(windows)]
fn write_uninstall_string(command: &str) -> bool {
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ};

    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, name, data) = (wide(UNINSTALL_KEY), wide("UninstallString"), wide(command));
    let mut opened: HKEY = std::ptr::null_mut();
    // SAFETY: `key` ends in NUL and `opened` takes the one handle, closed below.
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_SET_VALUE, &mut opened) } != 0 {
        return false;
    }
    // SAFETY: `name` and `data` end in NUL; `data` holds the byte count given.
    let status = unsafe { RegSetValueExW(opened, name.as_ptr(), 0, REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32) };
    // SAFETY: the handle opened above, closed once.
    unsafe { RegCloseKey(opened) };
    status == 0
}

#[cfg(not(windows))]
fn write_uninstall_string(_command: &str) -> bool {
    false
}

/// `stage::authenticode_ok`, asked without a runtime: this runs on a blocking thread.
#[cfg(windows)]
fn publisher_signed(exe: &Path) -> bool {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let script = format!(
        "$s = Get-AuthenticodeSignature -LiteralPath '{}'; if ($s.Status -eq 'Valid') {{ $s.SignerCertificate.Subject }} else {{ 'INVALID ' + $s.Status }}",
        exe.to_string_lossy().replace('\'', "''")
    );
    let mut command = Command::new("powershell");
    // Without PSModulePath: started from PowerShell 7, Windows PowerShell has no Get-AuthenticodeSignature.
    command.args(["-NoProfile", "-NonInteractive", "-Command", &script]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).env_remove("PSModulePath").creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let Ok(mut child) = command.spawn() else { return false };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
    let mut out = String::new();
    child.stdout.take().is_some_and(|mut pipe| pipe.read_to_string(&mut out).is_ok()) && subject_is_publisher(out.trim())
}

#[cfg(not(windows))]
fn publisher_signed(_exe: &Path) -> bool {
    false
}

/// `stage::signer_is_publisher`: a valid signature whose subject's CN is exactly the publisher.
#[cfg(any(windows, test))]
fn subject_is_publisher(subject: &str) -> bool {
    !subject.starts_with("INVALID")
        && subject
            .split(',')
            .map(str::trim)
            .find_map(|part| part.strip_prefix("CN=").or_else(|| part.strip_prefix("cn=")))
            .is_some_and(|cn| cn.trim_matches('"').eq_ignore_ascii_case(super::stage::SIGNER))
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

    /// A version folder and an install folder of the newer layout: `host/` beside the
    /// programs. The version's programs are `new`, the install's `old` (each a Windows program).
    fn install_pair(name: &str) -> (Versions, PathBuf, PathBuf) {
        let versions = temp(name);
        let (own, install) = (versions.stable(), versions.root.parent().unwrap().join("Install"));
        ready(&own, "1.2.553");
        for folder in [&own, &install] {
            fs::create_dir_all(folder.join("host")).unwrap();
        }
        for (file, _, _) in INSTALL_FILES.iter().filter(|row| row.2) {
            fs::write(own.join(file), format!("MZ new {file}")).unwrap();
        }
        for file in [APP_EXE, "Ducky-Launcher.exe", "Ducky-Backend.exe"] {
            write_old(&install.join(file), format!("MZ old {file}").as_bytes());
        }
        (versions, own, install)
    }

    /// A file written long ago: its time never equals a fresh source's, even where the
    /// clock is coarse and both are written in the same tick.
    fn write_old(path: &Path, data: &[u8]) {
        fs::write(path, data).unwrap();
        let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(long_ago).unwrap();
    }

    fn modified(path: &Path) -> std::time::SystemTime {
        fs::metadata(path).unwrap().modified().unwrap()
    }

    fn installed(install: &Path) -> Value {
        json!({"installed": true, "install_location": install.to_string_lossy(), "install_scope": "user", "uninstall_command": "\"C:\\Old\\unins000.exe\""})
    }

    #[test]
    fn an_old_install_gets_the_new_signed_programs_and_its_uninstaller() {
        let (versions, own, install) = install_pair("refresh");
        fs::write(install.join("Ducky-Launcher.exe.old"), b"MZ set aside last time").unwrap();
        let done = refresh_folder(&own, &install, &|_| true);
        assert_eq!(done, [APP_EXE, "Ducky-Launcher.exe", "Ducky-Backend.exe", UNINSTALLER_EXE]);
        for (file, _, _) in INSTALL_FILES.iter().filter(|row| row.2) {
            assert_eq!(fs::read(install.join(file)).unwrap(), fs::read(own.join(file)).unwrap(), "{file}");
        }
        assert!(!install.join("Ducky-Launcher.exe.old").exists(), "the last refresh's leftover goes");
        let leftovers: Vec<_> = fs::read_dir(&install).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.ends_with(".new") || n.ends_with(".old")).collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        assert!(refresh_folder(&own, &install, &|_| true).is_empty(), "the same files again: nothing to do");
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn unsigned_or_not_a_program_or_missing_in_the_install_is_left_alone() {
        let (versions, own, install) = install_pair("unsigned");
        assert!(refresh_folder(&own, &install, &|_| false).is_empty());
        assert_eq!(fs::read(install.join(APP_EXE)).unwrap(), b"MZ old UEFN-Ducky.exe");
        assert!(!install.join(UNINSTALLER_EXE).exists());
        // Signed, but the starter is no Windows program and the install never had a launcher.
        fs::write(own.join(APP_EXE), b"not a program").unwrap();
        fs::remove_file(install.join("Ducky-Launcher.exe")).unwrap();
        let asked = std::cell::RefCell::new(Vec::new());
        let done = refresh_folder(&own, &install, &|exe| {
            asked.borrow_mut().push(exe.file_name().unwrap().to_string_lossy().to_string());
            true
        });
        assert_eq!(done, ["Ducky-Backend.exe", UNINSTALLER_EXE]);
        assert_eq!(*asked.borrow(), ["Ducky-Backend.exe", UNINSTALLER_EXE], "the signature is asked only of files to copy");
        assert_eq!(fs::read(install.join(APP_EXE)).unwrap(), b"MZ old UEFN-Ducky.exe");
        assert!(!install.join("Ducky-Launcher.exe").exists());
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn a_failed_copy_leaves_the_old_program_working() {
        let (versions, own, install) = install_pair("failed");
        // The starter's copy can't be made (a folder holds its name): that one stays as it was.
        let blocked = install.join(format!("{APP_EXE}.{}.new", std::process::id()));
        fs::create_dir_all(&blocked).unwrap();
        let done = refresh_folder(&own, &install, &|_| true);
        assert!(!done.contains(&APP_EXE), "{done:?}");
        assert_eq!(fs::read(install.join(APP_EXE)).unwrap(), b"MZ old UEFN-Ducky.exe");
        assert!(done.contains(&"Ducky-Backend.exe"), "the others still refresh: {done:?}");
        assert!(!install.join(format!("{APP_EXE}.old")).exists());
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    /// A file nobody may rename or write (share mode 0): the swap fails, the old program keeps
    /// its name and bytes, and no copy is left behind.
    #[cfg(windows)]
    #[test]
    fn a_locked_program_keeps_its_name_and_bytes() {
        use std::os::windows::fs::OpenOptionsExt;
        let (versions, own, install) = install_pair("locked");
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(install.join(APP_EXE)).unwrap();
        let done = refresh_folder(&own, &install, &|_| true);
        drop(held);
        assert!(!done.contains(&APP_EXE), "{done:?}");
        assert_eq!(fs::read(install.join(APP_EXE)).unwrap(), b"MZ old UEFN-Ducky.exe");
        assert!(!install.join(format!("{APP_EXE}.{}.new", std::process::id())).exists() && !install.join(format!("{APP_EXE}.old")).exists());
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn only_a_ready_installed_version_refreshes_the_install() {
        let (versions, own, install) = install_pair("targets");
        assert_eq!(targets(&own, &installed(&install), &versions), Some(install.clone()));
        // Portable, or the registry names no folder.
        assert_eq!(targets(&own, &json!({"installed": false, "install_location": install.to_string_lossy()}), &versions), None);
        assert_eq!(targets(&own, &json!({"installed": true, "install_location": " "}), &versions), None);
        // A copy outside the versions folder (a test or sandbox build, a portable copy).
        let elsewhere = versions.root.parent().unwrap().join("Downloads");
        ready(&elsewhere, "1.2.553");
        fs::create_dir_all(elsewhere.join("host")).unwrap();
        assert_eq!(targets(&elsewhere, &installed(&install), &versions), None);
        // The install itself, or a folder inside the versions folder.
        assert_eq!(targets(&own, &installed(&own), &versions), None);
        assert_eq!(targets(&install, &installed(&install), &versions), None);
        // An older install (no host/), and a version that is not ready.
        fs::remove_dir_all(install.join("host")).unwrap();
        assert_eq!(targets(&own, &installed(&install), &versions), None);
        fs::create_dir_all(install.join("host")).unwrap();
        fs::remove_file(own.join(READY_MARKER)).unwrap();
        assert_eq!(targets(&own, &installed(&install), &versions), None);
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn the_apps_list_points_at_the_install_uninstaller() {
        let (versions, _, install) = install_pair("uninstaller");
        let mut written = Vec::new();
        assert!(!register_uninstaller(&install, "", |c| {
            written.push(c.to_string());
            true
        }));
        assert!(written.is_empty(), "no uninstaller in the install: the entry stays");
        fs::write(install.join(UNINSTALLER_EXE), b"MZ").unwrap();
        let command = format!("\"{}\"", install.join(UNINSTALLER_EXE).display());
        assert!(register_uninstaller(&install, "\"C:\\Old\\unins000.exe\"", |c| {
            written.push(c.to_string());
            true
        }));
        assert_eq!(written, std::slice::from_ref(&command));
        assert!(!register_uninstaller(&install, &format!(" {command} "), |_| panic!("already pointed there")));
        assert!(!register_uninstaller(&install, "", |_| false), "a write that failed says so");
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn only_the_publisher_signs_and_a_test_never_touches_the_install() {
        assert!(subject_is_publisher("CN=Mindful Path Company, O=Mindful Path Company, C=US"));
        assert!(!subject_is_publisher("CN=Evil, O=Mindful Path Company") && !subject_is_publisher("INVALID NotSigned") && !subject_is_publisher(""));
        refresh_install(); // under the tests: returns at once, nothing read or written
    }

    /// The smallest whole Windows program `exe_ok` accepts: `MZ`, the PE header at 64, one
    /// section whose bytes (200..216) are in the file. `tag` makes two programs differ.
    fn program(tag: u8) -> Vec<u8> {
        let mut exe = vec![0u8; 216];
        exe[..2].copy_from_slice(b"MZ");
        exe[60] = 64;
        exe[64..68].copy_from_slice(b"PE\0\0");
        exe[70] = 1; // one section; no optional header, so the table starts at 88
        exe[104] = 16; // its raw size
        exe[108] = 200; // where its bytes start
        exe[215] = tag;
        exe
    }

    #[test]
    fn a_whole_program_is_told_from_a_zeroed_or_cut_short_one() {
        let versions = temp("exe-ok");
        let file = versions.root.join("x.exe");
        fs::write(&file, program(1)).unwrap();
        assert!(exe_ok(&file));
        assert_eq!(fingerprint(&file)["ok"], true);
        fs::write(&file, &program(1)[..210]).unwrap(); // the section runs past the end
        assert!(!exe_ok(&file));
        fs::write(&file, [0u8; 216]).unwrap();
        assert!(!exe_ok(&file) && fingerprint(&file)["zeros"] == true);
        fs::write(&file, b"MZ").unwrap();
        assert!(!exe_ok(&file) && !exe_ok(&versions.root.join("gone.exe")));
        assert!(fingerprint(&versions.root.join("gone.exe")).is_null());
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    /// An install of whole programs and its health folder.
    fn healthy_install(name: &str) -> (Versions, PathBuf, PathBuf) {
        let versions = temp(name);
        let (install, health) = (versions.root.parent().unwrap().join("Install"), versions.root.parent().unwrap().join(HEALTH_DIR));
        fs::create_dir_all(&install).unwrap();
        fs::write(install.join(APP_EXE), program(1)).unwrap();
        fs::write(install.join(LAUNCHER_EXE), program(2)).unwrap();
        (versions, install, health)
    }

    fn look(install: &Path, health: &Path) -> (Option<&'static str>, Vec<&'static str>) {
        let mut said = Vec::new();
        let told = look_after(install, health, &[], &mut |event| said.push(event));
        (told, said)
    }

    #[test]
    fn a_healthy_starter_says_nothing_and_its_programs_are_recorded() {
        let (versions, install, health) = healthy_install("healthy");
        assert_eq!(look(&install, &health), (None, vec![]));
        assert_eq!(look(&install, &health), (None, vec![]));
        let state = read_json(&health.join(HEALTH_STATE)).unwrap();
        assert_eq!((&state["root"], &state["by"], &state["noticed"]), (&json!(install.to_string_lossy()), &json!("ready"), &json!("")));
        assert_eq!(state["files"][APP_EXE]["ok"], true);
        assert!(state["files"]["UEFN-Ducky-Bridge.exe"].is_null());
        assert!(!health.join(OLD_GOOD_DIR).exists(), "no good launcher is copied");
        assert!(!health.join(HEALTH_LOG).exists(), "nothing to log");
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn the_old_apps_good_launcher_folder_goes_and_nothing_is_copied_back() {
        let (versions, install, health) = healthy_install("old-good");
        let good = health.join(OLD_GOOD_DIR);
        fs::create_dir_all(&good).unwrap();
        fs::write(good.join(LAUNCHER_EXE), program(9)).unwrap();
        assert_eq!(look(&install, &health), (None, vec![]));
        assert!(!good.exists(), "removed at the refresh");
        assert_eq!(look(&install, &health), (None, vec![]));
        assert!(!good.exists(), "and never made again");
        assert_eq!(fs::read(install.join(LAUNCHER_EXE)).unwrap(), program(2), "the install's launcher is left as it is");
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn a_missing_and_a_broken_starter_each_tell_once() {
        let (versions, install, health) = healthy_install("damaged");
        fs::remove_file(install.join(APP_EXE)).unwrap(); // an antivirus took it
        assert_eq!(look(&install, &health), (Some("stub_missing"), vec!["stub_missing"]));
        assert_eq!(look(&install, &health), (None, vec![]), "the second start with the same problem");
        fs::write(install.join(APP_EXE), [0u8; 4096]).unwrap(); // zero-filled
        assert_eq!(look(&install, &health), (Some("stub_broken"), vec!["stub_broken"]));
        assert_eq!(look(&install, &health), (None, vec![]));
        fs::write(install.join(APP_EXE), b"MZ cut short").unwrap(); // broken another way: a new problem
        assert_eq!(look(&install, &health), (Some("stub_broken"), vec!["stub_broken"]));
        // Healthy again forgets the problem: the same loss later is told again.
        fs::write(install.join(APP_EXE), program(1)).unwrap();
        assert_eq!(look(&install, &health), (None, vec![]));
        fs::remove_file(install.join(APP_EXE)).unwrap();
        assert_eq!(look(&install, &health).0, Some("stub_missing"));
        let log = fs::read_to_string(health.join(HEALTH_LOG)).unwrap();
        let events: Vec<String> = log.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()["event"].as_str().unwrap().to_string()).collect();
        assert_eq!(events, ["stub_missing", "stub_broken", "stub_broken", "stub_missing"]);
        // Another install folder: what was told for the old one doesn't count.
        let state = read_json(&health.join(HEALTH_STATE)).unwrap();
        assert_eq!(state["noticed"], "missing");
        let other = versions.root.parent().unwrap().join("Other");
        fs::create_dir_all(&other).unwrap();
        assert_eq!(look(&other, &health).0, Some("stub_missing"));
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    /// The caller: the refresh runs first and the health check after it, so a starter the
    /// refresh can put back is never told, and one it can't is told once.
    #[test]
    fn the_refresh_looks_after_the_install_it_refreshed() {
        let (versions, own, install) = install_pair("refresh-health");
        let health = versions.root.parent().unwrap().join(HEALTH_DIR);
        fs::write(own.join(APP_EXE), program(3)).unwrap();
        fs::remove_file(install.join(APP_EXE)).unwrap();
        let info = installed(&install);
        let run = |signed: bool| {
            let mut said = Vec::new();
            let done = refresh_at(&own, &install, &info, &health, &|_| signed, &mut |_| true, &mut |event| said.push(event));
            (done, said)
        };
        // Unsigned: nothing can be copied, the missing starter is told once.
        let (done, said) = run(false);
        assert_eq!((done.told, said), (Some("stub_missing"), vec!["stub_missing"]));
        assert!(done.replaced.is_empty() && !done.registered, "no uninstaller in the install yet");
        assert_eq!(run(false).1, Vec::<&str>::new());
        // Signed: the refresh puts the starter back, so the check finds it whole.
        let (done, said) = run(true);
        assert!(done.replaced.contains(&APP_EXE) && done.registered && done.told.is_none() && said.is_empty(), "{done:?}");
        assert_eq!(fs::read(install.join(APP_EXE)).unwrap(), program(3));
        assert!(fs::read_to_string(health.join(HEALTH_LOG)).unwrap().contains("\"refreshed\""));
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    /// `refresh_files` with every read and signature question counted: (replaced, reads, asked).
    fn counted(own: &Path, install: &Path) -> (Vec<&'static str>, usize, usize) {
        let (reads, asked) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let read = |path: &Path| {
            reads.set(reads.get() + 1);
            fs::read(path)
        };
        let signed = |_: &Path| {
            asked.set(asked.get() + 1);
            true
        };
        let done = refresh_files(own, install, &signed, &read);
        (done, reads.get(), asked.get())
    }

    #[test]
    fn a_second_start_reads_nothing_and_asks_for_no_signature() {
        let (versions, own, install) = install_pair("second-start");
        let (done, reads, asked) = counted(&own, &install);
        assert_eq!(done, [APP_EXE, "Ducky-Launcher.exe", "Ducky-Backend.exe", UNINSTALLER_EXE]);
        assert!(reads > 0 && asked == 4, "{reads} {asked}");
        for file in done {
            assert_eq!(modified(&install.join(file)), modified(&own.join(file)), "{file} takes its source's time");
        }
        assert_eq!(counted(&own, &install), (vec![], 0, 0), "the same size and time: nothing read, nothing asked");
        let _ = fs::remove_dir_all(versions.root.parent().unwrap());
    }

    #[test]
    fn the_same_bytes_at_another_time_are_read_once_and_a_change_still_lands() {
        let root = temp("same-bytes").root.parent().unwrap().to_path_buf();
        let (own, install) = (root.join("own"), root.join("install"));
        for folder in [&own, &install] {
            fs::create_dir_all(folder).unwrap();
        }
        let backend = "Ducky-Backend.exe";
        fs::write(own.join(backend), b"MZ same").unwrap();
        write_old(&install.join(backend), b"MZ same"); // Setup's copy: equal bytes, its own time
        assert_eq!(counted(&own, &install), (vec![], 2, 0), "compared once, nothing to replace");
        assert_eq!(modified(&install.join(backend)), modified(&own.join(backend)), "and given the source's time");
        assert_eq!(counted(&own, &install), (vec![], 0, 0), "never read again");
        // A new version: other bytes of the same size, at another time.
        write_old(&own.join(backend), b"MZ diff");
        fs::OpenOptions::new().write(true).open(own.join(backend)).unwrap().set_modified(std::time::SystemTime::now()).unwrap();
        assert_eq!(counted(&own, &install), (vec![backend], 2, 1));
        assert_eq!(fs::read(install.join(backend)).unwrap(), b"MZ diff");
        // Another size is never compared: the source is read, the install's copy isn't.
        fs::write(own.join(backend), b"MZ longer now").unwrap();
        assert_eq!(counted(&own, &install), (vec![backend], 1, 1));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_webview_loader_follows_without_a_signature_only_where_the_install_has_one() {
        let root = temp("webview").root.parent().unwrap().to_path_buf();
        let (own, install) = (root.join("own"), root.join("install"));
        for folder in [&own, &install] {
            fs::create_dir_all(folder).unwrap();
        }
        let dll = "WebView2Loader.dll";
        fs::write(own.join(dll), b"a new loader").unwrap();
        assert_eq!(counted(&own, &install), (vec![], 0, 0), "the install has none: nothing read or added");
        assert!(!install.join(dll).exists());
        write_old(&install.join(dll), b"the old loader");
        assert_eq!(counted(&own, &install), (vec![dll], 1, 0), "Microsoft's file: no MZ or publisher rule");
        assert_eq!(fs::read(install.join(dll)).unwrap(), b"a new loader");
        assert_eq!(counted(&own, &install), (vec![], 0, 0));
        let _ = fs::remove_dir_all(&root);
    }
}

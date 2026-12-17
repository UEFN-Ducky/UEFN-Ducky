//! Roll back an update whose Rust backend never said hello.
//!
//! A version started by an update carries `UEFN_DUCKY_SWITCHED_FROM` (the version it
//! replaced, `update_switch::launch`). When its `Ducky-Backend` misses the hello deadline,
//! [`plan`] marks it bad in `versions/boot.json` (the updater's `is_bad` then never stages,
//! switches to or points current.json at it again), points `current.json` back at the version
//! it came from and returns the start of that version's launcher with `--after-update <pid>`;
//! this launcher then exits.
//!
//! Never once ducky.db moved on during the start ([`db_moved`]): an upgraded file is one-way,
//! and the version it came from refuses it ("ducky.db is at schema N but this app knows up to
//! N-1": no projects, and this version marked bad, so no update ever came back).

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::repoint::{Spawn, CURRENT_FILE, LAUNCHER_EXE, SLOT_DIRS, VERSIONS_DIR};

/// `update_switch::SWITCHED_FROM_ENV`.
pub const SWITCHED_FROM_ENV: &str = "UEFN_DUCKY_SWITCHED_FROM";
/// `update_switch::AFTER_UPDATE_ARG`: the started version waits for this pid to exit.
pub const AFTER_UPDATE_ARG: &str = "--after-update";
const BOOT_FILE: &str = "boot.json";
const DB_FILE: &str = "ducky.db";
/// `native_switch`'s backend EXE: it names the failed version's UEFN-Ducky.exe.
const BACKEND_EXE_ENV: &str = "UEFN_DUCKY_BACKEND_EXE";

fn read_map(path: &Path) -> Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Written whole, then renamed over the old file.
fn write_map(path: &Path, map: Map<String, Value>) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, Value::Object(map).to_string())?;
    std::fs::rename(&tmp, path)
}

/// `update_versions::folder_version`: an `app-<v>` name, else the `.ready` marker's version.
fn folder_version(dir: &Path) -> String {
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    match name.strip_prefix("app-") {
        Some(v) => v.to_string(),
        None => read_map(&dir.join(".ready")).get("version").and_then(Value::as_str).unwrap_or_default().to_string(),
    }
}

fn is_bad(boot: &Map<String, Value>, version: &str) -> bool {
    boot.get(version).and_then(|row| row.get("bad")).and_then(Value::as_bool).unwrap_or(false)
}

/// ducky.db's schema now; None when there is no readable file.
pub fn db_schema(app_data: &Path) -> Option<i64> {
    backend::store::migrate::schema_of(&app_data.join(DB_FILE))
}

/// Whether ducky.db moved on since `before` (read before this start's backend ran): a newer
/// schema, a file it created, or one it can no longer read. Any of those, and the version
/// this one came from may refuse it.
pub fn db_moved(before: Option<i64>, now: Option<i64>) -> bool {
    match (before, now) {
        (Some(before), Some(now)) => now > before,
        (None, None) => false,
        _ => true,
    }
}

/// The ready folder holding `version` with its launcher: app.previous first (the rollback
/// slot), then an older `app-<v>`, then the other slots.
fn version_dir(versions: &Path, version: &str) -> Option<PathBuf> {
    let dashed = format!("app-{version}");
    let slots = [SLOT_DIRS[2], dashed.as_str(), SLOT_DIRS[0], SLOT_DIRS[1]].map(|n| versions.join(n));
    slots.into_iter().find(|d| d.join(".ready").is_file() && d.join(LAUNCHER_EXE).is_file() && folder_version(d) == version)
}

/// The rollback for this start, or None when it was no update (`from` empty or the same
/// version), `from` is bad itself, its folder is gone, or ducky.db moved on since
/// `schema_before` ([`db_moved`]). Marks `failed` bad and repoints current.json only when
/// a rollback target exists.
pub fn plan(app_data: &Path, from: &str, failed: &str, pid: u32, args: &[std::ffi::OsString], schema_before: Option<i64>) -> Option<Spawn> {
    let from = from.trim();
    if from.is_empty() || from == failed {
        return None;
    }
    let versions = app_data.join(VERSIONS_DIR);
    let mut boot = read_map(&versions.join(BOOT_FILE));
    if is_bad(&boot, from) {
        return None;
    }
    let dir = version_dir(&versions, from)?;
    if db_moved(schema_before, db_schema(app_data)) {
        return None;
    }
    let mut row = boot.get(failed).and_then(Value::as_object).cloned().unwrap_or_default();
    row.insert("bad".into(), json!(true));
    row.insert("reason".into(), json!("backend missed its hello"));
    boot.insert(failed.to_string(), Value::Object(row));
    // The bad mark first: current.json is only repointed once boot.json says why, so the
    // two never disagree. Either way this start still runs the previous version.
    if write_map(&versions.join(BOOT_FILE), boot).is_ok() {
        let mut current = read_map(&versions.join(CURRENT_FILE));
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        current.insert("version".into(), json!(from));
        current.insert("dir".into(), json!(format!("{VERSIONS_DIR}/{name}")));
        let _ = write_map(&versions.join(CURRENT_FILE), current);
    }
    // The update's own `--after-update` and `--background` stay with it; this pid replaces them.
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == AFTER_UPDATE_ARG {
            it.next();
        } else {
            rest.push(a.clone());
        }
    }
    let mut spawn = Spawn::hop(dir.join(LAUNCHER_EXE), &[vec![AFTER_UPDATE_ARG.into(), pid.to_string().into()], rest].concat());
    // Not an update start (no second rollback), and its own backend, not the failed one's.
    spawn.env.push((SWITCHED_FROM_ENV.into(), String::new()));
    spawn.env.push((BACKEND_EXE_ENV.into(), String::new()));
    Some(spawn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ducky-rollback-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(VERSIONS_DIR)).unwrap();
        d
    }

    fn ready(app_data: &Path, slot: &str, version: &str) -> PathBuf {
        let dir = app_data.join(VERSIONS_DIR).join(slot);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".ready"), json!({"version": version}).to_string()).unwrap();
        std::fs::write(dir.join(LAUNCHER_EXE), b"MZ").unwrap();
        dir
    }

    #[test]
    fn a_failed_update_starts_the_previous_version_and_is_marked_bad() {
        let d = scratch("back");
        ready(&d, "app", "1.3.0");
        let previous = ready(&d, "app.previous", "1.2.9");
        let v = d.join(VERSIONS_DIR);
        std::fs::write(v.join(CURRENT_FILE), r#"{"version":"1.3.0","dir":"versions/app","installed":"1.2.0"}"#).unwrap();
        let args: Vec<OsString> = vec!["--after-update".into(), "77".into(), "--background".into()];
        let spawn = plan(&d, "1.2.9", "1.3.0", 42, &args, None).expect("rollback");
        assert_eq!(spawn.exe, previous.join(LAUNCHER_EXE));
        assert_eq!(spawn.args, ["--after-update", "42", "--background"].map(OsString::from).to_vec());
        assert!(spawn.env.contains(&(SWITCHED_FROM_ENV.into(), String::new())));
        assert!(spawn.env.contains(&(BACKEND_EXE_ENV.into(), String::new())));
        let boot = read_map(&v.join(BOOT_FILE));
        assert!(is_bad(&boot, "1.3.0") && !is_bad(&boot, "1.2.9"));
        let current = read_map(&v.join(CURRENT_FILE));
        assert_eq!((current["version"].as_str(), current["dir"].as_str()), (Some("1.2.9"), Some("versions/app.previous")));
        assert_eq!(current["installed"], "1.2.0");
        // The rolled-back start carries no SWITCHED_FROM: it never rolls back again.
        assert!(plan(&d, "", "1.2.9", 1, &[], None).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn no_rollback_without_a_ready_good_previous_version() {
        let d = scratch("none");
        let v = d.join(VERSIONS_DIR);
        // Not an update start.
        assert!(plan(&d, "1.3.0", "1.3.0", 1, &[], None).is_none());
        // The version it came from is gone: nothing is marked.
        assert!(plan(&d, "1.2.9", "1.3.0", 1, &[], None).is_none());
        assert!(!v.join(BOOT_FILE).exists());
        // An older `app-<v>` folder counts too.
        let dashed = ready(&d, "app-1.2.9", "");
        assert_eq!(plan(&d, "1.2.9", "1.3.0", 1, &[], None).map(|s| s.exe), Some(dashed.join(LAUNCHER_EXE)));
        // A bad target is never started.
        std::fs::write(v.join(BOOT_FILE), r#"{"1.2.9":{"bad":true}}"#).unwrap();
        assert!(plan(&d, "1.2.9", "1.3.0", 1, &[], None).is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unwritable_boot_json_leaves_current_json_alone() {
        let d = scratch("unwritable");
        let previous = ready(&d, "app.previous", "1.2.9");
        let v = d.join(VERSIONS_DIR);
        let current = r#"{"version":"1.3.0","dir":"versions/app"}"#;
        std::fs::write(v.join(CURRENT_FILE), current).unwrap();
        std::fs::create_dir_all(v.join(BOOT_FILE)).unwrap(); // a folder where boot.json goes: its write fails
        let spawn = plan(&d, "1.2.9", "1.3.0", 1, &[], None).expect("this start still rolls back");
        assert_eq!(spawn.exe, previous.join(LAUNCHER_EXE));
        assert_eq!(std::fs::read_to_string(v.join(CURRENT_FILE)).unwrap(), current);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn db_moved_on_newer_created_or_unreadable() {
        assert!(!db_moved(None, None) && !db_moved(Some(28), Some(28)) && !db_moved(Some(28), Some(27)));
        assert!(db_moved(Some(28), Some(29)) && db_moved(None, Some(29)) && db_moved(Some(28), None));
    }

    #[test]
    fn no_rollback_once_the_start_upgraded_ducky_db() {
        let d = scratch("schema");
        ready(&d, "app.previous", "1.2.9");
        let v = d.join(VERSIONS_DIR);
        let current = r#"{"version":"1.3.0","dir":"versions/app"}"#;
        std::fs::write(v.join(CURRENT_FILE), current).unwrap();
        let db = d.join(DB_FILE);
        backend::store::migrate::upgrade(&db, 2).unwrap();
        assert_eq!(db_schema(&d), Some(2));
        // The update's backend upgraded the file before it failed: 1.2.9 may refuse it.
        backend::store::migrate::upgrade(&db, 3).unwrap();
        assert!(plan(&d, "1.2.9", "1.3.0", 1, &[], Some(2)).is_none());
        // Nor a file this start created.
        assert!(plan(&d, "1.2.9", "1.3.0", 1, &[], None).is_none());
        assert!(!v.join(BOOT_FILE).exists(), "nothing marked bad");
        assert_eq!(std::fs::read_to_string(v.join(CURRENT_FILE)).unwrap(), current);
        // The schema it started with: the rollback goes ahead.
        assert!(plan(&d, "1.2.9", "1.3.0", 1, &[], Some(3)).is_some());
        let _ = std::fs::remove_dir_all(&d);
    }
}

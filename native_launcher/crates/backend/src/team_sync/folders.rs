//! Team folders, core's side (`uefn_plugins/team_folders.py` and the `team_folders` area's
//! own helpers in `team_engine.py`): reading and checking a manifest's `team_folders`
//! declarations, the names and project ids folder copies are kept under, and deleting a
//! folder without following its junctions.
//!
//! ponytail: the rest of the area (binding, switching, offers, the team copies) is the
//! Ducky Account engine, a Store plugin backend that stays in the sidecar.
//! [`project_id_for`] is [`project_id_from`] with the island's mount name read by
//! `api::project_paths::island_mount_name`. `current_project_root` stays with the settings
//! reader's callers.

#![allow(clippy::disallowed_methods)] // sync file work only: async callers wrap it in spawn_blocking

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::files::paths::{abs_path, normcase};
use crate::store::pyjson::repr;

pub const TOKENS: [&str; 2] = ["{LOCALAPPDATA}", "{PROJECT}"];
pub const UNITS: [&str; 3] = ["*", ".", "file"];
pub const LOCKS: [&str; 2] = ["unit", "none"];
pub const AFTER_PULL: [&str; 2] = ["notify", "reload"];
pub const ON_LOCKED: [&str; 2] = ["readonly", "quarantine"];
pub const FIELDS: [&str; 9] = ["id", "root", "unit", "lock", "last", "ignore", "after_pull", "on_locked", "merge"];
pub const MAX_FOLDERS: usize = 8;
pub const MAX_GLOBS: usize = 64;
pub const MAX_ROOT: usize = 200;
pub const APP_DIR: &str = "UEFN-Ducky";
/// The app's own folders under `%LOCALAPPDATA%/UEFN-Ducky`: never a plugin's to declare.
pub const CORE_DIRS: [&str; 25] = [
    "scopes", "uefn_plugins", "skill_packs", "ai_plugins", "mcp_plugins", "snapshots", "legacy", "listener",
    "backups", "exports", "imports", "plugin_local", "coding_agents", "webview2_browser", "chats", "workspace",
    "ducky.db", "ducky.db-wal", "ducky.db-shm", "uefn_plugin_cache", "uefn_plugin_prefs",
    // The Browser tab's website logins and extensions, and the app window's own page data.
    "browser_logins", "browser_extensions", "webview2_browser_private", "webview",
];
pub const PULLING: &str = "Getting {team}'s files… {pct}%";
pub const TEST_RUNNING: &str = "A test of {plugin} is running. Try again when it finishes.";

static ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,31}$").expect("a valid regex"));

/// One declared folder (`Folder`).
#[derive(Clone, Debug, PartialEq)]
pub struct Folder {
    pub id: String,
    pub root: String,
    pub unit: String,
    pub lock: String,
    pub last: Vec<String>,
    pub ignore: Vec<String>,
    pub after_pull: String,
    pub on_locked: String,
    pub merge: Vec<String>,
}

impl Folder {
    /// Kept per project (`{PROJECT}/...`), not per PC.
    pub fn project(&self) -> bool {
        self.root.starts_with("{PROJECT}/")
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "root": self.root, "unit": self.unit, "lock": self.lock, "last": self.last,
            "ignore": self.ignore, "after_pull": self.after_pull, "on_locked": self.on_locked, "merge": self.merge,
            "project": self.project(),
        })
    }
}

fn casefold(text: &str) -> String {
    caseless::default_case_fold_str(text)
}

fn quote(text: &str) -> String {
    repr(&Value::String(text.to_string()))
}

/// `_ID_RE.match`: Python's `$` also matches before one final newline.
fn id_ok(id: &str) -> bool {
    ID_RE.is_match(id.strip_suffix('\n').unwrap_or(id))
}

fn bad_char(ch: char) -> bool {
    matches!(ch, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*') || (ch as u32) < 0x20
}

fn root_errors(root: &Value, at: &str) -> Vec<String> {
    let usage = format!("{at} \"root\" must start with {{LOCALAPPDATA}}/UEFN-Ducky/ or {{PROJECT}}/, e.g. \"{{LOCALAPPDATA}}/UEFN-Ducky/<plugin>/data\".");
    let Some(root) = root.as_str().filter(|root| !root.is_empty()) else { return vec![usage] };
    let Some((token, rest)) = root.split_once('/') else { return vec![usage] };
    if !TOKENS.contains(&token) || rest.is_empty() {
        return vec![usage];
    }
    if root.chars().count() > MAX_ROOT {
        return vec![format!("{at} \"root\" is over {MAX_ROOT} characters: use a shorter path.")];
    }
    let segments: Vec<&str> = rest.split('/').collect();
    for seg in &segments {
        if seg.is_empty() || *seg == "." || *seg == ".." || seg.chars().any(bad_char) || *seg != seg.trim_end_matches([' ', '.']) {
            return vec![format!("{at} \"root\" {} has a bad part {}: use plain folder names separated by /, without .. or \\.", quote(root), quote(seg))];
        }
    }
    if token == "{LOCALAPPDATA}" {
        if casefold(segments[0]) != casefold(APP_DIR) || segments.len() < 2 {
            return vec![format!("{at} \"root\" {} must be inside {{LOCALAPPDATA}}/UEFN-Ducky/, e.g. \"{{LOCALAPPDATA}}/UEFN-Ducky/<plugin>/data\".", quote(root))];
        }
        if CORE_DIRS.contains(&casefold(segments[1]).as_str()) {
            return vec![format!(
                "{at} \"root\" {} is one of the app's own folders: use a folder of the plugin's own, e.g. \"{{LOCALAPPDATA}}/UEFN-Ducky/<plugin>/data\".",
                quote(root)
            )];
        }
    }
    Vec::new()
}

fn glob_errors(name: &str, value: &Value, at: &str) -> Vec<String> {
    let globs: Vec<&str> = match value {
        Value::Null => return Vec::new(),
        Value::Array(items) if items.iter().all(Value::is_string) => items.iter().filter_map(Value::as_str).collect(),
        _ => return vec![format!("{at} \"{name}\" must be a list of globs, e.g. [\"*/history.json\", \"**/*.tmp\"].")],
    };
    if globs.len() > MAX_GLOBS {
        return vec![format!("{at} \"{name}\" has {} globs: {MAX_GLOBS} at most.", globs.len())];
    }
    for glob in globs {
        if glob.is_empty() || glob.starts_with('/') || glob.contains('\\') || glob.split('/').any(|part| part == "..") || glob.chars().count() > 200 {
            return vec![format!(
                "{at} \"{name}\" glob {} isn't a relative glob: use / between parts, no .. and no leading /, e.g. \"*/history.json\" or \"**/*.tmp\".",
                quote(glob)
            )];
        }
    }
    Vec::new()
}

fn choice_error(entry: &Map<String, Value>, name: &str, allowed: &[&str], at: &str) -> Vec<String> {
    match entry.get(name) {
        None => Vec::new(),
        Some(Value::String(got)) if allowed.contains(&got.as_str()) => Vec::new(),
        Some(got) => {
            let choices: Vec<String> = allowed.iter().map(|one| format!("\"{one}\"")).collect();
            vec![format!("{at} \"{name}\" is {}: use {}.", repr(got), choices.join(" or "))]
        }
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(|glob| glob.as_str().map(str::to_string)).collect()
}

fn entry(raw: &Value, index: usize) -> (Vec<String>, Option<Folder>) {
    let Some(entry) = raw.as_object() else {
        return (vec![format!("plugin.json \"team_folders\" entry {} must be an object with \"id\", \"root\" and \"unit\".", index + 1)], None);
    };
    let fid = entry.get("id").and_then(Value::as_str);
    let at = match fid.filter(|fid| !fid.is_empty()) {
        Some(fid) => format!("plugin.json \"team_folders\" {}", quote(fid)),
        None => format!("plugin.json \"team_folders\" entry {}", index + 1),
    };
    let mut errors = Vec::new();
    let mut unknown: Vec<&String> = entry.keys().filter(|key| !FIELDS.contains(&key.as_str())).collect();
    unknown.sort();
    if !unknown.is_empty() {
        let named: Vec<String> = unknown.iter().map(|key| quote(key)).collect();
        errors.push(format!("{at} has unknown {}: use {}.", named.join(", "), FIELDS.join(", ")));
    }
    if !fid.is_some_and(id_ok) {
        errors.push(format!("{at} \"id\" must be 1-32 of a-z, 0-9, _ and -, starting with a letter or digit."));
    }
    errors.extend(root_errors(entry.get("root").unwrap_or(&Value::Null), &at));
    let unit = entry.get("unit").and_then(Value::as_str).filter(|unit| UNITS.contains(unit));
    if unit.is_none() {
        errors.push(format!(
            "{at} \"unit\" is {}: use \"*\" (each top-level folder or file), \".\" (the whole folder) or \"file\" (every file).",
            repr(entry.get("unit").unwrap_or(&Value::Null))
        ));
    }
    errors.extend(choice_error(entry, "lock", &LOCKS, &at));
    errors.extend(choice_error(entry, "after_pull", &AFTER_PULL, &at));
    errors.extend(choice_error(entry, "on_locked", &ON_LOCKED, &at));
    for name in ["last", "ignore", "merge"] {
        errors.extend(glob_errors(name, entry.get(name).unwrap_or(&Value::Null), &at));
    }
    if !errors.is_empty() {
        return (errors, None);
    }
    let text = |name: &str, default: &str| entry.get(name).and_then(Value::as_str).unwrap_or(default).to_string();
    let folder = Folder {
        id: fid.unwrap_or_default().to_string(),
        root: text("root", ""),
        unit: unit.unwrap_or_default().to_string(),
        lock: text("lock", "unit"),
        last: strings(entry.get("last")),
        ignore: strings(entry.get("ignore")),
        after_pull: text("after_pull", "notify"),
        on_locked: text("on_locked", "readonly"),
        merge: strings(entry.get("merge")),
    };
    (Vec::new(), Some(folder))
}

fn overlap(a: &str, b: &str) -> bool {
    let (x, y) = (format!("{}/", casefold(a).trim_end_matches('/')), format!("{}/", casefold(b).trim_end_matches('/')));
    x.starts_with(&y) || y.starts_with(&x)
}

fn check(manifest: &Value) -> (Vec<String>, Vec<Folder>) {
    let Some(raw) = manifest.as_object().and_then(|manifest| manifest.get("team_folders")) else { return (Vec::new(), Vec::new()) };
    let Some(raw) = raw.as_array() else {
        return (
            vec!["plugin.json \"team_folders\" must be a list of folders: [{\"id\": \"scenes\", \"root\": \"{LOCALAPPDATA}/UEFN-Ducky/<plugin>/scenes\", \"unit\": \"*\"}].".to_string()],
            Vec::new(),
        );
    };
    let mut errors = Vec::new();
    if raw.len() > MAX_FOLDERS {
        errors.push(format!("plugin.json \"team_folders\" has {} folders: {MAX_FOLDERS} at most.", raw.len()));
    }
    let mut good: Vec<Folder> = Vec::new();
    for (index, raw_entry) in raw.iter().take(MAX_FOLDERS).enumerate() {
        let (errs, folder) = entry(raw_entry, index);
        errors.extend(errs);
        let Some(folder) = folder else { continue };
        if good.iter().any(|kept| kept.id == folder.id) {
            errors.push(format!("plugin.json \"team_folders\" has two folders with \"id\" {}: give each its own.", quote(&folder.id)));
            continue;
        }
        if let Some(clash) = good.iter().find(|kept| overlap(&kept.root, &folder.root)) {
            errors.push(format!(
                "plugin.json \"team_folders\" {} and {} overlap: one root is inside the other. Declare each folder once.",
                quote(&folder.id),
                quote(&clash.id)
            ));
            continue;
        }
        good.push(folder);
    }
    if !raw.is_empty() && manifest["data_sharing"] == Value::Bool(false) {
        errors.push("plugin.json has \"team_folders\" but \"data_sharing\": false: nothing is shared, so remove one.".to_string());
        good.clear();
    }
    (errors, good)
}

/// What is wrong with a manifest's `team_folders`, each with the fix.
pub fn declaration_errors(manifest: &Value) -> Vec<String> {
    check(manifest).0
}

/// The valid folders of a manifest (none while `data_sharing` is false).
pub fn declarations(manifest: &Value) -> Vec<Folder> {
    check(manifest).1
}

/// `norm_name`: how names compare and hash: NFC, then casefolded.
pub fn norm_name(name: &str) -> String {
    casefold(&name.nfc().collect::<String>())
}

/// `_key`: the path without `\\?\`, normalised and case-folded on Windows.
/// ponytail: a relative path is made absolute first (Python's `normpath` keeps it relative);
/// project roots are always absolute.
fn key(path: &str) -> String {
    let plain = match (path.strip_prefix(r"\\?\UNC\"), path.strip_prefix(r"\\?\")) {
        (Some(rest), _) => format!(r"\\{rest}"),
        (None, Some(rest)) => rest.to_string(),
        _ => path.to_string(),
    };
    normcase(&abs_path(Path::new(&plain)).to_string_lossy())
}

/// `project_id_for(project_root)`: the id an island's folder copies are kept under.
pub fn project_id_for(project_root: &str) -> String {
    project_id_from(&crate::api::project_paths::island_mount_name(Path::new(project_root)), project_root)
}

/// `project_id_for(project_root)` with the island's content mount name (`mount`, "" when
/// none): that name else the folder's, made safe as a folder name, else a hash of the path.
pub fn project_id_from(mount: &str, project_root: &str) -> String {
    let raw = if mount.is_empty() { Path::new(project_root).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default() } else { mount.to_string() };
    let safe: String = norm_name(&raw).chars().map(|ch| if matches!(ch, 'a'..='z' | '0'..='9' | '.' | '_' | '-') { ch } else { '_' }).collect();
    let safe: String = safe.trim_matches(['.', '_']).chars().take(64).collect();
    if !safe.is_empty() {
        return safe;
    }
    Sha256::digest(key(project_root).as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

fn unlink(path: &Path, meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        // A junction or a folder link goes with remove_dir, a file link with remove_file.
        return std::fs::remove_dir(path).is_ok() || std::fs::remove_file(path).is_ok();
    }
    if std::fs::remove_file(path).is_ok() {
        return true;
    }
    let mut perms = meta.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(path, perms).is_ok() && std::fs::remove_file(path).is_ok()
}

/// `remove_tree`: delete a folder, read-only files too; a junction or link inside is
/// removed itself, never followed. Whether everything went (a missing path did).
/// ponytail: no `\\?\` form (`_lp`): std adds it itself for a path past MAX_PATH.
pub fn remove_tree(path: &Path) -> bool {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return unlink(path, &meta);
    }
    let Ok(entries) = std::fs::read_dir(path) else { return false };
    let mut ok = true;
    for entry in entries {
        ok = entry.is_ok_and(|entry| remove_tree(&entry.path())) && ok;
    }
    std::fs::remove_dir(path).is_ok() && ok
}

/// For the parity tests (`/__rs/team_sync/folders/{function}`).
pub fn probe(function: &str, body: &Value) -> Value {
    let text = |key: &str| body[key].as_str().unwrap_or_default().to_string();
    let answer = match function {
        "declarations" => Ok(Value::Array(declarations(&body["manifest"]).iter().map(Folder::to_json).collect())),
        "declaration_errors" => Ok(json!(declaration_errors(&body["manifest"]))),
        "norm_name" => Ok(json!(norm_name(&text("name")))),
        "project_id_from" => Ok(json!(project_id_from(&text("mount"), &text("project_root")))),
        "remove_tree" => Ok(json!(remove_tree(Path::new(&text("path"))))),
        "constants" => Ok(json!({"PULLING": PULLING, "TEST_RUNNING": TEST_RUNNING, "CORE_DIRS": CORE_DIRS})),
        _ => Err(format!("unknown function: {function}")),
    };
    match answer {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_good_declaration_reads_with_its_defaults() {
        let manifest = json!({"team_folders": [{"id": "scenes", "root": "{LOCALAPPDATA}/UEFN-Ducky/kit/scenes", "unit": "*", "last": ["*/a.json"]}]});
        assert!(declaration_errors(&manifest).is_empty());
        let got = declarations(&manifest);
        assert_eq!((got[0].lock.as_str(), got[0].after_pull.as_str(), got[0].last.clone()), ("unit", "notify", vec!["*/a.json".to_string()]));
        assert!(!got[0].project());
    }

    #[test]
    fn bad_declarations_say_the_fix() {
        let errors = declaration_errors(&json!({"team_folders": [{"id": "A", "root": "{LOCALAPPDATA}/UEFN-Ducky/chats", "unit": 3, "lock": "x"}]}));
        assert_eq!(errors[0], "plugin.json \"team_folders\" 'A' \"id\" must be 1-32 of a-z, 0-9, _ and -, starting with a letter or digit.");
        assert!(errors[1].contains("is one of the app's own folders"));
        assert!(errors[2].starts_with("plugin.json \"team_folders\" 'A' \"unit\" is 3: use \"*\""));
        assert!(errors[3].ends_with("\"lock\" is 'x': use \"unit\" or \"none\"."));
    }

    #[test]
    fn project_ids_are_safe_names() {
        assert_eq!(project_id_from("My Island", "C:/x"), "my_island");
        assert_eq!(project_id_from("", "C:/Projects/Smash.Fort"), "smash.fort");
        assert_eq!(project_id_from("...", "C:/x").len(), 16);
    }
}

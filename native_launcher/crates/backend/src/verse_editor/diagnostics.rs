//! The Problems list's cache (`verse_editor/lsp/diagnostics_cache.py`): per Verse file
//! of a project, the errors and warnings verse-lsp last gave it and the file's modified
//! time and size then. A file changed since is stale; a file that had problems is also
//! revalidated when any Verse file in the project changed (unless a newer clean UEFN
//! build already proved it compiles with 0 errors). A file gone from disk goes from the
//! cache.
//!
//! The rows are `verse_diagnostics` in ducky.db (`store::misc::diag_*`); here is what
//! is worked out from them and the disk. Every function that takes a path blocks.
//! ponytail: no copy kept in memory (Python keeps one per project and drops it when the
//! rows change under it): each call reads the rows. Keep one if a Problems read shows up
//! as slow.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::{json, Map, Value};

use crate::store::pyjson::{int, truthy};

/// Cache key (a path under the project, lower case, `/`) to its entry.
pub type Files = Map<String, Value>;

/// One spelling for a file's key.
/// ponytail: Rust's lower case; Python's differs on a few letters (a final sigma).
pub fn norm_key(path: &str) -> String {
    path.trim().replace('\\', "/").trim_start_matches('/').to_lowercase()
}

/// Folders under `Content/` that never hold user `.verse` files: UEFN One-File-Per-Actor
/// directories (`__ExternalActors__` / `__ExternalObjects__` — thousands of `.uasset`
/// folders on a real island), dotfiles (`.git`, `.vscode`), and `node_modules`.
pub fn should_skip_dir(name: &str) -> bool {
    let low = name.to_ascii_lowercase();
    low.starts_with("__external") || low.starts_with('.') || low == "node_modules"
}

/// As `os.walk` goes: a folder's files as the disk lists them, then each of its folders.
fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) {
    let mut folders = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let (path, name) = (entry.path(), entry.file_name().to_string_lossy().into_owned());
        if path.is_dir() {
            // Never into __ExternalActors__ / __ExternalObjects__ (one .uasset per actor,
            // no Verse), hidden folders, node_modules, nor through a symlink.
            let link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
            if !link && !should_skip_dir(&name) {
                folders.push(path);
            }
        } else if name.to_lowercase().ends_with(".verse") {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push((norm_key(&rel.to_string_lossy()), path));
            }
        }
    }
    for folder in folders {
        walk(&folder, root, out);
    }
}

/// Every Verse file under the project's `Content/` with its key, in the disk's order.
pub fn disk_list(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let content = root.join("Content");
    if content.is_dir() {
        walk(&content, root, &mut out);
    }
    out
}

/// Every Verse file under the project's `Content/`, by key.
pub fn disk_files(root: &Path) -> BTreeMap<String, PathBuf> {
    disk_list(root).into_iter().collect()
}

/// `(modified time in ns, size)`: a file with the same pair was not edited.
pub fn fingerprint(path: &Path) -> Option<(i64, i64)> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((i64::try_from(modified.as_nanos()).ok()?, i64::try_from(meta.len()).ok()?))
}

fn count(entry: &Value, name: &str) -> i64 {
    if truthy(&entry[name]) { int(&entry[name]) } else { 0 }
}

fn items(entry: &Value) -> Value {
    entry["items"].as_array().map_or_else(|| json!([]), |items| json!(items))
}

fn entry_is_fresh(entry: &Value, fp: Option<(i64, i64)>) -> bool {
    fp.is_some_and(|(mtime_ns, size)| entry["mtime_ns"].as_i64() == Some(mtime_ns) && entry["size"].as_i64() == Some(size))
}

/// Files that need a verse-lsp check, computed from an already-walked `(key, path)` list:
/// - Any new or modified file (`!fresh`) is always stale.
/// - When at least one Verse file in the project changed (`any_disk_changed`), previously
///   flagged files (errors or warnings) are also revalidated so cross-file fixes clear
///   their diagnostics — EXCEPT error-only `lsp_only` disagreements already cleared by a
///   newer clean UEFN Verse build (`clean_build_ns`).
/// - When NO Verse file on disk changed since the last scan, already-scanned unchanged
///   files are NOT marked stale, preventing endless background re-scan loops on every
///   reload/open for projects with warnings or `verse-lsp` false positives.
pub fn stale_keys_for_disk(disk: &[(String, PathBuf)], files: &Files, clean_build_ns: Option<i64>) -> Vec<String> {
    let states: Vec<(&str, Option<(i64, i64)>, Option<&Value>, bool)> = disk
        .iter()
        .map(|(key, path)| {
            let entry = files.get(key).filter(|entry| entry.is_object());
            let fp = fingerprint(path);
            let fresh = entry.is_some_and(|entry| entry_is_fresh(entry, fp));
            (key.as_str(), fp, entry, fresh)
        })
        .collect();
    let any_disk_changed = states.iter().any(|(_, _, _, fresh)| !*fresh);
    states
        .into_iter()
        .filter_map(|(key, fp, entry, fresh)| {
            if !fresh {
                return Some(key.to_string());
            }
            if !any_disk_changed {
                return None;
            }
            let entry = entry?;
            let errors = count(entry, "errors");
            let warnings = count(entry, "warnings");
            if errors == 0 && warnings == 0 {
                return None;
            }
            // A clean UEFN compile newer than this unchanged file outranks verse-lsp errors.
            if warnings == 0 && clean_build_ns.is_some_and(|built_ns| fp.is_some_and(|(mtime_ns, _)| mtime_ns < built_ns)) {
                return None;
            }
            Some(key.to_string())
        })
        .collect()
}

/// `stale_keys`: the files that need a check, in the disk's order.
pub fn stale_keys(root: &Path, files: &Files) -> Vec<String> {
    stale_keys_with_build(root, files, None)
}

/// `stale_keys` taking an optional timestamp (ns since epoch) of the latest clean UEFN Verse build.
pub fn stale_keys_with_build(root: &Path, files: &Files, clean_build_ns: Option<i64>) -> Vec<String> {
    stale_keys_for_disk(&disk_list(root), files, clean_build_ns)
}

/// `_cached_file_result`: a file's kept result as the Problems list takes it.
pub fn result(key: &str, entry: &Value) -> Value {
    json!({"path": key, "errors": count(entry, "errors"), "warnings": count(entry, "warnings"), "items": items(entry)})
}

/// The entry a file's result is kept as.
pub fn entry((mtime_ns, size): (i64, i64), result: &Value) -> Value {
    json!({"mtime_ns": mtime_ns, "size": size, "errors": count(result, "errors"), "warnings": count(result, "warnings"), "items": items(result)})
}

/// Drop what is no longer on disk.
pub fn prune(root: &Path, files: &mut Files) {
    let disk = disk_files(root);
    files.retain(|key, _| disk.contains_key(key));
}

/// What the Problems list shows: the cache without deleted files, by path, and how many
/// files need a check.
pub fn for_ui(root: &Path, files: Files) -> Value {
    for_ui_with_build(root, files, None)
}

/// What the Problems list shows, accounting for an optional newer clean UEFN Verse build.
pub fn for_ui_with_build(root: &Path, mut files: Files, clean_build_ns: Option<i64>) -> Value {
    let disk_vec = disk_list(root);
    let disk: BTreeMap<String, PathBuf> = disk_vec.iter().cloned().collect();
    files.retain(|key, _| disk.contains_key(key));
    let mut keys: Vec<&String> = files.iter().filter(|(_, entry)| entry.is_object()).map(|(key, _)| key).collect();
    keys.sort();
    let rows: Vec<Value> = keys.into_iter().map(|key| result(key, &files[key])).collect();
    let stale = stale_keys_for_disk(&disk_vec, &files, clean_build_ns).len();
    json!({"files": rows, "stale_count": stale, "from_cache": true})
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_project(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-diag-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("Content")).unwrap();
        dir
    }

    #[test]
    fn skips_external_actors_hidden_and_node_modules() {
        let root = temp_project("skip-dirs");
        fs::write(root.join("Content/ok.verse"), "# ok\n").unwrap();
        fs::create_dir_all(root.join("Content/__ExternalActors__/Map/0")).unwrap();
        fs::write(root.join("Content/__ExternalActors__/Map/0/ignored.verse"), "# x\n").unwrap();
        fs::create_dir_all(root.join("Content/__ExternalObjects__/Map")).unwrap();
        fs::write(root.join("Content/__ExternalObjects__/Map/ignored2.verse"), "# x\n").unwrap();
        fs::create_dir_all(root.join("Content/.git")).unwrap();
        fs::write(root.join("Content/.git/ignored3.verse"), "# x\n").unwrap();
        fs::create_dir_all(root.join("Content/node_modules/pkg")).unwrap();
        fs::write(root.join("Content/node_modules/pkg/ignored4.verse"), "# x\n").unwrap();

        let keys: Vec<String> = disk_files(&root).into_keys().collect();
        assert_eq!(keys, vec!["content/ok.verse"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unchanged_error_file_does_not_loop_when_nothing_changed_but_revalidates_on_sibling_edit() {
        let root = temp_project("stale-policy");
        let a = root.join("Content/a.verse");
        let b = root.join("Content/b.verse");
        fs::write(&a, "# a\n").unwrap();
        fs::write(&b, "# b\n").unwrap();

        let mut cache = Files::new();
        cache.insert(
            "content/a.verse".into(),
            entry(
                fingerprint(&a).unwrap(),
                &json!({"errors": 1, "warnings": 0, "items": [{"line": 1, "column": 1, "message": "err", "severity": "error"}]}),
            ),
        );
        cache.insert(
            "content/b.verse".into(),
            entry(fingerprint(&b).unwrap(), &json!({"errors": 0, "warnings": 0, "items": []})),
        );

        // Nothing on disk changed: no endless background re-scan for unchanged errors.
        assert!(stale_keys(&root, &cache).is_empty());

        // Edit sibling file b.verse: both b.verse and flagged a.verse are revalidated.
        fs::write(&b, "# b edited with more text\n").unwrap();
        let mut stale = stale_keys(&root, &cache);
        stale.sort();
        assert_eq!(stale, vec!["content/a.verse", "content/b.verse"]);

        // If a clean UEFN build is newer than a.verse, a.verse (lsp_only) is NOT re-scanned.
        let future_build_ns = fingerprint(&a).unwrap().0 + 1_000_000_000;
        let stale_after_clean_build = stale_keys_with_build(&root, &cache, Some(future_build_ns));
        assert_eq!(stale_after_clean_build, vec!["content/b.verse"]);

        let _ = fs::remove_dir_all(&root);
    }
}

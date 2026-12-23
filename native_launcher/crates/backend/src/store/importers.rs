//! Legacy file → rows importers (`backend/store/importers/boot.py`): phase 1 (settings,
//! secrets, recent projects, workspace state, cache docs, plugin kv), phase 2 (chats),
//! phase 3 (ledger and file history), phase 4 (plan templates, memory, usage, logs) and
//! phase 6 here (mcp.json → `mcp_servers`, crash and plugin-load logs → `events`,
//! tool_captures/ → `captures`, the old cache trees parked under `legacy/`), then each
//! recent project's `.ducky/` fold.
//!
//! Who runs them: opening the database runs [`at_open`], so nothing reads settings, keys or
//! projects that are still in files; a first read of the chats, the file history or a plan
//! runs its own ([`ensure_one`], `phase4::ensure_project`); the sweep at start runs them all
//! ([`ensure_all_stores`]). Until 1.2.552 nothing did, and a first read was refused instead:
//! a new PC lost its chat list with its first picture (`chats/` holds the attachments too).
//!
//! Each importer runs once per database (`meta.imported:<name>`, written only after it
//! succeeded) and one at a time, so any of them may ask. One that fails is reported and the
//! rest still run. What was saved since stays: a file only fills what the rows don't have.
#![allow(clippy::disallowed_methods)] // every file call below runs inside `blocking`

pub mod phase1;
pub mod phase2;
pub mod phase3;
pub mod phase4;

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::pyjson::{dumps, py_eq, truthy};
use super::settings::Settings;
use super::{blocking, events, kv, misc, plans, projects, Error, Result, Store};

pub const LEGACY_DIR: &str = "legacy";

/// Boot's order: phase1.ALL, chats, ledger, phase4.ALL, then [`PHASE6`].
pub const BEFORE_PHASE6: [&str; 12] =
    ["settings", "secrets", "projects", "workspace_state", "cache_docs", "plugin_kv", "chats", "ledger", "plan_templates", "memory", "usage", "logs"];

/// phase6.ALL, in its order.
pub const PHASE6: [&str; 6] = ["mcp_servers", "more_logs", "captures", "verse_diagnostics", "perf_files", "json_backups"];

/// What boot imports with: the database, the App Data folder, and the two repos that keep
/// state of their own (settings snapshots, the account's chat key).
pub struct Boot<'a> {
    pub store: &'a Store,
    pub root: &'a Path,
    pub settings: &'a Settings,
    /// Err: why the account's chats can't be written now (its data key isn't here yet); the
    /// other stores don't wait for it.
    pub chat: Result<phase2::Chat<'a>>,
}

/// The small stores that are read the moment the database is open.
const AT_OPEN: [&str; 6] = ["settings", "secrets", "projects", "workspace_state", "cache_docs", "plugin_kv"];

/// Import [`AT_OPEN`] before the store is handed to anyone. One that fails says so in the
/// log and is tried again at the next open.
pub async fn at_open(store: &Store, settings: &Settings, root: &Path) {
    for name in AT_OPEN {
        let done = match name {
            "settings" => once(store, name, phase1::import_settings(settings, root)).await,
            _ => ensure(store, root, name).await,
        };
        if let Err(e) = done {
            eprintln!("store import {name} failed: {e}");
        }
    }
}

/// One store's import by name, once: [`ensure_all_stores`] runs them all, a first read its own.
pub async fn ensure_one(boot: &Boot<'_>, name: &str) -> Result<Option<Value>> {
    let (store, root) = (boot.store, boot.root);
    match (name, &boot.chat) {
        ("settings", _) => once(store, name, phase1::import_settings(boot.settings, root)).await,
        ("chats", Ok(chat)) => once(store, name, phase2::import_chats(chat, root)).await,
        ("chats", Err(locked)) => Err(Error(locked.0.clone())),
        _ => ensure(store, root, name).await,
    }
}

/// Folders the old stores lived in; the empty parents importers leave behind go.
const LEGACY_PARENTS: [&str; 14] = [
    "chats/projects", "chats", "changesets", "file_history", "workspace", "memory", "plan_templates",
    "uefn_plugin_cache", "uefn_plugin_prefs", "perf", "verse_diagnostics", "backups", "tasks", "mcp_plugins",
];

const DOT_DUCKY_RULES: [&str; 6] = [".ducky", ".ducky/", "/.ducky", "/.ducky/", "**/.ducky", "**/.ducky/"];

/// `boot.ensure_all_stores`: `{importer: report, or null when done before}`, plus
/// `project_dotducky:<path>` for each recent project folded now.
pub async fn ensure_all_stores(boot: &Boot<'_>) -> Map<String, Value> {
    let (store, root) = (boot.store, boot.root);
    let mut out = Map::new();
    for name in BEFORE_PHASE6.into_iter().chain(PHASE6) {
        let report = match ensure_one(boot, name).await {
            Ok(report) => report.unwrap_or(Value::Null),
            Err(e) => {
                eprintln!("store import {name} failed: {e}");
                json!({"error": format!("Error: {e}")})
            }
        };
        out.insert(name.into(), report);
    }
    // Per-project: a stray `Content/.ducky` moves out of what UEFN submits, and a
    // project's `.ducky/` plans and tasks become rows.
    for path in projects::recent_paths(store, 1000).await.unwrap_or_default().into_iter().filter(|p| !p.is_empty()) {
        let at = PathBuf::from(&path);
        let has_dot = blocking(move || {
            lift_content_dot_ducky(&at);
            Ok(at.join(".ducky").is_dir())
        })
        .await
        .unwrap_or(false);
        if has_dot {
            match phase4::ensure_project(store, root, &path).await {
                Ok(Some(report)) => {
                    out.insert(format!("project_dotducky:{path}"), report);
                }
                Ok(None) => {}
                Err(e) => eprintln!("per-project fold of {path} failed: {e}"),
            }
        }
    }
    // The fold keeps a plan under its project; plans are read from the one list.
    if let Err(e) = plans::merge_into_one_list(store).await {
        eprintln!("moving old plans into the one list failed: {e}");
    }
    let root = root.to_path_buf();
    let _ = blocking(move || {
        prune_empty_legacy_parents(&root);
        Ok(())
    })
    .await;
    out
}

/// One import at a time: the sweep at start and a first read may want the same files.
static IMPORTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `phase1.once`: `work`'s report, or None when this database had it done before. The
/// flag is written only after `work` succeeded.
async fn once(store: &Store, name: &str, work: impl Future<Output = Result<Value>>) -> Result<Option<Value>> {
    let flag = format!("imported:{name}");
    if kv::meta_get(store, flag.clone()).await?.is_some() {
        return Ok(None);
    }
    let _turn = IMPORTING.lock().await;
    // Done by the one this call waited for.
    if kv::meta_get(store, flag.clone()).await?.is_some() {
        return Ok(None);
    }
    let report = work.await?;
    kv::meta_set(store, flag, dumps(&report)).await?;
    Ok(Some(report))
}

/// One importer that needs only the database (every one but `settings` and `chats`, which
/// [`ensure_one`] does), once.
pub async fn ensure(store: &Store, root: &Path, name: &str) -> Result<Option<Value>> {
    once(store, name, async move {
        match name {
            "secrets" => phase1::import_secrets(store, root).await,
            "projects" => phase1::import_recent_projects(store, root).await,
            "workspace_state" => phase1::import_workspace_state(store, root).await,
            "cache_docs" => phase1::import_cache_docs(store, root).await,
            "plugin_kv" => phase1::import_plugin_kv(store, root).await,
            "ledger" => phase3::import_ledger_and_history(store, root).await,
            "plan_templates" => phase4::import_templates(store, root).await,
            "memory" => phase4::import_memory(store, root).await,
            "usage" => phase4::import_usage(store, root).await,
            "logs" => phase4::import_logs(store, root).await,
            "mcp_servers" => import_mcp_servers(store, root).await,
            "more_logs" => import_more_logs(store, root).await,
            "captures" => import_captures(store, root).await,
            "verse_diagnostics" => park(root, "verse_diagnostics").await,
            "perf_files" => park(root, "perf").await,
            "json_backups" => park(root, "backups").await,
            _ => Err(Error(format!("no importer named {name}"))),
        }
    })
    .await
}

/// mcp.json's servers become rows; the file stays as an export.
/// `root` is the app data folder, where `mcp_config_path()` points outside tests.
async fn import_mcp_servers(store: &Store, root: &Path) -> Result<Value> {
    let path = root.join("mcp.json");
    let source = path.to_string_lossy().into_owned();
    // Rows already saved: the file is their export, and importing it could only undo a save.
    if misc::mcp_servers_present(store).await? {
        return Ok(json!({"source": source, "found": false, "kept_rows": true}));
    }
    let data = blocking(move || Ok(std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()))).await?;
    let Some(Value::Object(servers)) = data.as_ref().and_then(|d| d.get("mcpServers")).cloned() else {
        return Ok(json!({"source": source, "found": false}));
    };
    let clean: Map<String, Value> = servers.into_iter().filter(|(_, v)| v.is_object()).collect();
    misc::mcp_servers_replace(store, clean.clone()).await?;
    if !py_eq(&Value::Object(misc::mcp_servers_get(store).await?), &Value::Object(clean.clone())) {
        return Err(Error("mcp.json import verification failed".into()));
    }
    Ok(json!({"source": source, "found": true, "servers": clean.len()}))
}

async fn import_more_logs(store: &Store, root: &Path) -> Result<Value> {
    let mut report = Map::new();
    for (name, kind) in [("ui_crashes.jsonl", "ui_crash"), ("uefn_plugin_load_errors.jsonl", "plugin_load_error")] {
        let path = root.join(name);
        let p = path.clone();
        let Some(rows) = blocking(move || Ok(p.is_file().then(|| jsonl_rows(&p)))).await? else { continue };
        let first = |r: &Value, keys: [&str; 2]| keys.iter().map(|k| &r[*k]).find(|v| truthy(v)).cloned().unwrap_or(json!(""));
        let n = rows.len();
        let rows = rows
            .into_iter()
            .map(|r| json!({"ts": r["ts"], "source": first(&r, ["plugin_id", "surface"]), "message": first(&r, ["error", "message"]), "payload": r}))
            .collect();
        events::insert_many(store, kind.into(), rows).await?;
        report.insert(kind.into(), json!(n));
        let root = root.to_path_buf();
        blocking(move || Ok(move_to_legacy(&root, &path, "logs")?)).await?;
    }
    Ok(Value::Object(report))
}

async fn import_captures(store: &Store, root: &Path) -> Result<Value> {
    let dir = root.join("tool_captures");
    let files = blocking(move || Ok(capture_files(&dir))).await?;
    let n = files.len();
    for (name, nbytes) in files {
        let prefix = name.split('_').next().unwrap_or("").to_string();
        misc::capture_add(store, name, prefix, nbytes).await?;
    }
    Ok(json!({"captures": n}))
}

/// Picture files in tool_captures/, by name, with their sizes.
fn capture_files(dir: &Path) -> Vec<(String, i64)> {
    let mut out: Vec<(String, i64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let ext = Path::new(&name).extension()?.to_string_lossy().to_lowercase();
            let meta = e.metadata().ok().filter(|m| m.is_file())?;
            ["png", "jpg", "jpeg", "webp"].contains(&ext.as_str()).then_some((name, meta.len() as i64))
        })
        .collect();
    out.sort();
    out
}

/// `phase1._read_json`: the parsed file, or None (missing, not UTF-8, not JSON).
fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

async fn load(path: PathBuf) -> Result<Option<Value>> {
    blocking(move || Ok(read_json(&path))).await
}

/// [`move_to_legacy`] off the async workers.
async fn to_legacy(root: &Path, source: PathBuf, store: &str) -> Result<()> {
    let (root, store) = (root.to_path_buf(), store.to_string());
    blocking(move || Ok(move_to_legacy(&root, &source, &store)?)).await
}

/// How Python sorts paths: Windows paths compare without case.
fn sort_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) { text.to_lowercase() } else { text.into_owned() }
}

/// `sorted(dir.iterdir())`; nothing when `dir` is not a folder.
fn children(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    out.sort_by_key(|p| sort_key(p));
    out
}

fn has_ext(path: &Path, ext: &str) -> bool {
    path.extension().is_some_and(|e| if cfg!(windows) { e.eq_ignore_ascii_case(ext) } else { e == ext })
}

/// `sorted(dir.glob("*.<ext>"))`, files only.
fn with_ext(dir: &Path, ext: &str) -> Vec<PathBuf> {
    children(dir).into_iter().filter(|p| p.is_file() && has_ext(p, ext)).collect()
}

fn stem(path: &Path) -> String {
    path.file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

/// `phase4._jsonl_rows`: each line that is a JSON object.
pub fn jsonl_rows(path: &Path) -> Vec<Value> {
    let Ok(bytes) = std::fs::read(path) else { return Vec::new() };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(Value::is_object)
        .collect()
}

/// `_park_or_drop`: a cache tree with files moves under legacy/; an empty one goes.
async fn park(root: &Path, dir: &'static str) -> Result<Value> {
    let root = root.to_path_buf();
    blocking(move || Ok(park_or_drop(&root, dir)?)).await
}

pub fn park_or_drop(root: &Path, dir: &str) -> io::Result<Value> {
    let directory = root.join(dir);
    if !directory.is_dir() {
        return Ok(json!({"moved": false}));
    }
    if !has_file(&directory) {
        let _ = std::fs::remove_dir_all(&directory);
        return Ok(json!({"moved": false, "removed_empty": true}));
    }
    move_to_legacy(root, &directory, dir)?;
    Ok(json!({"moved": true}))
}

fn has_file(dir: &Path) -> bool {
    std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        let p = e.path();
        p.is_file() || (p.is_dir() && has_file(&p))
    })
}

/// `phase1._move_to_legacy`: `source` replaces `legacy/<store>/<name>`; a refused rename
/// falls back to copy and delete.
pub fn move_to_legacy(root: &Path, source: &Path, store: &str) -> io::Result<()> {
    if !source.exists() {
        return Ok(());
    }
    let dest_dir = root.join(LEGACY_DIR).join(store);
    std::fs::create_dir_all(&dest_dir)?;
    let dest = dest_dir.join(source.file_name().unwrap_or_default());
    if dest.is_dir() {
        let _ = std::fs::remove_dir_all(&dest);
    } else if dest.exists() {
        let _ = std::fs::remove_file(&dest);
    }
    if std::fs::rename(source, &dest).is_err() {
        copy_tree(source, &dest)?;
        let _ = if source.is_dir() { std::fs::remove_dir_all(source) } else { std::fs::remove_file(source) };
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    if !src.is_dir() {
        return std::fs::copy(src, dst).map(|_| ());
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        copy_tree(&entry.path(), &dst.join(entry.file_name()))?;
    }
    Ok(())
}

/// Every empty folder under `dir`, bottom-up, then `dir` itself when empty. Links are
/// never followed.
fn remove_empty_dirs(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_empty_dirs(&entry.path());
        }
    }
    let _ = std::fs::remove_dir(dir); // refused while it holds anything
}

fn prune_empty_legacy_parents(root: &Path) {
    for rel in LEGACY_PARENTS {
        let top = root.join(rel);
        if top.is_dir() {
            remove_empty_dirs(&top);
        }
    }
}

/// `workspace.paths.island_root`: `…/<Project>/Content` → `…/<Project>`.
fn island_root(path: &Path) -> PathBuf {
    match (path.file_name(), path.parent()) {
        (Some(name), Some(parent)) if name.eq_ignore_ascii_case("content") && !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => path.to_path_buf(),
    }
}

/// Move a stray `<island>/Content/.ducky` to `<island>/.ducky` (UEFN submits all of
/// Content). A name already taken goes under `.ducky/from-content/`. Files moved.
pub fn lift_content_dot_ducky(project: &Path) -> usize {
    let island = island_root(project);
    ignore_dot_ducky(&island);
    let src = island.join("Content").join(".ducky");
    if !src.is_dir() {
        return 0;
    }
    let dst = island.join(".ducky");
    let mut files = Vec::new();
    walk_files(&src, &mut files);
    let mut moved = 0;
    for full in files {
        let Ok(rel) = full.strip_prefix(&src) else { continue };
        let mut target = dst.join(rel);
        if target.exists() {
            target = dst.join("from-content").join(rel);
        }
        if target.exists() {
            continue;
        }
        let done = target.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| {
            std::fs::rename(&full, &target).or_else(|_| std::fs::copy(&full, &target).and_then(|_| std::fs::remove_file(&full)))
        });
        match done {
            Ok(()) => moved += 1,
            Err(_) => eprintln!("could not move {} out of Content", full.display()),
        }
    }
    remove_empty_dirs(&src);
    moved
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry.file_type() {
            Ok(t) if t.is_dir() => walk_files(&entry.path(), out),
            Ok(_) => out.push(entry.path()),
            Err(_) => {}
        }
    }
}

/// Add `.ducky` to the island's existing `.loreignore` / `.urcignore` (one person's notes,
/// never island content). True when a file changed; a missing file is not made.
pub fn ignore_dot_ducky(island: &Path) -> bool {
    use std::io::Write;
    // Python appends in text mode: its newlines are the OS's.
    let nl = if cfg!(windows) { "\r\n" } else { "\n" };
    let mut changed = false;
    for name in [".loreignore", ".urcignore"] {
        let path = island.join(name);
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes)).into_owned();
        if text.lines().any(|line| DOT_DUCKY_RULES.contains(&line.trim())) {
            continue;
        }
        let sep = if text.is_empty() || text.ends_with('\n') { "" } else { nl };
        let added = format!("{sep}{nl}# UEFN Ducky: per-person notes, never submitted{nl}.ducky{nl}");
        match std::fs::OpenOptions::new().append(true).open(&path).and_then(|mut f| f.write_all(added.as_bytes())) {
            Ok(()) => changed = true,
            Err(_) => eprintln!("could not add .ducky to {}", path.display()),
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn temp() -> Dir {
        let d = std::env::temp_dir().join(format!("ducky-importers-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }

    #[test]
    fn caches_park_or_go_and_logs_read_as_rows() {
        let d = temp();
        let root = &d.0;
        std::fs::create_dir_all(root.join("perf/empty")).unwrap();
        assert_eq!(park_or_drop(root, "perf").unwrap(), json!({"moved": false, "removed_empty": true}));
        assert!(!root.join("perf").exists());
        assert_eq!(park_or_drop(root, "backups").unwrap(), json!({"moved": false}));
        std::fs::create_dir_all(root.join("backups/a")).unwrap();
        std::fs::write(root.join("backups/a/x.json"), "{}").unwrap();
        assert_eq!(park_or_drop(root, "backups").unwrap(), json!({"moved": true}));
        assert!(root.join("legacy/backups/backups/a/x.json").is_file() && !root.join("backups").exists());
        std::fs::write(root.join("ui_crashes.jsonl"), "{\"ts\": 1, \"error\": \"x\"}\n\nnot json\n[1]\n  {\"a\": 2}  \n").unwrap();
        assert_eq!(jsonl_rows(&root.join("ui_crashes.jsonl")), vec![json!({"ts": 1, "error": "x"}), json!({"a": 2})]);
        std::fs::create_dir_all(root.join("chats/projects/p")).unwrap();
        prune_empty_legacy_parents(root);
        assert!(!root.join("chats").exists());
    }

    #[test]
    fn content_dot_ducky_moves_out_and_is_ignored() {
        let d = temp();
        let island = &d.0;
        std::fs::create_dir_all(island.join("Content/.ducky/plans")).unwrap();
        std::fs::create_dir_all(island.join(".ducky/plans")).unwrap();
        std::fs::write(island.join("Content/.ducky/plans/a.md"), "a").unwrap();
        std::fs::write(island.join("Content/.ducky/plans/b.md"), "b").unwrap();
        std::fs::write(island.join(".ducky/plans/a.md"), "kept").unwrap();
        std::fs::write(island.join(".urcignore"), "Saved/").unwrap();
        std::fs::write(island.join(".loreignore"), "**/.ducky\n").unwrap();
        assert_eq!(lift_content_dot_ducky(&island.join("Content")), 2);
        assert_eq!(std::fs::read_to_string(island.join(".ducky/plans/a.md")).unwrap(), "kept");
        assert_eq!(std::fs::read_to_string(island.join(".ducky/from-content/plans/a.md")).unwrap(), "a");
        assert!(island.join(".ducky/plans/b.md").is_file() && !island.join("Content/.ducky").exists());
        let nl = if cfg!(windows) { "\r\n" } else { "\n" };
        let want = format!("Saved/{nl}{nl}# UEFN Ducky: per-person notes, never submitted{nl}.ducky{nl}");
        assert_eq!(std::fs::read_to_string(island.join(".urcignore")).unwrap(), want);
        assert_eq!(std::fs::read_to_string(island.join(".loreignore")).unwrap(), "**/.ducky\n");
        assert!(!ignore_dot_ducky(island), "a second run changes nothing");
    }
}

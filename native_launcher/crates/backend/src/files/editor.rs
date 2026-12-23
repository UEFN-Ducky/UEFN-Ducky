//! What the pipeline asks of UEFN (`backend/mcp_plugins/epic_verse_files.py` and the
//! panel's asset delete in `panel_api_project.py`).
//!
//! UEFN's Verse build keeps its own list of the island's `.verse` files and follows file
//! events. A folder moved in one step reports only the folder, so its files stay listed
//! where they were (Script error 3000 on every later build). With UEFN open on the
//! island, a `.verse` file or a folder of only `.verse` files moves and goes through
//! Epic's `VerseToolset`; anything else holding Verse files moves file by file
//! ([`move_entry`]). `.uasset` / `.umap` deletes go through the listener so the Content
//! Browser keeps no ghosts. Lore's changelist then drops pending adds whose files are gone.
//!
//! Blocking: [`Uefn`] waits on the runtime, so call it from a blocking thread.
#![allow(clippy::disallowed_methods)] // all of it runs on the pipeline's blocking thread

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::runtime::Handle;

use super::paths::{normcase, real_path, rel_from_root};
use crate::api::project_paths::has_uefnproject;
use crate::bridge::listener::BridgeError;
use crate::verse_editor::lore_host::{self, Backend};

/// `epic_verse_files.VERSE_TOOLS`: the pool finds the one live toolset that has all of these.
pub const VERSE_TOOLS: [&str; 3] = ["ListFiles", "Delete", "Move"];
pub const LIST_TIMEOUT_S: f64 = 10.0;
pub const CHANGE_TIMEOUT_S: f64 = 60.0;

/// UEFN as the pipeline sees it: the real editor ([`Uefn`]) or a test's stand-in.
pub trait Editor: Send + Sync {
    /// The island folder UEFN has open, "" when none.
    fn open_island(&self) -> String;
    /// One of Epic's Verse source tools: its text.
    fn verse_tool(&self, tool: &str, arguments: Value, timeout_s: f64) -> Result<String, String>;
    /// One listener command: its `result`.
    fn listener(&self, command: &str, params: Value, timeout_s: f64) -> Result<Value, BridgeError>;
    /// `post_inverse_step`: one undo step on `program`, the listener for UEFN, else the
    /// tool of the plugin that drives it. Offline: the program is closed.
    fn program_tool(&self, program: &str, command: &str, params: Value) -> Result<Value, BridgeError> {
        if program == "uefn" {
            return self.listener(command, params, INVERSE_TIMEOUT_S);
        }
        Err(BridgeError::Offline(format!("open/enable the plugin that provides {}", super::paths::pyrepr(command))))
    }
    /// `program_offline_reason`: why `program` can't take undo steps now, "" when it can.
    fn offline_reason(&self, _program: &str) -> String {
        String::new()
    }
}

pub const INVERSE_TIMEOUT_S: f64 = 30.0;
pub const UEFN_CLOSED: &str = "UEFN listener is offline — open UEFN before undoing editor changes";

/// What reads and changes an island's Lore changelist: Lore's library, or a test's stand-in.
pub type Lore = Arc<dyn Backend + Send + Sync>;

/// The Lore clean-ups by island (its `normcase` path): the prefixes still to drop, and
/// the islands one runs for now.
#[derive(Default)]
struct Tidies {
    waiting: HashMap<String, Vec<String>>,
    running: HashSet<String>,
}

static TIDY: LazyLock<(Mutex<Tidies>, Condvar)> = LazyLock::new(Default::default);

fn tidies() -> MutexGuard<'static, Tidies> {
    TIDY.0.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `_drop_lore_orphans`: Lore keeps a pending add for a file that is gone, and CheckIn
/// then fails to hash it. Housekeeping: never fails the file operation, and a project
/// without `.lore` is left alone.
///
/// It runs after the answer, on its own thread: Lore's status scans and hashes the whole
/// island, asks the server when that fails, and a library call has no time limit and
/// can't be stopped. One clean-up per island at a time; prefixes queued while one runs
/// are dropped together by the next. A Check-In waits for it ([`wait_lore_tidy`]).
pub fn drop_lore_orphans(root: &Path, prefixes: &[String]) {
    drop_lore_orphans_with(root, prefixes, None);
}

/// One island's key, the same whichever way its path is spelled (UEFN names it with `\`,
/// the panel with `/`).
fn tidy_key(root: &Path) -> String {
    normcase(&real_path(root).to_string_lossy()).trim_end_matches(['\\', '/']).to_string()
}

/// [`drop_lore_orphans`] on `lore`; None is Lore's library. True when a clean-up was queued
/// (false: the project has no `.lore`).
pub fn drop_lore_orphans_with(root: &Path, prefixes: &[String], lore: Option<Lore>) -> bool {
    let key = tidy_key(root);
    let root = root.to_string_lossy().into_owned();
    if !lore_host::has_lore(&root) {
        return false;
    }
    {
        let mut state = tidies();
        state.waiting.entry(key.clone()).or_default().extend(prefixes.iter().cloned());
        if !state.running.insert(key.clone()) {
            return true; // the running clean-up takes these next
        }
    }
    let lore = lore.unwrap_or_else(|| Arc::new(crate::verse_editor::lore_ffi::Ffi { data_dir: crate::app_data_dir() }));
    let spawned = std::thread::Builder::new().name("lore-tidy".into()).spawn({
        let key = key.clone();
        move || tidy(&key, &root, lore.as_ref())
    });
    if spawned.is_err() {
        let mut state = tidies();
        state.waiting.remove(&key);
        state.running.remove(&key);
        TIDY.1.notify_all();
    }
    true
}

/// The island's clean-ups until none is queued.
fn tidy(key: &str, root: &str, lore: &(dyn Backend + Send + Sync)) {
    loop {
        let prefixes = {
            let mut state = tidies();
            let Some(mut prefixes) = state.waiting.remove(key) else {
                state.running.remove(key);
                TIDY.1.notify_all();
                return;
            };
            prefixes.sort();
            prefixes.dedup();
            prefixes
        };
        let run = std::panic::AssertUnwindSafe(|| lore_host::drop_missing_orphans(lore, root, &prefixes));
        let _ = std::panic::catch_unwind(run);
    }
}

/// Waits up to `limit` for `root`'s Lore clean-up; true when none runs or is queued.
pub fn wait_lore_tidy(root: &Path, limit: Duration) -> bool {
    let key = tidy_key(root);
    let deadline = Instant::now() + limit;
    let mut state = tidies();
    while state.running.contains(&key) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        state = TIDY.1.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0;
    }
    true
}

/// The running editor: the listener, Epic's MCP and Lore's library.
pub struct Uefn {
    rt: Handle,
    /// The chat the change is for (the editor lease); "" for the person.
    pub chat: String,
}

impl Uefn {
    /// None outside a Tokio runtime.
    pub fn current(chat: &str) -> Option<Uefn> {
        Handle::try_current().ok().map(|rt| Uefn { rt, chat: chat.to_string() })
    }
}

impl Editor for Uefn {
    fn open_island(&self) -> String {
        self.rt.block_on(crate::bridge::island_host::open_island())
    }

    /// UEFN's MCP where the probe finds it (a moved port too); never Unreal Editor's or another
    /// program's on that port.
    fn verse_tool(&self, tool: &str, arguments: Value, timeout_s: f64) -> Result<String, String> {
        use crate::mcp::nested::{pool, EPIC_MCP_SERVER_ID};
        let args = json!({"tool_name": tool, "ducky_with": VERSE_TOOLS, "arguments": arguments});
        self.rt.block_on(async {
            let url = crate::mcp::epic::uefn_target(false).await.ok_or("UEFN MCP is offline")?;
            pool().call_tool(EPIC_MCP_SERVER_ID, &url, "call_tool", &args, true, Some(timeout_s)).await
        })
    }

    fn listener(&self, command: &str, params: Value, timeout_s: f64) -> Result<Value, BridgeError> {
        self.rt.block_on(crate::bridge::listener::listener().send(&self.chat, command, &params, timeout_s))
    }

    /// `call_plugin_tool`: a missing tool is the plugin being off; an answer starting
    /// with "error" is a failure.
    fn program_tool(&self, program: &str, command: &str, params: Value) -> Result<Value, BridgeError> {
        if program == "uefn" {
            return self.listener(command, params, INVERSE_TIMEOUT_S);
        }
        let off = || BridgeError::Offline(format!("open/enable the plugin that provides {}", super::paths::pyrepr(command)));
        let pool = crate::plugins::pool().ok_or_else(off)?;
        let limit = std::time::Duration::from_secs_f64(INVERSE_TIMEOUT_S);
        let got = self.rt.block_on(pool.call_tool(command, params, limit)).map_err(|err| if err.to_lowercase().contains("unknown tool") { off() } else { BridgeError::Failed(err) })?;
        let text = got.as_str().map(str::to_string).or_else(|| got["content"][0]["text"].as_str().map(str::to_string)).unwrap_or_default();
        if text.trim_start().to_lowercase().starts_with("error") {
            return Err(BridgeError::Failed(text));
        }
        Ok(got)
    }

    /// ponytail: UEFN only; a plugin program reads as ready and its first step says when
    /// it is off (Python also asks the plugin's connection row).
    fn offline_reason(&self, program: &str) -> String {
        let up = program != "uefn" || self.rt.block_on(crate::bridge::listener::listener().health(0.35)).is_some();
        if up { String::new() } else { UEFN_CLOSED.into() }
    }
}

fn is_verse(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name.to_string_lossy().to_lowercase().ends_with(".verse"))
}

fn is_link(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.file_type().is_symlink() || is_junction(&meta))
}

#[cfg(windows)]
fn is_junction(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
}

#[cfg(not(windows))]
fn is_junction(_meta: &fs::Metadata) -> bool {
    false
}

/// Every file name under `dir` (links are not followed, as `os.walk` does not).
#[allow(clippy::disallowed_methods)]
fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for child in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = child.path();
        match child.file_type() {
            Ok(kind) if kind.is_dir() => files_under(&path, out),
            Ok(kind) if kind.is_file() => out.push(path),
            _ => {}
        }
    }
}

/// `holds_verse`: a `.verse` file, or a folder with one anywhere under it.
pub fn holds_verse(entry: &Path) -> bool {
    if entry.is_file() {
        return is_verse(entry);
    }
    let mut found = Vec::new();
    files_under(entry, &mut found);
    found.iter().any(|f| is_verse(f))
}

/// `_toolset_takes`: what Delete / Move take whole, a `.verse` file or a folder of only them.
pub fn toolset_takes(entry: &Path) -> bool {
    if entry.is_file() {
        return is_verse(entry);
    }
    let mut found = Vec::new();
    files_under(entry, &mut found);
    !found.is_empty() && found.iter().all(|f| is_verse(f))
}

/// `_return_value`: `returnValue` of the first JSON value in the text (the pool may add a
/// note after it).
fn return_value(text: &str) -> Value {
    let first = serde_json::Deserializer::from_str(text.trim_start()).into_iter::<Value>().next();
    first.and_then(Result::ok).map(|data| data["returnValue"].clone()).unwrap_or(Value::Null)
}

/// `island_package`: the island's Verse package (`/MyIsland`) when UEFN has `root` open.
/// ponytail: "open" is the listener's island folder being `root`; Python also matches the
/// package against the island's names, which the open folder already decides.
pub fn island_package(editor: &dyn Editor, root: &Path) -> String {
    if !has_uefnproject(root) {
        return String::new();
    }
    let open = editor.open_island();
    if open.is_empty() || normcase(&real_path(Path::new(&open)).to_string_lossy()) != normcase(&real_path(root).to_string_lossy()) {
        return String::new();
    }
    let Ok(text) = editor.verse_tool("ListFiles", json!({"path": "", "bRecursive": false}), LIST_TIMEOUT_S) else { return String::new() };
    let rows = return_value(&text);
    // The island's own package (44.00: its GUID); read-only entries are "/<verse path> (<guid>/Assets)"
    // and "/Built-in Digests" (43.x: "/Verse.org (Verse)").
    let name = rows.as_array().into_iter().flatten().filter_map(|row| row["name"].as_str()).find(|name| name.starts_with('/') && !name.contains(" (") && *name != "/Built-in Digests");
    name.unwrap_or_default().to_string()
}

/// `verse_path`: `<root>/Content/Verse/A/b.verse` is `/MyIsland/Verse/A/b.verse`.
pub fn verse_path(package: &str, root: &Path, entry: &Path) -> String {
    format!("{package}/{}", rel_from_root(entry, &root.join("Content")).unwrap_or_default())
}

/// `delete_package`: the package to delete `entry` through, "" for a disk delete.
pub fn delete_package(editor: &dyn Editor, root: &Path, entry: &Path) -> String {
    if toolset_takes(entry) { island_package(editor, root) } else { String::new() }
}

/// `delete`: Epic's Verse `Delete`. True when the entry is gone from disk.
pub fn delete(editor: &dyn Editor, package: &str, root: &Path, entry: &Path) -> bool {
    let args = json!({"path": verse_path(package, root, entry), "bRecursive": entry.is_dir()});
    let _ = editor.verse_tool("Delete", args, CHANGE_TIMEOUT_S);
    !entry.exists()
}

/// `move`: Epic's Verse `Move` when it takes the entry. True when it landed at
/// `dest`; false leaves both paths as they were, for the disk step.
pub fn move_verse(editor: &dyn Editor, root: &Path, source: &Path, dest: &Path) -> Result<bool, String> {
    if source.is_file() && !is_verse(dest) {
        return Ok(false);
    }
    let package = delete_package(editor, root, source);
    if package.is_empty() {
        return Ok(false);
    }
    let args = json!({"sourcePath": verse_path(&package, root, source), "destinationPath": verse_path(&package, root, dest)});
    let _ = editor.verse_tool("Move", args, CHANGE_TIMEOUT_S);
    match (dest.exists(), source.exists()) {
        (true, false) => Ok(true),
        (true, true) => {
            let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            Err(format!("UEFN stopped partway moving {name}: both {} and {} exist. Check both before trying again.", source.display(), dest.display()))
        }
        _ => Ok(false),
    }
}

/// `_move_entry`: a move; a folder holding `.verse` files moves file by file so the
/// build hears each one (a linked folder moves as the link).
pub fn move_entry(source: &Path, dest: &Path, rename: impl Fn(&Path, &Path) -> std::io::Result<()>, make_dir: impl Fn(&Path) -> std::io::Result<()>, remove_tree: impl Fn(&Path) -> std::io::Result<()>) -> std::io::Result<()> {
    if is_link(source) || !(source.is_dir() && holds_verse(source)) {
        return rename(source, dest);
    }
    fn walk(here: &Path, into: &Path, rename: &dyn Fn(&Path, &Path) -> std::io::Result<()>, make_dir: &dyn Fn(&Path) -> std::io::Result<()>) -> std::io::Result<()> {
        make_dir(into)?;
        #[allow(clippy::disallowed_methods)]
        let children: Vec<_> = fs::read_dir(here)?.flatten().collect();
        for child in children {
            let (from, to) = (child.path(), into.join(child.file_name()));
            if child.file_type()?.is_dir() && !is_link(&from) {
                walk(&from, &to, rename, make_dir)?;
            } else {
                rename(&from, &to)?;
            }
        }
        Ok(())
    }
    walk(source, dest, &rename, &make_dir)?;
    remove_tree(source)
}

/// The listener's asset path for a Content entry: `<content_root>/<package path>`, or
/// `/Game/...` when the listener names no root.
pub fn uefn_asset_path(editor: &dyn Editor, rel: &str) -> Result<String, BridgeError> {
    let package = content_package_rel(rel);
    let info = editor.listener("get_project_info", json!({}), 4.0)?;
    let root = info["content_root"].as_str().unwrap_or_default().trim().trim_end_matches('/').to_string();
    Ok(if root.is_empty() { format!("/Game/{package}") } else { format!("{root}/{package}") })
}

/// `content_package_rel`: `Content/Foo/Bar.uasset` is `Foo/Bar`.
pub fn content_package_rel(rel: &str) -> String {
    let mut rel = rel.trim().replace('\\', "/").trim_matches('/').to_string();
    if rel.to_lowercase().starts_with("content/") {
        rel = rel[8..].to_string();
    }
    let lower = rel.to_lowercase();
    for suffix in [".uasset", ".umap"] {
        if lower.ends_with(suffix) {
            return rel[..rel.len() - suffix.len()].to_string();
        }
    }
    rel.trim_end_matches('/').to_string()
}

pub const UEFN_OFFLINE: &str = "UEFN listener offline — open this island in UEFN to delete Content assets. Disk-only delete leaves them in the Content Browser.";

/// `_uefn_delete_content_entry`: `.uasset` / `.umap` files (or a folder of them) deleted
/// through UEFN. No editor reads as UEFN closed.
pub fn delete_assets(editor: Option<&dyn Editor>, rel: &str) -> Result<(), String> {
    let Some(editor) = editor else { return Err(UEFN_OFFLINE.into()) };
    let rel = rel.trim().replace('\\', "/").trim_matches('/').to_string();
    let offline = |err: BridgeError| match err {
        BridgeError::Offline(_) => UEFN_OFFLINE.to_string(),
        other => other.message().to_string(),
    };
    let asset_path = uefn_asset_path(editor, &rel).map_err(offline)?;
    let lower = rel.to_lowercase();
    let is_file = lower.ends_with(".uasset") || lower.ends_with(".umap");
    let (command, params, timeout) = if is_file { ("delete_asset", json!({"asset_path": asset_path}), 60.0) } else { ("delete_directory", json!({"directory": asset_path}), 120.0) };
    let res = editor.listener(command, params, timeout).map_err(offline)?;
    if res["success"] == false {
        let kind = if is_file { "asset" } else { "folder" };
        return Err(format!("UEFN refused to delete {kind}: {asset_path}"));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
pub mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Mutex};

    /// A source control whose status never answers until the test drops the sender.
    pub struct StuckLore {
        pub calls: AtomicUsize,
        gate: Mutex<mpsc::Receiver<()>>,
    }

    impl StuckLore {
        pub fn stuck() -> (Arc<StuckLore>, mpsc::Sender<()>) {
            let (let_go, gate) = mpsc::channel();
            (Arc::new(StuckLore { calls: AtomicUsize::new(0), gate: Mutex::new(gate) }), let_go)
        }

        /// Waits until a clean-up is inside the status call.
        pub fn wait_called(&self) {
            let started = Instant::now();
            while self.calls.load(Ordering::SeqCst) == 0 {
                assert!(started.elapsed() < Duration::from_secs(5), "the clean-up never started");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Backend for StuckLore {
        fn status(&self, _root: &str) -> Result<Value, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let _ = self.gate.lock().unwrap().recv();
            Err("let go".into())
        }

        fn drop_paths(&self, _root: &str, paths: &[String]) -> Result<Value, String> {
            Ok(json!({"ok": true, "dropped": paths}))
        }

        fn revert_local(&self, _root: &str) -> Result<Value, String> {
            Ok(json!({"ok": true}))
        }
    }

    #[test]
    fn the_wait_finds_the_clean_up_however_the_island_is_spelled() {
        let root = std::env::temp_dir().join(format!("ducky-editor-tidy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(".lore")).unwrap();
        let (lore, let_go) = StuckLore::stuck();
        assert!(drop_lore_orphans_with(&root, &["Content/A".into()], Some(lore.clone() as Lore)));
        lore.wait_called();
        let spelled = format!("{}/", root.to_string_lossy().replace('\\', "/").to_uppercase());
        assert!(!wait_lore_tidy(Path::new(if cfg!(windows) { &spelled } else { root.to_str().unwrap() }), Duration::from_millis(50)));
        drop(let_go);
        assert!(wait_lore_tidy(&root, Duration::from_secs(5)));
        let _ = fs::remove_dir_all(root.join(".lore"));
        assert!(!drop_lore_orphans_with(&root, &[], None), "no .lore, nothing queued");
        let _ = fs::remove_dir_all(&root);
    }

    /// A made-up UEFN: answers what the test set, and does what a real Move / Delete does.
    #[derive(Default)]
    pub struct StandIn {
        pub island: String,
        pub package: String,
        pub content_root: String,
        pub offline: bool,
        /// Listener commands that answer `{"error": …}` as Failed.
        pub refuse: Vec<(String, String)>,
        /// Move copies and leaves the source: UEFN stopping partway.
        pub partway: bool,
        pub calls: Mutex<Vec<String>>,
        pub root: PathBuf,
    }

    impl StandIn {
        fn disk(&self, verse: &str) -> PathBuf {
            let rel = verse.strip_prefix(&self.package).unwrap_or(verse).trim_start_matches('/');
            self.root.join("Content").join(rel)
        }
    }

    impl Editor for StandIn {
        fn open_island(&self) -> String {
            self.island.clone()
        }

        fn verse_tool(&self, tool: &str, arguments: Value, _timeout_s: f64) -> Result<String, String> {
            self.calls.lock().unwrap().push(format!("{tool} {arguments}"));
            match tool {
                "ListFiles" => Ok(format!("{} [Ducky: note]", json!({"returnValue": [{"name": "/Verse.org (Verse)"}, {"name": self.package}]}))),
                "Move" => {
                    let (from, to) = (self.disk(arguments["sourcePath"].as_str().unwrap()), self.disk(arguments["destinationPath"].as_str().unwrap()));
                    fs::create_dir_all(to.parent().unwrap()).unwrap();
                    let moved = if self.partway { fs::copy(from, to).map(drop) } else { fs::rename(from, to) };
                    moved.map(|()| "{}".into()).map_err(|e| e.to_string())
                }
                "Delete" => {
                    let gone = self.disk(arguments["path"].as_str().unwrap());
                    let removed = if gone.is_dir() { fs::remove_dir_all(gone) } else { fs::remove_file(gone) };
                    removed.map(|()| "{}".into()).map_err(|e| e.to_string())
                }
                _ => Err("no tool".into()),
            }
        }

        fn listener(&self, command: &str, params: Value, _timeout_s: f64) -> Result<Value, BridgeError> {
            if self.offline {
                return Err(BridgeError::Offline("offline".into()));
            }
            self.calls.lock().unwrap().push(format!("{command} {params}"));
            if let Some((_, err)) = self.refuse.iter().find(|(c, _)| c == command) {
                return Err(BridgeError::Failed(err.clone()));
            }
            if command == "spawn_actor" {
                return Ok(json!({"actor": {"path": "Spawned_2"}}));
            }
            Ok(if command == "get_project_info" { json!({"content_root": self.content_root}) } else { json!({}) })
        }

        fn offline_reason(&self, program: &str) -> String {
            if self.offline && program == "uefn" { UEFN_CLOSED.into() } else { String::new() }
        }
    }

    #[test]
    fn the_package_is_the_open_islands_and_paths_map_into_it() {
        let root = std::env::temp_dir().join(format!("ducky-editor-pkg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Content/Verse/A")).unwrap();
        fs::write(root.join("Isle.uefnproject"), "{}").unwrap();
        fs::write(root.join("Content/Verse/A/b.verse"), "x").unwrap();
        let root = real_path(&root);
        let closed = StandIn { package: "/Isle".into(), ..StandIn::default() };
        assert_eq!(island_package(&closed, &root), "");
        let open = StandIn { island: root.to_string_lossy().into(), package: "/Isle".into(), ..StandIn::default() };
        assert_eq!(island_package(&open, &root), "/Isle");
        assert_eq!(verse_path("/Isle", &root, &root.join("Content/Verse/A/b.verse")), "/Isle/Verse/A/b.verse");
        assert!(toolset_takes(&root.join("Content/Verse")));
        fs::write(root.join("Content/Verse/A/notes.txt"), "x").unwrap();
        assert!(!toolset_takes(&root.join("Content/Verse")) && holds_verse(&root.join("Content/Verse")));
        assert_eq!(content_package_rel("Content/Foo/Bar.uasset"), "Foo/Bar");
        let _ = fs::remove_dir_all(&root);
    }
}

//! The watcher (`backend/workspace/human_watch.py`): island text files changed by someone
//! other than Ducky (Explorer, VS Code, UEFN) become "You" rows of the change journal.
//! Writes the pipeline made are matched against the ledger index, so they never show twice.
//!
//! The debounce is Python's: a file is recorded once two scans in a row read the same
//! text, so a burst of saves is one row. Between scans the thread sleeps on a Windows
//! change notice for `Content/Verse` (FindFirstChangeNotification, what Python waits on),
//! with a rescan every [`RESCAN`] in case a notice was missed. It reads the disk only,
//! never UEFN.
//!
//! ponytail: the notice is Win32 through windows-sys, not the `notify` crate: the same
//! wait Python does, with no new dependency. Elsewhere it polls every [`POLL`].

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::diff::line_delta;
use super::journal::Ledger;
use super::paths::{content_hash, island_root, normalize_rel, real_path};
use super::writer::{Decision, Journal, WriteRecord, SOURCE_USER, TEXT_READ_MAX_BYTES};
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

pub const WATCH_REL: &str = "Content/Verse";
const WATCH_EXT: [&str; 5] = ["verse", "json", "md", "txt", "csv"];
const SKIP_DIR: [&str; 4] = ["Generated", "_INT", "__ExternalActors__", "__ExternalObjects__"];
const POLL: Duration = Duration::from_secs(2);
/// Nothing to watch: look for an island this often.
const NO_ISLAND: Duration = Duration::from_secs(30);
/// With change notices, still rescan this often.
const RESCAN: Duration = Duration::from_secs(60);
const STABLE_POLLS: u32 = 2;
const RECENT_WINDOW_S: f64 = 60.0;

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// One watched file as a scan saw it.
#[derive(Clone, Debug, Default, PartialEq)]
struct Row {
    hash: String,
    content: String,
    mtime_ns: u128,
    size: u64,
    full: PathBuf,
}

struct Pending {
    fp: String,
    polls: u32,
    new: Option<Row>,
}

/// `_canon_watch_key`: always island-relative; `.ducky/**` is Ducky's, never watched.
fn canon_key(rel: &str) -> String {
    let p = normalize_rel(rel);
    let lower = p.to_lowercase();
    if p.is_empty() || p == ".ducky" || p.starts_with(".ducky/") {
        return String::new();
    }
    if !lower.starts_with("content/") && (lower.starts_with("verse/") || lower.starts_with("python/")) {
        return format!("Content/{p}");
    }
    p
}

/// `_fp`: the hash only. Editors touch mtime without changing bytes.
fn fp(row: Option<&Row>) -> String {
    match row {
        None => "missing".into(),
        Some(row) if row.hash.is_empty() => "empty".into(),
        Some(row) => row.hash.clone(),
    }
}

fn same(old: Option<&Row>, new: Option<&Row>) -> bool {
    match (old, new) {
        (None, None) => true,
        (Some(old), Some(new)) if !old.hash.is_empty() && !new.hash.is_empty() => old.hash == new.hash,
        (Some(old), Some(new)) => old.mtime_ns == new.mtime_ns && old.size == new.size,
        _ => false,
    }
}

#[allow(clippy::disallowed_methods)]
fn read_text(full: &Path) -> Option<String> {
    std::fs::read(full).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// `_read_file`: the text on disk now, "" when gone.
fn read_file(row: Option<&Row>) -> String {
    row.filter(|row| !row.full.as_os_str().is_empty() && row.full.is_file()).and_then(|row| read_text(&row.full)).unwrap_or_default()
}

/// Who made a change on disk: the one ducky running now (`live`; Claude Code's own Edit lands
/// before its run is journaled), else the person, as `identity.user_writer` names them.
fn watch_writer(live: Option<Value>) -> Map<String, Value> {
    let mut writer = match live {
        Some(Value::Object(ducky)) if ducky.get("run_id").is_some_and(truthy) => ducky,
        _ => {
            let mut you: Map<String, Value> =
                ["source", "run_id", "conv_id", "profile_id", "ducky_name", "model", "group_id", "coding_agent"].iter().map(|k| (k.to_string(), json!(""))).collect();
            you.insert("source".into(), json!(SOURCE_USER));
            you
        }
    };
    writer.insert("tool".into(), json!("external"));
    writer
}

#[derive(Default)]
pub struct HumanWatch {
    /// The one ducky whose turn runs now (`live_runs::recent_agent_writer`); None: every
    /// change is the person's.
    live: Option<fn() -> Option<Value>>,
    seen: HashMap<String, Row>,
    pending: HashMap<String, Pending>,
    seeded: bool,
    /// rel -> (mtime, size, text, hash): a file not touched since the last scan is not re-read.
    reads: HashMap<String, (u128, u64, String, String)>,
    island: PathBuf,
}

impl HumanWatch {
    /// One scan of `root`'s island. Answers how many changes it recorded.
    pub fn tick(&mut self, ledger: &Ledger, root: &Path) -> Result<usize, String> {
        let island = real_path(&island_root(root));
        if island != self.island {
            // Another project: start over from its own saved index, never diff the two.
            *self = HumanWatch { island: island.clone(), live: self.live, ..HumanWatch::default() };
        }
        if !self.seeded {
            self.seen = load_saved(ledger, root)?;
            self.seeded = true;
            if self.seen.is_empty() {
                self.seen = self.scan(&island);
                for row in self.seen.values().filter(|row| !row.content.is_empty()) {
                    let _ = ledger.remember_blob(&row.content);
                }
                save_saved(ledger, root, &self.seen)?;
                return Ok(0);
            }
        }
        let current = self.scan(&island);
        let at = now();
        let paths: BTreeSet<String> = self.seen.keys().chain(current.keys()).chain(self.pending.keys()).cloned().collect();
        let mut committed = 0;
        for rel in paths {
            let new = current.get(&rel);
            let print = fp(new);
            let waiting = self.pending.get_mut(&rel);
            if waiting.is_none() && same(self.seen.get(&rel), new) {
                continue;
            }
            let Some(waiting) = waiting.filter(|w| w.fp == print) else {
                self.pending.insert(rel, Pending { fp: print, polls: 1, new: new.cloned() });
                continue;
            };
            waiting.polls += 1;
            waiting.new = new.cloned();
            if waiting.polls < STABLE_POLLS {
                continue;
            }
            let mut new = self.pending.remove(&rel).and_then(|w| w.new);
            let old = self.seen.get(&rel).cloned();
            self.commit(ledger, root, &rel, old.as_ref(), new.as_mut(), at)?;
            match new {
                Some(row) => self.seen.insert(rel, row),
                None => self.seen.remove(&rel),
            };
            committed += 1;
        }
        // One index write per scan, not one per changed file.
        if committed > 0 {
            save_saved(ledger, root, &self.seen)?;
        }
        Ok(committed)
    }

    /// `_scan`: every watched file's text, re-reading only what changed since the last scan.
    #[allow(clippy::disallowed_methods)]
    fn scan(&mut self, island: &Path) -> HashMap<String, Row> {
        let mut found = HashMap::new();
        let base = island.join(WATCH_REL);
        let mut stack = if base.is_dir() { vec![base] } else { Vec::new() };
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Ok(kind) = entry.file_type() else { continue };
                if kind.is_dir() {
                    if !SKIP_DIR.contains(&name.as_str()) && !name.starts_with('.') {
                        stack.push(entry.path());
                    }
                    continue;
                }
                let ext = Path::new(&name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
                if !WATCH_EXT.contains(&ext.as_str()) {
                    continue;
                }
                let full = entry.path();
                let Ok(tail) = full.strip_prefix(island) else { continue };
                let rel = canon_key(&tail.to_string_lossy().replace('\\', "/"));
                let Ok(meta) = entry.metadata() else { continue };
                if rel.is_empty() || meta.len() > TEXT_READ_MAX_BYTES {
                    continue;
                }
                let mtime_ns = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
                let size = meta.len();
                let (content, hash) = match self.reads.get(&rel) {
                    Some((m, s, body, digest)) if *m == mtime_ns && *s == size => (body.clone(), digest.clone()),
                    _ => {
                        let Some(body) = read_text(&full) else { continue };
                        let digest = content_hash(&body);
                        self.reads.insert(rel.clone(), (mtime_ns, size, body.clone(), digest.clone()));
                        (body, digest)
                    }
                };
                found.insert(rel, Row { hash, content, mtime_ns, size, full });
            }
        }
        self.reads.retain(|rel, _| found.contains_key(rel));
        found
    }

    fn commit(&self, ledger: &Ledger, root: &Path, rel: &str, old: Option<&Row>, new: Option<&mut Row>, at: f64) -> Result<(), String> {
        let before = read_known(ledger, old);
        let after = read_file(new.as_deref());
        let mut before_hash = old.map(|o| o.hash.clone()).filter(|h| !h.is_empty()).unwrap_or_else(|| if before.is_empty() { String::new() } else { content_hash(&before) });
        let after_hash = if after.is_empty() { String::new() } else { content_hash(&after) };
        let gone = new.is_none();
        let full = new.as_ref().map(|n| n.full.clone()).or_else(|| old.map(|o| o.full.clone())).unwrap_or_default();
        if let Some(new) = new {
            new.hash = after_hash.clone();
            new.content = after.clone();
            if !after.is_empty() {
                let _ = ledger.remember_blob(&after);
            }
        }
        if old.is_some() && before_hash.is_empty() && !before.is_empty() {
            before_hash = content_hash(&before);
        }
        if pipeline_owns(ledger, root, rel, &after_hash, gone)? || (before_hash == after_hash && old.is_some() != gone) {
            return Ok(());
        }
        let op = match (old.is_some(), gone) {
            (false, false) => "create",
            (_, true) => "delete",
            _ => "write",
        };
        let (lines_added, lines_removed) = line_delta(&before, &after);
        let record = WriteRecord {
            op: op.into(),
            path: rel.into(),
            from_path: String::new(),
            before,
            after,
            before_hash,
            after_hash,
            existed_before: old.is_some(),
            tool: "external".into(),
            writer: watch_writer(self.live.and_then(|live| live())),
            ctx: None,
            ts: at,
            lines_added,
            lines_removed,
            decision: Decision::allow(),
            project_root: root.to_path_buf(),
            abs_path: full,
            trash_token: String::new(),
            outcome: "ok".into(),
            reason: String::new(),
            editor: Value::Null,
        };
        ledger.record(&record).map(|_| ())
    }
}

/// `_read_known`: the text a file had at the last scan.
fn read_known(ledger: &Ledger, old: Option<&Row>) -> String {
    let Some(old) = old else { return String::new() };
    if !old.content.is_empty() {
        return old.content.clone();
    }
    if let Some(text) = (!old.hash.is_empty()).then(|| ledger.blob(&old.hash)).flatten() {
        return text;
    }
    read_file(Some(old))
}

/// `_pipeline_owns`: the pipeline made this change (its index stamp or a recent entry
/// already has this text, or it just deleted the file).
fn pipeline_owns(ledger: &Ledger, root: &Path, rel: &str, after_hash: &str, gone: bool) -> Result<bool, String> {
    if let Some(stamp) = ledger.index_stamp(rel, root)? {
        // Python's fresh-tombstone test gives the same answer as this one, so it is folded in.
        if gone && truthy(&stamp["deleted"]) {
            return Ok(true);
        }
        if !gone && !after_hash.is_empty() && stamp["hash"].as_str() == Some(after_hash) {
            return Ok(true);
        }
    }
    Ok(!after_hash.is_empty() && ledger.recent_after_hash(rel, after_hash, root, RECENT_WINDOW_S)?)
}

/// `_load_saved`: the index a previous session left, so edits made while Ducky was closed show.
fn load_saved(ledger: &Ledger, root: &Path) -> Result<HashMap<String, Row>, String> {
    let raw = ledger.watch_get(root)?;
    Ok(raw
        .iter()
        .filter_map(|(key, value)| {
            let digest = if value.is_object() { value["hash"].as_str().unwrap_or_default().to_string() } else { value.as_str().unwrap_or_default().to_string() };
            let rel = canon_key(key);
            (!rel.is_empty() && !digest.is_empty()).then(|| (rel, Row { hash: digest, ..Row::default() }))
        })
        .collect())
}

fn save_saved(ledger: &Ledger, root: &Path, seen: &HashMap<String, Row>) -> Result<(), String> {
    let mut rows: Vec<(&String, &Row)> = seen.iter().filter(|(_, row)| !row.hash.is_empty()).collect();
    rows.sort_by(|a, b| a.0.cmp(b.0));
    ledger.watch_replace(root, rows.into_iter().map(|(rel, row)| (rel.clone(), json!(row.hash))).collect())
}

/// A change notice on one folder tree (`_DirNotifier`).
#[cfg(windows)]
struct Notifier(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Notifier {
    fn open(dir: &Path) -> Option<Notifier> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{
            FindFirstChangeNotificationW, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        };
        if !dir.is_dir() {
            return None;
        }
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
        // SAFETY: `wide` is a NUL-terminated path that outlives the call.
        let handle = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 1, filter) };
        (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(Notifier(handle))
    }

    /// Until something changed since the last wait, or `timeout`; Err when the notice broke.
    fn wait(&self, timeout: Duration) -> Result<(), ()> {
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::Storage::FileSystem::FindNextChangeNotification;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: the handle is open until drop.
        let result = unsafe { WaitForSingleObject(self.0, timeout.as_millis().min(u32::MAX as u128) as u32) };
        if result == WAIT_TIMEOUT {
            return Ok(());
        }
        // SAFETY: as above.
        if result != 0 || unsafe { FindNextChangeNotification(self.0) } == 0 {
            return Err(());
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for Notifier {
    fn drop(&mut self) {
        // SAFETY: opened by FindFirstChangeNotificationW, closed once.
        unsafe { windows_sys::Win32::Storage::FileSystem::FindCloseChangeNotification(self.0) };
    }
}

#[cfg(not(windows))]
struct Notifier;

#[cfg(not(windows))]
impl Notifier {
    fn open(_dir: &Path) -> Option<Notifier> {
        None
    }

    fn wait(&self, _timeout: Duration) -> Result<(), ()> {
        Err(())
    }
}

/// Watch the open island on a thread of its own, for as long as the app runs: from 1.2.534
/// to 1.2.552 nothing started this, so what the person changed outside Ducky never showed
/// in Changes.
pub fn start(api: Arc<Api>) {
    let rt = tokio::runtime::Handle::current();
    let thread = std::thread::Builder::new().name("changeset-human-watch".into());
    let started = thread.spawn(move || run(|| rt.block_on(watched(&api, rt.clone()))));
    if let Err(error) = started {
        eprintln!("the edit watcher did not start: {error}");
    }
}

/// The journal and the open project; None with the journal off, or no project.
async fn watched(api: &Api, rt: tokio::runtime::Handle) -> Option<(Arc<Ledger>, PathBuf)> {
    let settings = crate::api::settings::load(api).await.ok()?;
    let root = settings.fields.get("uefn_project_root").filter(|root| truthy(root)).map(pystr)?;
    let journaled = settings.fields.get("changeset_journal_enabled").is_none_or(truthy);
    let store = api.repos.store().await.ok()?.clone();
    (journaled && !root.trim().is_empty()).then(|| (Ledger::new(store, rt), PathBuf::from(root.trim())))
}

#[allow(clippy::disallowed_methods)] // the watcher's own thread
fn run(watched: impl Fn() -> Option<(Arc<Ledger>, PathBuf)>) {
    let mut watch = HumanWatch { live: Some(crate::panel_chats::live_runs::recent_agent_writer), ..HumanWatch::default() };
    let mut notice: Option<(PathBuf, Notifier)> = None;
    loop {
        if let Some((ledger, root)) = watched() {
            let _ = watch.tick(&ledger, &root); // a failed scan is retried next time
        }
        let dir = watch.island.join(WATCH_REL);
        // No project, or one with no Verse folder (and none just deleted).
        if watch.pending.is_empty() && !dir.is_dir() {
            notice = None;
            std::thread::sleep(NO_ISLAND);
            continue;
        }
        if notice.as_ref().is_none_or(|(at, _)| *at != dir) {
            notice = Notifier::open(&dir).map(|n| (dir, n));
        }
        match notice.as_ref().filter(|_| watch.pending.is_empty()).map(|(_, notifier)| notifier.wait(RESCAN)) {
            Some(Ok(())) => {}
            // An edit still settles, or there are no notices here: the plain poll.
            None => std::thread::sleep(POLL),
            Some(Err(())) => {
                notice = None; // reopened next time
                std::thread::sleep(POLL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::journal::project_id;
    use crate::store::Store;

    #[test]
    fn keys_are_island_relative() {
        assert_eq!(canon_key("Verse/a.verse"), "Content/Verse/a.verse");
        assert_eq!(canon_key("Content\\Verse/a.verse"), "Content/Verse/a.verse");
        assert_eq!(canon_key(".ducky/plan.md"), "");
        assert!(same(None, None) && !same(None, Some(&Row::default())));
        assert_eq!(fp(Some(&Row::default())), "empty");
    }

    /// `test` on an island with one Verse file, its journal in a database of its own.
    #[allow(clippy::disallowed_methods)]
    fn on_an_island<T: Send + 'static>(name: &str, test: impl FnOnce(&Ledger, &Path) -> T + Send + 'static) -> (PathBuf, T) {
        let dir = std::env::temp_dir().join(format!("ducky-watch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("Isle");
        std::fs::create_dir_all(root.join("Content/Verse")).unwrap();
        std::fs::write(root.join("Isle.uefnproject"), "{}").unwrap();
        std::fs::write(root.join("Content/Verse/a.verse"), "one\n").unwrap();
        let db = dir.join("ducky.db");
        crate::store::migrate::ensure(&db).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let ledger = Ledger::new(Store::open(&db).unwrap(), rt.handle().clone());
        let isle = root.clone();
        let out = rt.block_on(rt.spawn_blocking(move || test(&ledger, &isle))).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        (root, out)
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_change_while_one_ducky_works_is_that_duckys_not_yours() {
        let (_, (hers, yours)) = on_an_island("live", |ledger, root| {
            let ducky = || Some(json!({"source": "agent", "run_id": "r1", "conv_id": "c1", "ducky_name": "Builder"}));
            let save = |watch: &mut HumanWatch, text: &str| {
                std::fs::write(root.join("Content/Verse/a.verse"), text).unwrap();
                watch.tick(ledger, root).unwrap() + watch.tick(ledger, root).unwrap()
            };
            let mut watch = HumanWatch { live: Some(ducky), ..HumanWatch::default() };
            watch.tick(ledger, root).unwrap();
            assert_eq!(save(&mut watch, "by her tool\n"), 1);
            let hers = ledger.list_runs(root, "", &[], 50, None, false).unwrap();
            watch.live = Some(|| None); // her turn ended
            assert_eq!(save(&mut watch, "by hand\n"), 1);
            (hers, ledger.list_runs(root, "", &[], 50, None, false).unwrap())
        });
        assert_eq!(hers.len(), 1);
        assert_eq!((&hers[0]["run_id"], &hers[0]["ducky_name"]), (&json!("r1"), &json!("Builder")));
        assert!(yours.iter().any(|run| run["ducky_name"] == "You" && run["run_id"].as_str().is_some_and(|id| id.starts_with("human:"))), "{yours:?}");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_burst_of_saves_is_one_row_and_pipeline_writes_none() {
        let (_, (counts, runs, ids)) = on_an_island("burst", |l, r| {
            let mut watch = HumanWatch::default();
            assert_eq!(watch.tick(l, r).unwrap(), 0); // the first scan only seeds the index
            for n in 0..5000 {
                std::fs::write(r.join("Content/Verse/a.verse"), format!("save {n}\n")).unwrap();
            }
            let counts = [watch.tick(l, r).unwrap(), watch.tick(l, r).unwrap(), watch.tick(l, r).unwrap()];
            // Read while the island is there: once it is deleted no `.uefnproject` is found.
            let ids = (project_id(r), project_id(&r.join("Content")));
            (counts, l.list_runs(r, "", &[], 50, None, false).unwrap(), ids)
        });
        assert_eq!(counts, [0, 1, 0]);
        let human = runs.iter().find(|run| run["run_id"].as_str().is_some_and(|id| id.starts_with("human:"))).unwrap();
        let entries = human["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!((entries[0]["path"].clone(), entries[0]["tool"].clone(), entries[0]["lines_added"].clone()), (json!("Content/Verse/a.verse"), json!("external"), json!(1)));
        assert_eq!(ids.0, ids.1);
    }
}

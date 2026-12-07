//! The project scan (`verse_editor/lsp/diagnostics_scan.py`): every Verse file that
//! needs a check is opened in a verse-lsp of the scan's own, its diagnostics become the
//! Problems list's rows, and the windows hear each step.
//!
//! One scan runs at a time; a later request waits for it, then checks what is still
//! stale. Only a stop (the Stop button, another island) ends a running scan.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::diagnostics::{self, Files};
use super::stdio::{file_uri, Session};
use crate::api::project_paths::verse_workspace;
use crate::api::settings::failed;
use crate::api::Api;
use crate::store::misc;
use crate::store::pyjson::{int, pystr, truthy};

#[derive(Default)]
struct Scans {
    /// The running scan: its number, its island and its verse-lsp.
    active: Option<(u64, String, Arc<Session>)>,
    /// Goes up with every stop: a scan that waited through one does not run.
    stops: u64,
    /// The last id given to a scan; the windows drop events of an older one.
    ids: i64,
    made: u64,
}

static SCANS: Mutex<Scans> = Mutex::new(Scans { active: None, stops: 0, ids: 0, made: 0 });
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn scans() -> MutexGuard<'static, Scans> {
    SCANS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `allocate_scan_id`.
pub fn next_id() -> i64 {
    let mut scans = scans();
    scans.ids += 1;
    scans.ids
}

/// `is_scan_active`: a scan of this island is running.
pub fn is_active(root: &str) -> bool {
    scans().active.as_ref().is_some_and(|(_, active, _)| active == root)
}

/// `abort_active_scan`, but for the last step: the running scan is no longer the
/// active one and queued ones will not run; the caller stops the session it gets.
pub fn unhook() -> Option<Arc<Session>> {
    let mut scans = scans();
    scans.stops += 1;
    scans.active.take().map(|(_, _, session)| session)
}

fn stopped(number: u64) -> bool {
    scans().active.as_ref().is_none_or(|(active, _, _)| *active != number)
}

/// verse-lsp disagrees with UEFN's compiler here. Nov 2 2026: 26 "Invalid access of
/// internal function" errors on `.Await()` that the build accepted; an agent spent a
/// whole turn rewriting good code.
fn false_positive(diag: &Value) -> bool {
    let low = Some(&diag["message"]).filter(|message| truthy(message)).map(pystr).unwrap_or_default().to_lowercase();
    low.contains("invalid access of internal function") && (low.contains("await") || low.contains("listenable"))
}

/// `_diagnostics_to_items`: the Problems rows of a file. verse-lsp often says one
/// unknown identifier twice on a line (the type and its constructor): the leftmost stays.
/// ponytail: an entry that is no object is skipped; Python fails the scan on one.
pub fn items(diags: &[Value]) -> Vec<Value> {
    let mut best: Vec<((&str, i64, String), i64)> = Vec::new();
    for diag in diags.iter().filter(|diag| diag.is_object() && !false_positive(diag)) {
        let severity = diag["severity"].as_f64();
        if severity == Some(3.0) || severity == Some(4.0) {
            continue;
        }
        let kind = if severity == Some(2.0) { "warning" } else { "error" };
        let start = &diag["range"]["start"];
        let (line, column) = (int(&start["line"]) + 1, int(&start["character"]) + 1);
        let key = (kind, line, Some(&diag["message"]).filter(|message| truthy(message)).map(pystr).unwrap_or_default());
        match best.iter_mut().find(|(known, _)| *known == key) {
            Some((_, kept)) => *kept = column.min(*kept),
            None => best.push((key, column)),
        }
    }
    best.sort_by_key(|((_, line, _), column)| (*line, *column));
    best.into_iter().map(|((kind, line, message), column)| json!({"line": line, "column": column, "message": message, "severity": kind})).collect()
}

fn counts(items: &[Value]) -> (usize, usize) {
    let of = |kind: &str| items.iter().filter(|item| item["severity"] == kind).count();
    (of("error"), of("warning"))
}

/// A Verse file to check.
struct Source {
    /// Its path under the island, as the disk spells it, with `/`.
    rel: String,
    key: String,
    abs: PathBuf,
    text: String,
    /// `(mtime_ns, size)` captured before reading `text`, so concurrent edits invalidate cleanly.
    fingerprint: Option<(i64, i64)>,
    /// Its modified time in seconds.
    modified: f64,
}

/// `Content/**/*.verse` in `sorted(Path)` order: part by part, small letters on Windows.
/// Skips `__ExternalActors__`, `__ExternalObjects__`, hidden folders, `node_modules`, and symlinks.
#[allow(clippy::disallowed_methods)] // reads folders: runs inside spawn_blocking
pub(crate) fn verse_paths(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let content = root.join("Content");
    if !content.is_dir() {
        return found;
    }
    let mut pending = vec![content];
    while let Some(folder) = pending.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let (path, raw_name) = (entry.path(), entry.file_name().to_string_lossy().into_owned());
            let name = if cfg!(windows) { raw_name.to_lowercase() } else { raw_name.clone() };
            if path.is_dir() {
                // Skip symlinks, __ExternalActors__/__ExternalObjects__, hidden dirs, node_modules.
                if !entry.file_type().is_ok_and(|kind| kind.is_symlink()) && !diagnostics::should_skip_dir(&raw_name) {
                    pending.push(path);
                }
            } else if name.ends_with(".verse") && path.is_file() {
                found.push(path);
            }
        }
    }
    let parts = |path: &PathBuf| -> Vec<String> {
        let part = |part: std::path::Component| part.as_os_str().to_string_lossy().into_owned();
        path.components().map(part).map(|part| if cfg!(windows) { part.to_lowercase() } else { part }).collect()
    };
    found.sort_by_cached_key(parts);
    found
}

fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

/// `list_verse_scan_paths(full=True)`: the key of every Verse file a full scan checks.
pub fn all_keys(root: &Path) -> Vec<String> {
    verse_paths(root).iter().map(|path| diagnostics::norm_key(&rel(root, path))).collect()
}

/// Compute the exact scan order (newest-first, deduplicated) in a single filtered disk walk.
/// Used both to announce `started` and inside `scan()` so UI rows match actual execution order.
pub fn plan_paths(root: &Path, cache: &Files, full: bool, clean_build_ns: Option<i64>) -> Vec<String> {
    let paths = verse_paths(root);
    let disk: Vec<(String, PathBuf)> = paths.into_iter().map(|path| (diagnostics::norm_key(&rel(root, &path)), path)).collect();
    let mut selected: Vec<(String, f64)> = if full {
        disk.iter()
            .map(|(key, path)| {
                let mtime = diagnostics::fingerprint(path).map_or(0.0, |(ns, _)| ns as f64 / 1e9);
                (key.clone(), mtime)
            })
            .collect()
    } else {
        let stale: HashSet<String> = diagnostics::stale_keys_for_disk(&disk, cache, clean_build_ns).into_iter().collect();
        disk.iter()
            .filter(|(key, _)| stale.contains(key))
            .map(|(key, path)| {
                let mtime = diagnostics::fingerprint(path).map_or(0.0, |(ns, _)| ns as f64 / 1e9);
                (key.clone(), mtime)
            })
            .collect()
    };
    // Newest first (stable tie-break by alphabetical key order from verse_paths).
    selected.sort_by(|one, other| other.1.total_cmp(&one.1));
    let mut seen = HashSet::new();
    selected.into_iter().filter_map(|(key, _)| seen.insert(key.clone()).then_some(key)).collect()
}

/// `_collect_verse_files`, with each file's text as Python reads it (`\n` line ends).
/// ponytail: bytes that are no UTF-8 are replaced; Python fails the scan on them.
#[allow(clippy::disallowed_methods)] // reads files: runs inside spawn_blocking
fn sources(root: &Path) -> Vec<Source> {
    let source = |path: PathBuf| {
        let rel = rel(root, &path);
        let fp = diagnostics::fingerprint(&path);
        let text = std::fs::read(&path).map(|bytes| String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n")).unwrap_or_default();
        let modified = fp.map_or(0.0, |(mtime_ns, _)| mtime_ns as f64 / 1e9);
        Source { key: diagnostics::norm_key(&rel), rel, abs: path, text, fingerprint: fp, modified }
    };
    verse_paths(root).into_iter().map(source).collect()
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|stopped| stopped.to_string())
}

/// What to scan, and for whom.
pub struct Ask {
    pub root: String,
    /// The id the island's rows are kept under.
    pub slug: String,
    /// Every file, not only the stale ones.
    pub full: bool,
    /// The caller already told the windows it started with `paths`.
    pub announced: bool,
    pub scan_id: i64,
    /// Timestamp (ns since epoch) of the latest 0-error UEFN Verse build, if any.
    pub clean_build_ns: Option<i64>,
}

// The scan the Problems list asks for (Python's `fast`): bigger batches, event-driven waits.
const OPEN_BATCH: usize = 16;
const PULL_LIMIT: Duration = Duration::from_secs(3);
const OPEN_SETTLE_MAX: Duration = Duration::from_millis(900);
const OPEN_SETTLE_QUIET: Duration = Duration::from_millis(150);
const BATCH_REFRESH_MAX: Duration = Duration::from_millis(700);
const BATCH_REFRESH_QUIET: Duration = Duration::from_millis(120);
const CONFIRM_SETTLE: Duration = Duration::from_millis(180);

struct Scan<'a> {
    api: &'a Api,
    ask: &'a Ask,
}

impl Scan<'_> {
    /// One progress event: `fields` under the scan's id, for its island.
    fn say(&self, fields: Value) {
        let mut event = json!({"type": "verse_diagnostics_progress", "scan_id": self.ask.scan_id});
        for (name, value) in fields.as_object().into_iter().flatten() {
            event[name] = value.clone();
        }
        event["project_root"] = json!(self.ask.root);
        self.api.publish(vec![event]);
    }

    /// Persist a batch of checked files in one SQLite transaction (instead of rewriting
    /// the entire project table once per file).
    async fn flush_batch(&self, entries: Map<String, Value>) {
        if entries.is_empty() {
            return;
        }
        let Ok(store) = self.api.repos.store().await else { return };
        let _ = misc::diag_upsert_batch(store, self.ask.slug.clone(), entries).await;
    }

    /// Drop rows of files gone from disk, using the already-walked `disk_keys` set.
    async fn prune_missing(&self, disk_keys: HashSet<String>) {
        // A walk that found no Verse file at all (Content gone or unreadable) keeps the rows.
        if disk_keys.is_empty() {
            return;
        }
        let Ok(store) = self.api.repos.store().await else { return };
        let _ = misc::diag_prune(store, self.ask.slug.clone(), disk_keys).await;
    }
}

/// `scan_project_verse_diagnostics`: wait for the scan's turn, then run it. An error is
/// what the windows are told ended it.
pub async fn scan(api: &Api, ask: &Ask) -> Result<(), String> {
    let other = scans().active.as_ref().is_some_and(|(_, root, _)| *root != ask.root);
    if other {
        // Another island was opened: the old one's scan answers nothing anyone needs.
        if let Some(session) = unhook() {
            session.stop();
        }
    }
    let stops = scans().stops;
    let _turn = TURN.lock().await;
    if scans().stops != stops {
        return Ok(()); // stopped while it waited
    }
    let scan = Scan { api, ask };
    let root = PathBuf::from(&ask.root);
    let store = api.repos.store().await.map_err(failed)?;
    let cache = misc::diag_get(store, ask.slug.clone()).await.unwrap_or_default();
    let at = root.clone();
    let clean_build_ns = ask.clean_build_ns;
    // Single filtered disk walk: derive sources, disk keys, pruning check, and stale keys from it.
    let read = move || {
        let files = sources(&at);
        let disk_pairs: Vec<(String, PathBuf)> = files.iter().map(|f| (f.key.clone(), f.abs.clone())).collect();
        let disk_keys: HashSet<String> = files.iter().map(|f| f.key.clone()).collect();
        let mut cache = cache;
        let had_deleted = cache.keys().any(|k| !disk_keys.contains(k));
        cache.retain(|k, _| disk_keys.contains(k));
        let stale = diagnostics::stale_keys_for_disk(&disk_pairs, &cache, clean_build_ns);
        (files, stale, cache, disk_keys, had_deleted)
    };
    let (files, stale, cache, disk_keys, had_deleted) = blocking(read).await?;
    let stale: HashSet<String> = stale.into_iter().collect();
    if !ask.full && stale.is_empty() {
        if had_deleted {
            scan.prune_missing(disk_keys).await;
        }
        return Ok(()); // nothing to do: no spinner for it
    }
    let mut keys: Vec<String> = if ask.full { files.iter().map(|file| file.key.clone()).collect() } else { stale.iter().cloned().collect() };
    if !ask.full {
        keys.sort();
    }
    // Newest first: the file an agent just wrote is in the first batch, so a scan
    // stopped early has still answered for it.
    let by_key: HashMap<&str, &Source> = files.iter().map(|file| (file.key.as_str(), file)).collect();
    let modified = |key: &String| by_key.get(key.as_str()).map_or(0.0, |file| file.modified);
    keys.sort_by(|one, other| modified(other).total_cmp(&modified(one)));
    let mut seen = HashSet::new();
    keys.retain(|key| seen.insert(key.clone()));
    let to_scan: Vec<&Source> = keys.iter().filter_map(|key| by_key.get(key.as_str()).copied()).collect();
    if to_scan.is_empty() && !ask.full {
        return Ok(());
    }
    if !ask.announced {
        scan.say(json!({"phase": "started", "total": keys.len(), "paths": keys, "index": 0, "path": ""}));
    }
    if files.is_empty() {
        if had_deleted {
            scan.prune_missing(disk_keys).await;
        }
        scan.say(json!({"phase": "done", "total": 0, "index": 0, "path": ""}));
        return Ok(());
    }
    // What is still fresh is in the result, with no progress of its own.
    let mut results = 0;
    if !ask.full {
        results = cache.iter().filter(|(key, entry)| !stale.contains(*key) && entry.is_object()).count();
    }
    let (at, data_dir) = (root.clone(), api.repos.data_dir().to_path_buf());
    let workspace = blocking(move || verse_workspace(&at, &data_dir, true)).await?;
    let session = Arc::new(Session::start(&ask.root, api.repos.data_dir()).await?);
    let number = {
        let mut scans = scans();
        if scans.stops != stops {
            return Ok(());
        }
        scans.made += 1;
        scans.active = Some((scans.made, ask.root.clone(), Arc::clone(&session)));
        scans.made
    };
    let checked = scan.check(&session, number, &workspace_folders(&workspace.folders), &workspace.watch_files, &to_scan, &cache).await;
    session.stop();
    {
        let mut scans = scans();
        if scans.active.as_ref().is_some_and(|(active, _, _)| *active == number) {
            scans.active = None;
        }
    }
    results += checked?;
    if had_deleted || ask.full {
        scan.prune_missing(disk_keys).await;
    }
    scan.say(json!({"phase": "done", "index": results, "total": results, "path": ""}));
    Ok(())
}

fn workspace_folders(folders: &[crate::api::project_paths::Folder]) -> Vec<Value> {
    folders.iter().map(|folder| json!({"uri": file_uri(&folder.path), "name": folder.name})).collect()
}

impl Scan<'_> {
    /// Open the files in batches and read what verse-lsp says of each. The number of
    /// files that got a result.
    async fn check(&self, session: &Session, number: u64, folders: &[Value], watch_files: &[String], to_scan: &[&Source], cache: &Files) -> Result<usize, String> {
        let capabilities = json!({
            "workspace": {"workspaceFolders": true, "diagnostics": {"workspaceDiagnostics": true}},
            "textDocument": {"publishDiagnostics": {"relatedInformation": true}},
        });
        let root_uri = folders.first().map_or_else(|| json!(session.uri("")), |folder| folder["uri"].clone());
        let hello = json!({"processId": null, "rootUri": root_uri, "capabilities": capabilities, "workspaceFolders": folders});
        session.request("initialize", hello, Duration::from_secs(20)).await?;
        session.notify("initialized", json!({})).await?;
        if !watch_files.is_empty() {
            let changes: Vec<Value> = watch_files.iter().map(|file| json!({"uri": file_uri(file), "type": 1})).collect();
            session.notify("workspace/didChangeWatchedFiles", json!({"changes": changes})).await?;
        }
        let (total, mut index, mut results) = (to_scan.len(), 0, 0);
        let total_batches = total.div_ceil(OPEN_BATCH);
        for (batch_idx, batch) in to_scan.chunks(OPEN_BATCH).enumerate() {
            if stopped(number) || !session.is_alive() {
                break;
            }
            let start = batch_idx * OPEN_BATCH;
            let mut opened: Vec<(String, &Source)> = Vec::new();
            for file in batch {
                if stopped(number) {
                    break;
                }
                self.say(json!({"phase": "opening", "index": start + opened.len() + 1, "total": total, "path": file.key}));
                let uri = session.uri(&file.rel);
                let document = json!({"uri": uri, "languageId": "verse", "version": 1, "text": file.text});
                session.notify("textDocument/didOpen", json!({"textDocument": document})).await?;
                opened.push((uri, file));
            }
            if opened.is_empty() || stopped(number) {
                continue;
            }
            let ready = session.published_count();
            let batch_label = if total_batches > 1 {
                format!("Analyzing batch {}/{total_batches} ({} files)…", batch_idx + 1, opened.len())
            } else {
                format!("Analyzing {} file{}…", opened.len(), if opened.len() == 1 { "" } else { "s" })
            };
            self.say(json!({"phase": "analyzing", "index": index, "total": total, "path": "", "message": batch_label}));
            settle_open(session, number, ready + opened.len()).await;
            if stopped(number) || !session.is_alive() {
                break;
            }

            // A batch of opens can publish a false empty set for its later files: send
            // didChange (version 2, same text) for the whole batch and settle once via
            // event-driven publish notifications instead of sleeping serially per file.
            let seq_before: Vec<(String, u64)> = opened.iter().map(|(uri, _)| (uri.clone(), session.publish_seq(uri))).collect();
            for (uri, file) in &opened {
                if stopped(number) || !session.is_alive() {
                    break;
                }
                session
                    .notify("textDocument/didChange", json!({"textDocument": {"uri": uri, "version": 2}, "contentChanges": [{"text": file.text}]}))
                    .await?;
            }
            if stopped(number) || !session.is_alive() {
                break;
            }
            settle_batch_refresh(session, number, &seq_before).await;

            let mut batch_entries = Map::new();
            for (uri, file) in &opened {
                if stopped(number) {
                    break;
                }
                index += 1;
                self.say(json!({"phase": "checking", "index": index, "total": total, "path": file.key}));
                let mut diags = session.published(uri);
                if diags.is_none() {
                    diags = pull(session, uri).await;
                }
                let Some(diags) = diags else {
                    // The check FAILED: what is known of the file stays, never a false
                    // "0 errors". Always emit a terminal "file" event so the UI never
                    // leaves this row stuck on "Checking…".
                    match cache.get(&file.key).filter(|entry| entry.is_object()) {
                        Some(entry) => {
                            results += 1;
                            self.say(json!({"phase": "file", "index": index, "total": total, "path": file.key, "file": diagnostics::result(&file.key, entry)}));
                        }
                        None => self.say(json!({"phase": "file", "index": index, "total": total, "path": file.key, "skipped": true})),
                    }
                    continue;
                };
                let mut found = items(&diags);
                let (mut errors, mut warnings) = counts(&found);
                // verse-lsp now and then reports what UEFN's compiler accepts; a second
                // pass on the same text (strictly incremented version 3) usually comes back clean.
                if (errors > 0 || warnings > 0) && session.is_alive() && !stopped(number) {
                    if let Ok(Some(again)) = refresh_one(session, number, uri, &file.text, 3).await {
                        if items(&again).is_empty() {
                            (found, errors, warnings) = (Vec::new(), 0, 0);
                        }
                    }
                }
                if errors == 0 {
                    // An empty read can be a false all-clear: a syntax error published
                    // for this same text during the scan stands.
                    let sticky = session.syntax_errors(uri);
                    if !sticky.is_empty() {
                        found = items(&sticky);
                        (errors, warnings) = counts(&found);
                    }
                }
                let result = json!({"path": file.key, "errors": errors, "warnings": warnings, "items": found});
                if let Some(print) = file.fingerprint {
                    batch_entries.insert(file.key.clone(), diagnostics::entry(print, &result));
                }
                results += 1;
                self.say(json!({"phase": "file", "index": index, "total": total, "path": file.key, "file": result}));
            }
            // Flush every checked file from this batch in one SQLite transaction (even on Stop).
            self.flush_batch(batch_entries).await;
        }
        Ok(results)
    }
}

/// Event-driven settle after `didOpen` for a batch: returns as soon as `wanted` documents
/// have published and stayed quiet for `OPEN_SETTLE_QUIET`, or at `OPEN_SETTLE_MAX`, or
/// immediately on stop/exit.
async fn settle_open(session: &Session, number: u64, wanted: usize) {
    let end = Instant::now() + OPEN_SETTLE_MAX;
    let mut last = session.published_count();
    let mut still = (last >= wanted).then(Instant::now);
    loop {
        if stopped(number) || !session.is_alive() {
            return;
        }
        let now = Instant::now();
        if now >= end {
            return;
        }
        let count = session.published_count();
        if count >= wanted && count == last {
            let since = *still.get_or_insert(now);
            let elapsed = now.saturating_duration_since(since);
            if elapsed >= OPEN_SETTLE_QUIET {
                return;
            }
            let wait = (OPEN_SETTLE_QUIET - elapsed).min(end.saturating_duration_since(now));
            session.wait_publish_change(wait).await;
        } else {
            still = (count >= wanted).then_some(now);
            last = count;
            let wait = end.saturating_duration_since(now).min(Duration::from_millis(80));
            session.wait_publish_change(wait).await;
        }
    }
}

/// Event-driven settle after batch `didChange(v2)`: returns immediately once every file in
/// `seq_before` has received a fresh publish (or after `BATCH_REFRESH_QUIET` of silence
/// following the last publish, capped at `BATCH_REFRESH_MAX`).
async fn settle_batch_refresh(session: &Session, number: u64, seq_before: &[(String, u64)]) {
    let end = Instant::now() + BATCH_REFRESH_MAX;
    let mut last_updated = 0usize;
    let mut quiet_since: Option<Instant> = None;
    loop {
        if stopped(number) || !session.is_alive() {
            return;
        }
        let now = Instant::now();
        if now >= end {
            return;
        }
        let updated = seq_before.iter().filter(|(uri, prev)| session.publish_seq(uri) > *prev).count();
        if updated >= seq_before.len() {
            return;
        }
        if updated != last_updated {
            last_updated = updated;
            quiet_since = Some(now);
        } else if let Some(since) = quiet_since {
            if now.saturating_duration_since(since) >= BATCH_REFRESH_QUIET {
                return;
            }
        }
        let remain = end.saturating_duration_since(now);
        let wait = match quiet_since {
            Some(since) => BATCH_REFRESH_QUIET.saturating_sub(now.saturating_duration_since(since)).min(remain),
            None => remain.min(Duration::from_millis(80)),
        };
        if wait.is_zero() {
            return;
        }
        session.wait_publish_change(wait).await;
    }
}

/// `_refresh_document_diagnostics`: change one document to the same text with a strictly
/// increasing `version` (e.g. 3 on a confirm retry) and wait event-driven for a fresh
/// publish up to `CONFIRM_SETTLE`.
async fn refresh_one(session: &Session, number: u64, uri: &str, text: &str, version: i64) -> Result<Option<Vec<Value>>, String> {
    let before = session.publish_seq(uri);
    session
        .notify("textDocument/didChange", json!({"textDocument": {"uri": uri, "version": version}, "contentChanges": [{"text": text}]}))
        .await?;
    let end = Instant::now() + CONFIRM_SETTLE;
    loop {
        if stopped(number) || !session.is_alive() {
            break;
        }
        if session.publish_seq(uri) > before {
            break;
        }
        let now = Instant::now();
        if now >= end {
            break;
        }
        session.wait_publish_change(end.saturating_duration_since(now)).await;
    }
    Ok(session.published(uri))
}

/// `_pull_file_diagnostics`: ask for a file's diagnostics; None when the check failed.
async fn pull(session: &Session, uri: &str) -> Option<Vec<Value>> {
    let pushed = session.diagnostics_for(uri);
    let Ok(answer) = session.request("textDocument/diagnostic", json!({"textDocument": {"uri": uri}}), PULL_LIMIT).await else {
        return Some(pushed).filter(|pushed| !pushed.is_empty());
    };
    let Some(reports) = answer.as_object().and_then(|answer| answer.get("items")).and_then(Value::as_array) else { return Some(pushed) };
    let mut flat = Vec::new();
    for report in reports.iter().filter(|report| report.is_object()) {
        match report.get("diagnostics").unwrap_or(report) {
            Value::Array(diags) => flat.extend(diags.iter().filter(|diag| diag.is_object()).cloned()),
            diag @ Value::Object(_) => flat.push(diag.clone()),
            _ => {}
        }
    }
    Some(if flat.is_empty() { pushed } else { flat })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_files_rows_are_its_errors_and_warnings_once_each_leftmost_first_by_line() {
        let at = |line: i64, character: i64| json!({"start": {"line": line, "character": character}});
        let diags = [
            json!({"range": at(4, 9), "message": "Unknown identifier `x`"}),
            json!({"range": at(4, 2), "message": "Unknown identifier `x`", "severity": 1}),
            json!({"range": at(0, 0), "message": "unused", "severity": 2}),
            json!({"range": at(0, 0), "message": "hint", "severity": 4}),
            json!({"range": at(1, 0), "message": "Invalid access of internal function (/Verse.org:)Await"}),
            json!({"message": "no place"}),
            json!("junk"),
        ];
        let rows = items(&diags);
        assert_eq!(rows, [
            json!({"line": 1, "column": 1, "message": "unused", "severity": "warning"}),
            json!({"line": 1, "column": 1, "message": "no place", "severity": "error"}),
            json!({"line": 5, "column": 3, "message": "Unknown identifier `x`", "severity": "error"}),
        ]);
        assert_eq!(counts(&rows), (2, 1));
    }

    #[test]
    fn scan_ids_go_up_and_a_stop_leaves_nothing_active() {
        let first = next_id();
        assert_eq!(next_id(), first + 1);
        assert!(!is_active("C:/Isle") && unhook().is_none() && stopped(7));
    }

    #[test]
    fn verse_paths_skips_external_actor_folders_and_plan_paths_sorts_newest_first() {
        let root = std::env::temp_dir().join(format!("ducky-scan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Content/Verse")).unwrap();
        fs::create_dir_all(root.join("Content/__ExternalActors__/Map/0")).unwrap();
        fs::create_dir_all(root.join("Content/__ExternalObjects__/Map")).unwrap();
        fs::create_dir_all(root.join("Content/.git")).unwrap();

        fs::write(root.join("Content/__ExternalActors__/Map/0/actor.verse"), "# skip\n").unwrap();
        fs::write(root.join("Content/__ExternalObjects__/Map/obj.verse"), "# skip\n").unwrap();
        fs::write(root.join("Content/.git/hook.verse"), "# skip\n").unwrap();

        let older = root.join("Content/Verse/a_older.verse");
        let newer = root.join("Content/Verse/z_newer.verse");
        fs::write(&older, "# older\n").unwrap();
        std::thread::sleep(Duration::from_millis(25));
        fs::write(&newer, "# newer\n").unwrap();

        let keys = all_keys(&root);
        assert_eq!(keys, vec!["content/verse/a_older.verse", "content/verse/z_newer.verse"]);

        let planned = plan_paths(&root, &Files::new(), true, None);
        assert_eq!(planned, vec!["content/verse/z_newer.verse", "content/verse/a_older.verse"]);

        let _ = fs::remove_dir_all(&root);
    }
}

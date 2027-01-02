//! The change journal (`backend/workspace/journal.py`): a per-run ledger of applied
//! project writes in ducky.db's ledger tables, with revert. Rows are keyed by the
//! project slug of the island root, the key Python's `_changesets_storage` gives, so
//! both backends read and write the same runs.
//!
//! Revert restores the recorded text through the write pipeline ([`Writer::apply_now`]),
//! so a revert is itself an attributed, journaled write (`source: "revert"`). Conflicts
//! are flagged, never denied: the lane policy is the only thing that refuses a write.
//!
//! Every method blocks (the store calls wait on `rt`): call them from a blocking thread.
//!
//! Editor entries (`uefn://…`, `blender://…`) undo through the writer's editor
//! ([`super::editor_revert`]); with the program closed nothing is reverted.
//!
//! A revert that touched `.verse` starts a Verse build, a redo builds before it re-creates
//! devices, and a deleted `.verse` file's device is dropped in UEFN
//! ([`crate::verse_editor::revert`]).
//!
//! ponytail: a redo of a fully reverted run with editor entries answers
//! [`EDITOR_ENTRIES`]. The events Python emits (changeset rows, files reverted, conflict
//! guards) stay Python's until the event push moves. `end_run`, retention and
//! `delete_entries` stay Python's: agent runs still start and end there.

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use tokio::runtime::Handle;

use super::paths::{content_hash, is_sandbox_path, normalize_rel, normcase, pyrepr, real_path};
use super::writer::{Change, Journal, Op, WriteRecord, Writer, SOURCE_AGENT, SOURCE_USER};
use crate::api::project_paths::{has_uefnproject, project_slug};
use crate::store::pyjson::{float, int, pystr, truthy};
use crate::store::{ledger, Store};

pub const SCHEMA_VERSION: i64 = 1;
pub const STATUS_RUNNING: &str = "running";
pub const STATUS_DONE: &str = "done";
pub const STATUS_ERROR: &str = "error";
pub const STATUS_CANCELLED: &str = "cancelled";
pub const STATUS_REVERTED: &str = "reverted";
pub const STATUS_PARTIALLY_REVERTED: &str = "partially_reverted";
pub const SOURCE_REVERT: &str = "revert";
pub const CONFLICT_STALE_BASE: &str = "stale_base";
pub const CONFLICT_CONCURRENT: &str = "concurrent_writer";
pub const EDITOR_ENTRIES: &str = "This run has editor changes: revert its revert run to put them back.";
pub const OUTSIDE_WRITER_REASON: &str =
    "Outside the folders Ducky may change in this project (an island: Content/ and .ducky/), so restore it by hand.";
pub const SANDBOX_COPY: &str = "Made in a sandbox copy, not in this project: there is nothing here to undo.";
const OK: &str = "ok";
const TEXT_OPS: [&str; 2] = ["write", "create"];
/// Exact-text edits apply to the file as it is on disk, so they merge: never a conflict.
const MERGING_TOOLS: [&str; 2] = ["workspace_edit_file", "workspace_multi_edit"];
/// Another chat's write counts as "right now" only this long.
const CONCURRENT_WINDOW_S: f64 = 600.0;
const WRITER_KEYS: [&str; 9] = ["source", "run_id", "conv_id", "profile_id", "ducky_name", "model", "group_id", "coding_agent", "tool"];

use crate::clock::now;

/// Python's `str(value or "")`.
fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

fn field(map: &Map<String, Value>, key: &str) -> String {
    map.get(key).map(s).unwrap_or_default()
}

/// An entry that changed a project file: `outcome` ok (not refused or failed), and not a
/// sandbox copy's write (listed with the project it copies, but nothing in it to undo).
fn applied(entry: &Value) -> bool {
    entry.get("outcome").is_none_or(|outcome| outcome == OK) && !truthy(&entry["sandbox"])
}

/// The folder name in a ledger key (`project_slug`: `<name>_<16 hex>`).
pub fn project_name(pid: &str) -> String {
    match pid.rsplit_once('_') {
        Some((name, digest)) if !name.is_empty() && digest.len() == 16 => name.to_string(),
        _ => pid.to_string(),
    }
}

/// A catalog row the list asks for: the chat's, the group's, archived or not.
fn wanted(meta: &Value, conv_id: &str, group_ids: &[String], archived: Option<bool>) -> bool {
    (conv_id.is_empty() || s(&meta["conv_id"]) == conv_id)
        && (group_ids.is_empty() || group_ids.contains(&s(&meta["group_id"])))
        && archived.is_none_or(|want| truthy(&meta["archived"]) == want)
}

fn entries(run: &Value) -> &[Value] {
    run["entries"].as_array().map(Vec::as_slice).unwrap_or_default()
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The ledger key of a project: the slug of its island root (`_changesets_storage`
/// climbs from `…/Content` to the folder holding the `.uefnproject`).
#[allow(clippy::disallowed_methods)]
pub fn project_id(root: &Path) -> String {
    let resolved = real_path(root);
    let island = resolved.ancestors().take(4).find(|cand| has_uefnproject(cand)).unwrap_or(&resolved);
    project_slug(&island.to_string_lossy())
}

/// `_file_revert_key`: one island file whether the ledger stored `Content/Verse/x` or `Verse/x`.
pub fn file_revert_key(path: &str) -> String {
    let p = normalize_rel(path);
    if !p.contains("://") && p.to_lowercase().starts_with("content/") {
        return p[8..].to_string();
    }
    p
}

/// `_path_aliases`: a file's names in the ledger, with and without `Content/`.
fn path_aliases(path: &str) -> Vec<String> {
    let p = normalize_rel(path);
    if p.is_empty() || p.contains("://") {
        return if p.is_empty() { Vec::new() } else { vec![p] };
    }
    let other = if p.to_lowercase().starts_with("content/") { p[8..].to_string() } else { format!("Content/{p}") };
    vec![p, other]
}

pub fn revert_key(entry: &Value) -> String {
    super::editor_revert::entry_revert_key(entry)
}

fn is_verse(path: &str) -> bool {
    path.to_lowercase().ends_with(".verse")
}

fn is_editor(entry: &Value) -> bool {
    entry["op"] == "editor" || s(&entry["path"]).contains("://")
}

/// `_disk_rel`: prefer the stored path, so Content-rooted and project-rooted writers both resolve.
fn disk_rel(newest: &Value, earliest: &Value, key: &str) -> String {
    let cands = [s(&newest["path"]), s(&earliest["path"])];
    if let Some(p) = cands.iter().find(|p| p.to_lowercase().starts_with("content/")) {
        return p.clone();
    }
    cands.into_iter().find(|p| !p.is_empty() && !p.contains("://")).unwrap_or_else(|| key.to_string())
}

fn same_path(a: &Path, b: &Path) -> bool {
    normcase(&real_path(a).to_string_lossy()) == normcase(&real_path(b).to_string_lossy())
}

/// `_disk_hash`: the hash of the text on disk, "" when there is no file.
#[allow(clippy::disallowed_methods)]
fn disk_hash(full: &Path) -> String {
    if !full.is_file() {
        return String::new();
    }
    std::fs::read(full).map(|bytes| content_hash(&String::from_utf8_lossy(&bytes))).unwrap_or_default()
}

/// `_slim_run`: what the list needs; `get_run` stays whole.
pub fn slim_run(run: &Value) -> Value {
    const DROP: [&str; 6] = ["abs_path", "trash_token", "before_entry_id", "after_entry_id", "before_hash", "after_hash"];
    let mut out: Map<String, Value> =
        run.as_object().into_iter().flatten().filter(|(k, _)| k.as_str() != "entries" && k.as_str() != "seen").map(|(k, v)| (k.clone(), v.clone())).collect();
    let slim = entries(run)
        .iter()
        .map(|entry| {
            let mut row: Map<String, Value> = entry
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, v)| !v.is_null() && !DROP.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if let Some(editor) = entry["editor"].as_object() {
                let mut slim: Map<String, Value> =
                    editor.iter().filter(|(k, _)| k.as_str() != "params" && k.as_str() != "inverse").map(|(k, v)| (k.clone(), v.clone())).collect();
                if let Some(params) = editor.get("params").and_then(Value::as_object) {
                    let kept: Map<String, Value> =
                        ["node_id", "status"].iter().filter_map(|k| params.get(*k).map(|v| (k.to_string(), v.clone()))).collect();
                    if !kept.is_empty() {
                        slim.insert("params".into(), Value::Object(kept));
                    }
                }
                row.insert("editor".into(), Value::Object(slim));
            }
            Value::Object(row)
        })
        .collect();
    out.insert("entries".into(), Value::Array(slim));
    Value::Object(out)
}

fn status_from_applied(run: &Value) -> &'static str {
    let done: Vec<&Value> = entries(run).iter().filter(|e| applied(e)).collect();
    let reverted = done.iter().filter(|e| truthy(&e["reverted"])).count();
    if reverted == 0 {
        STATUS_DONE
    } else if reverted == done.len() {
        STATUS_REVERTED
    } else {
        STATUS_PARTIALLY_REVERTED
    }
}

/// `_match_run`: one run, or a chat's and/or a group's (group ids already nested), or all.
fn match_run(run: &Value, conv_id: &str, group_ids: &[String], run_id: &str) -> bool {
    if !run_id.is_empty() {
        return s(&run["run_id"]) == run_id;
    }
    (conv_id.is_empty() || run["conv_id"] == conv_id) && (group_ids.is_empty() || run["group_id"].as_str().is_some_and(|g| group_ids.iter().any(|w| w == g)))
}

/// What a revert answers when it could not start.
fn failed(run_id: &str, error: String) -> Value {
    json!({"ok": false, "run_id": run_id, "revert_run_id": "", "reverted": [], "skipped_modified": [], "manual": [], "errors": [error]})
}

fn already(seq: i64) -> Value {
    json!({"ok": true, "reverted": [], "skipped_modified": [], "errors": [format!("seq {seq} already reverted")]})
}

pub struct Ledger {
    store: Store,
    rt: Handle,
    /// ponytail: one lock for every project's ledger (Python keeps one per project);
    /// split it when a `db_write` perf row shows two projects waiting on each other.
    lock: Mutex<()>,
    /// Reads seen by a run before its first write (no run document yet).
    pending_seen: Mutex<HashMap<String, Map<String, Value>>>,
}

impl Ledger {
    pub fn new(store: Store, rt: Handle) -> Arc<Ledger> {
        Arc::new(Ledger { store, rt, lock: Mutex::new(()), pending_seen: Mutex::new(HashMap::new()) })
    }

    fn wait<T>(&self, fut: impl Future<Output = crate::store::Result<T>>) -> Result<T, String> {
        self.rt.block_on(fut).map_err(|err| err.to_string())
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn load_run(&self, pid: &str, run_id: &str) -> Result<Option<Value>, String> {
        self.wait(ledger::run_get(&self.store, pid.into(), run_id.into()))
    }

    fn save_run(&self, pid: &str, run: &Value) -> Result<(), String> {
        self.wait(ledger::run_put(&self.store, pid.into(), run.clone()))
    }

    fn runs_docs(&self, pid: &str) -> Result<Vec<Value>, String> {
        self.wait(ledger::runs_docs(&self.store, pid.into()))
    }

    fn store_blob(&self, text: &str) -> Result<String, String> {
        self.wait(ledger::blob_put(&self.store, text.into(), Some(content_hash(text))))
    }

    fn read_blob(&self, digest: &Value) -> Option<String> {
        let digest = s(digest);
        if digest.is_empty() {
            return None;
        }
        self.wait(ledger::blob_get(&self.store, digest)).ok().flatten()
    }

    /// `human:%Y-%m-%d` on this PC's clock: every change the person makes in a day is one run.
    fn human_run_id(&self, at: f64) -> Result<String, String> {
        let day: String = self.wait(self.store.readers.read(move |conn| conn.query_row("SELECT date(?1, 'unixepoch', 'localtime')", [at], |r| r.get(0))))?;
        Ok(format!("human:{day}"))
    }

    // ------------------------------------------------------------------ recording

    fn new_run(run_id: &str, record: &WriteRecord, writer: &Map<String, Value>, at: f64) -> Value {
        let lane = record.ctx.as_ref().and_then(|ctx| ctx.lane.clone()).map(|lane| json!({"write_allowed": lane}));
        let source = Some(field(writer, "source")).filter(|s| !s.is_empty()).unwrap_or_else(|| SOURCE_AGENT.into());
        let human = source == SOURCE_USER;
        let ducky = Some(field(writer, "ducky_name")).filter(|s| !s.is_empty()).unwrap_or_else(|| if human { "You".into() } else { String::new() });
        json!({
            "schema_version": SCHEMA_VERSION,
            "run_id": run_id,
            "conv_id": field(writer, "conv_id"),
            "profile_id": field(writer, "profile_id"),
            "ducky_name": ducky,
            "model": field(writer, "model"),
            "coding_agent": field(writer, "coding_agent"),
            "group_id": field(writer, "group_id"),
            "leader_conv_id": record.ctx.as_ref().map(|ctx| ctx.leader_conv_id.clone()).unwrap_or_default(),
            "source": source,
            "lane": lane,
            "started": at,
            "ended": if human { json!(at) } else { Value::Null },
            "status": if human { STATUS_DONE } else { STATUS_RUNNING },
            "archived": false,
            "seen": {},
            "entries": [],
        })
    }

    fn make_entry(&self, run: &Value, record: &WriteRecord, conflict: &Value, at: f64) -> Result<Value, String> {
        let ok = record.outcome == OK;
        // A file over BLOB_MAX_FILE_BYTES keeps its hash and size only: revert says TOO_LARGE.
        let too_large = record.before.len() > BLOB_MAX_FILE_BYTES || record.after.len() > BLOB_MAX_FILE_BYTES;
        let before_blob = if record.before.is_empty() || too_large { None } else { Some(self.store_blob(&record.before)?) };
        let blob_op = TEXT_OPS.contains(&record.op.as_str()) || record.op == "editor";
        let after_blob = if ok && blob_op && !record.after.is_empty() && !too_large { Some(self.store_blob(&record.after)?) } else { None };
        let or_null = |text: String| if text.is_empty() { Value::Null } else { json!(text) };
        let mut entry = json!({
            "seq": entries(run).len() + 1,
            "ts": if record.ts != 0.0 { record.ts } else { at },
            "path": record.path,
            "abs_path": or_null(record.abs_path.to_string_lossy().into_owned()),
            "op": record.op,
            "from_path": or_null(record.from_path.clone()),
            "trash_token": or_null(record.trash_token.clone()),
            "tool": record.tool,
            "before_hash": record.before_hash,
            "after_hash": record.after_hash,
            "before_entry_id": null,
            "after_entry_id": null,
            "before_blob": before_blob,
            "after_blob": after_blob,
            "lines_added": record.lines_added,
            "lines_removed": record.lines_removed,
            "in_lane": record.in_lane(),
            "conflict": conflict,
            "reverted": false,
            "reverted_by_run": null,
            "outcome": record.outcome,
            "reason": or_null(record.reason.clone()),
            "editor": record.editor,
        });
        if too_large {
            entry["too_large"] = json!({"before_size": record.before.len(), "after_size": record.after.len()});
        }
        Ok(entry)
    }

    fn detect_conflict(&self, pid: &str, index: &Map<String, Value>, run: &Value, record: &WriteRecord, at: f64) -> Result<Value, String> {
        // A change the disk watcher saw (tool "external") never accuses anyone.
        if !TEXT_OPS.contains(&record.op.as_str()) || record.outcome != OK || MERGING_TOOLS.contains(&record.tool.as_str()) || record.tool == "external" {
            return Ok(Value::Null);
        }
        let Some(prev) = index.get(&record.path).filter(|prev| prev.is_object() && !truthy(&prev["deleted"])) else { return Ok(Value::Null) };
        let prev_run = s(&prev["run_id"]);
        if prev_run == s(&run["run_id"]) {
            return Ok(Value::Null);
        }
        let other_ducky = Some(s(&prev["ducky_name"])).filter(|d| !d.is_empty()).unwrap_or_else(|| if prev_run.is_empty() { "You".into() } else { String::new() });
        let conflict = |kind: &str, expected: &Value| {
            json!({"kind": kind, "expected_hash": expected, "found_hash": record.before_hash, "other_run_id": prev_run, "other_conv_id": s(&prev["conv_id"]), "other_ducky": other_ducky})
        };
        let base = run["seen"].get(&record.path).and_then(|seen| seen.get("hash")).filter(|hash| !hash.is_null());
        if let Some(base) = base {
            if base != &json!(record.before_hash) {
                return Ok(conflict(CONFLICT_STALE_BASE, base));
            }
        }
        // A resumed turn has a new run id but is the same chat: only another chat is concurrent.
        let conv_id = s(&run["conv_id"]);
        if !conv_id.is_empty() && conv_id == s(&prev["conv_id"]) {
            return Ok(Value::Null);
        }
        // This chat read the version it overwrote: nothing of theirs was lost.
        if base.is_some() || at - float(&prev["ts"]).unwrap_or(0.0) > CONCURRENT_WINDOW_S {
            return Ok(Value::Null);
        }
        if !prev_run.is_empty() && self.load_run(pid, &prev_run)?.is_some_and(|other| other["status"] == STATUS_RUNNING) {
            return Ok(conflict(CONFLICT_CONCURRENT, &json!("")));
        }
        Ok(Value::Null)
    }

    fn conflict_warning(record: &WriteRecord, conflict: &Value) -> String {
        if conflict.is_null() {
            return String::new();
        }
        let who = [s(&conflict["other_ducky"]), s(&conflict["other_conv_id"])].into_iter().find(|w| !w.is_empty()).unwrap_or_else(|| "another run".into());
        let name = basename(&record.path);
        if conflict["kind"] == CONFLICT_STALE_BASE {
            format!("{name} was changed by {who} after you read it; your write replaced their version. Re-read it before compiling.")
        } else {
            format!("{name} is also being edited by {who} right now; coordinate before compiling.")
        }
    }

    fn apply_index(index: &mut Map<String, Value>, record: &WriteRecord, run_id: &str, writer: &Map<String, Value>, at: f64) {
        // Blocked and failed attempts wrote nothing.
        if record.outcome != OK {
            return;
        }
        let mut stamp = json!({
            "hash": record.after_hash,
            "run_id": run_id,
            "conv_id": field(writer, "conv_id"),
            "ducky_name": field(writer, "ducky_name"),
            "ts": if record.ts != 0.0 { record.ts } else { at },
            "source": field(writer, "source"),
        });
        if record.op == "delete" {
            stamp["hash"] = json!("");
            stamp["deleted"] = json!(true);
        } else if (record.op == "rename" || record.op == "move") && !record.from_path.is_empty() {
            index.remove(&record.from_path);
        }
        index.insert(record.path.clone(), stamp);
    }

    /// A chat's first write in a project: name the other chats changing it right now.
    fn others_here_warning(&self, pid: &str, conv_id: &str, run_id: &str) -> String {
        // Awareness is a courtesy: a failed query never fails a write.
        let rows = self.wait(ledger::active_work(&self.store, now() - CONCURRENT_WINDOW_S, 20)).unwrap_or_default();
        let others: Vec<&Value> =
            rows.iter().filter(|r| (conv_id.is_empty() || r["conv_id"] != conv_id) && r["project_id"] == pid && r["run_id"] != run_id).collect();
        if others.is_empty() {
            return String::new();
        }
        let parts: Vec<String> = others
            .iter()
            .take(3)
            .map(|r| {
                let files: Vec<String> = r["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(4)
                    .map(|f| {
                        let f = pystr(f);
                        Some(basename(f.trim_end_matches('/')).to_string()).filter(|b| !b.is_empty()).unwrap_or(f)
                    })
                    .collect();
                let name = Some(s(&r["ducky_name"])).filter(|n| !n.is_empty()).unwrap_or_else(|| "another chat".into());
                let chat: String = pystr(&r["conv_id"]).chars().take(8).collect();
                format!("{name} (chat {chat}) on {}", files.join(", "))
            })
            .collect();
        let more = if others.len() > 3 { format!(" and {} more", others.len() - 3) } else { String::new() };
        format!(
            "Heads-up, also changing this project right now: {}{more}. Don't redo or overwrite their work: ducky_agent_list shows what each chat is on; ask them with ducky_agent_send if you need the same files.",
            parts.join("; ")
        )
    }

    // ------------------------------------------------------- what the watcher asks

    /// `remember_blob`: keep a text so a later change can show what it replaced.
    pub fn remember_blob(&self, text: &str) -> Result<String, String> {
        self.store_blob(text)
    }

    pub fn blob(&self, digest: &str) -> Option<String> {
        self.read_blob(&json!(digest))
    }

    /// `index_stamp`: the last writer of a path, under either of its names.
    pub fn index_stamp(&self, path: &str, root: &Path) -> Result<Option<Value>, String> {
        let index = self.wait(ledger::index_get(&self.store, project_id(root)))?;
        Ok(path_aliases(path).iter().find_map(|key| index.get(key).filter(|stamp| stamp.is_object()).cloned()))
    }

    /// `recent_after_hash`: an entry of the last `window_s` already left this text.
    pub fn recent_after_hash(&self, path: &str, digest: &str, root: &Path, window_s: f64) -> Result<bool, String> {
        if digest.is_empty() {
            return Ok(false);
        }
        let mut aliases = path_aliases(path);
        aliases.sort();
        let hit = self.wait(ledger::latest_entry_for_path(&self.store, project_id(root), aliases, now() - window_s))?;
        Ok(hit.is_some_and(|entry| s(&entry["after_hash"]) == digest))
    }

    /// The watcher's own index: island-relative path -> hash.
    pub fn watch_get(&self, root: &Path) -> Result<Map<String, Value>, String> {
        self.wait(ledger::watch_get(&self.store, project_id(root)))
    }

    pub fn watch_replace(&self, root: &Path, seen: Map<String, Value>) -> Result<(), String> {
        self.wait(ledger::watch_replace(&self.store, project_id(root), seen))
    }

    // -------------------------------------------------------------------- reading

    /// Newest runs first; `slim` drops what only the detail view and revert read.
    pub fn list_runs(&self, root: &Path, conv_id: &str, group_ids: &[String], limit: usize, archived: Option<bool>, slim: bool) -> Result<Vec<Value>, String> {
        let pid = project_id(root);
        let _held = self.guard();
        let catalog = self.wait(ledger::catalog(&self.store, pid.clone()))?;
        let mut ranked: Vec<(f64, &String)> = catalog
            .iter()
            .filter(|(_, meta)| wanted(meta, conv_id, group_ids, archived))
            .map(|(rid, meta)| (float(&meta["started"]).unwrap_or(0.0), rid))
            .collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut runs = Vec::new();
        for (_, rid) in ranked.into_iter().take(limit.max(1)) {
            if let Some(run) = self.load_run(&pid, rid)?.filter(Value::is_object) {
                runs.push(if slim { slim_run(&run) } else { run });
            }
        }
        Ok(runs)
    }

    /// The open project's ledger key first, then every other project's.
    fn project_keys(&self, root: &Path) -> Result<Vec<String>, String> {
        let own = project_id(root);
        let mut others: Vec<String> = self.wait(ledger::project_ids(&self.store))?.into_iter().filter(|pid| *pid != own).collect();
        others.sort();
        Ok(std::iter::once(own).chain(others).collect())
    }

    /// [`Self::list_runs`] (slim) over every project's ledger, newest first, each run with
    /// `project_id`, `project_name` and `open_project`: only the open project's revert.
    pub fn list_all_runs(&self, root: &Path, conv_id: &str, group_ids: &[String], limit: usize, archived: Option<bool>) -> Result<Vec<Value>, String> {
        let keys = self.project_keys(root)?;
        let _held = self.guard();
        let mut ranked: Vec<(f64, usize, String)> = Vec::new();
        for (at, pid) in keys.iter().enumerate() {
            for (rid, meta) in self.wait(ledger::catalog(&self.store, pid.clone()))? {
                if wanted(&meta, conv_id, group_ids, archived) {
                    ranked.push((float(&meta["started"]).unwrap_or(0.0), at, rid));
                }
            }
        }
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut runs = Vec::new();
        for (_, at, rid) in ranked.into_iter().take(limit.max(1)) {
            if let Some(run) = self.load_run(&keys[at], &rid)?.filter(Value::is_object) {
                let mut run = slim_run(&run);
                run["project_id"] = json!(keys[at]);
                run["project_name"] = json!(project_name(&keys[at]));
                run["open_project"] = json!(at == 0);
                runs.push(run);
            }
        }
        Ok(runs)
    }

    /// The ledger key of the project a run is in, and the run: the open project first.
    fn locate(&self, root: &Path, run_id: &str) -> Result<Option<(String, Value)>, String> {
        let _held = self.guard();
        for pid in self.project_keys(root)? {
            if let Some(run) = self.load_run(&pid, run_id)? {
                return Ok(Some((pid, run)));
            }
        }
        Ok(None)
    }

    /// A run of any project, for reading. Revert takes [`Self::get_run`], which never
    /// leaves the open project: the writer only reaches the open project's files.
    pub fn find_run(&self, root: &Path, run_id: &str) -> Result<Value, String> {
        let (_, mut run) = self.locate(root, run_id)?.ok_or_else(|| format!("Changeset run not found: {run_id}"))?;
        self.hydrate_editor_params(&mut run);
        Ok(run)
    }

    pub fn get_run(&self, root: &Path, run_id: &str) -> Result<Value, String> {
        let pid = project_id(root);
        let mut run = {
            let _held = self.guard();
            self.load_run(&pid, run_id)?
        }
        .ok_or_else(|| format!("Changeset run not found: {run_id}"))?;
        self.hydrate_editor_params(&mut run);
        Ok(run)
    }

    /// `_hydrate_editor_params`: old wire rows keep their params in the after-blob.
    fn hydrate_editor_params(&self, run: &mut Value) {
        for entry in run["entries"].as_array_mut().into_iter().flatten() {
            if !entry["editor"].is_object() || truthy(&entry["editor"]["params"]) {
                continue;
            }
            let params = self.read_blob(&entry["after_blob"]).and_then(|raw| serde_json::from_str::<Value>(&raw).ok()).map(|data| data["params"].clone());
            if let Some(params) = params.filter(|p| p.as_object().is_some_and(|p| !p.is_empty())) {
                entry["editor"]["params"] = params;
            }
        }
    }

    fn entry(run: &Value, seq: i64) -> Result<Value, String> {
        entries(run).iter().find(|e| int(&e["seq"]) == seq).cloned().ok_or_else(|| format!("Changeset entry not found: seq {seq}"))
    }

    /// `{path, before, after}` of one entry (null when not captured).
    pub fn entry_contents(&self, root: &Path, run_id: &str, seq: i64) -> Result<Value, String> {
        let entry = Self::entry(&self.find_run(root, run_id)?, seq)?;
        Ok(json!({"path": entry["path"], "before": self.read_blob(&entry["before_blob"]), "after": self.read_blob(&entry["after_blob"])}))
    }

    // --------------------------------------------------------------------- revert

    fn require_revertable(run: &Value) -> Result<(), String> {
        if truthy(&run["archived"]) {
            return Err(format!(
                "Run {} is archived; revert is locked. Unarchive it first, or read it with changeset_list / changeset_export / changeset_contents.",
                pyrepr(&s(&run["run_id"]))
            ));
        }
        Ok(())
    }

    /// The compensating run's writer: the person, credited to the chat whose work it undoes.
    fn revert_meta(run: &Value, actor: &Map<String, Value>, revert_run_id: &str) -> Map<String, Value> {
        let mut meta: Map<String, Value> = WRITER_KEYS.iter().map(|k| (k.to_string(), json!(""))).collect();
        meta.insert("source".into(), json!(SOURCE_USER));
        meta.insert("tool".into(), json!("changeset_revert"));
        meta.extend(actor.clone());
        meta.insert("source".into(), json!(SOURCE_REVERT));
        meta.insert("run_id".into(), json!(revert_run_id));
        meta.insert("tool".into(), json!("changeset_revert"));
        for key in ["conv_id", "group_id", "profile_id"] {
            let value = Some(field(&meta, key)).filter(|v| !v.is_empty()).unwrap_or_else(|| s(&run[key]));
            meta.insert(key.into(), json!(value));
        }
        let name = Some(field(&meta, "ducky_name")).filter(|v| !v.is_empty()).unwrap_or_else(|| "Revert".into());
        meta.insert("ducky_name".into(), json!(name));
        meta
    }

    /// Undo every entry of a run, newest first, one restore per path. A run whose every
    /// change is already undone is put back (redo). `program` ("" = all) undoes only
    /// that program's entries.
    pub fn revert_run(&self, writer: &Writer, root: &Path, run_id: &str, force: bool, actor: &Map<String, Value>, program: &str) -> Result<Value, String> {
        let run = self.get_run(root, run_id)?;
        Self::require_revertable(&run)?;
        let mut open: Vec<Value> = entries(&run).iter().filter(|e| !truthy(&e["reverted"]) && applied(e)).cloned().collect();
        let program = program.trim().to_lowercase();
        if !program.is_empty() {
            open.retain(|e| super::editor_revert::program_of_entry(e).to_lowercase() == program);
            return self.revert_entries(writer, root, &run, open, force, actor, false);
        }
        if open.is_empty() && s(&run["source"]) != SOURCE_REVERT {
            let done: Vec<&Value> = entries(&run).iter().filter(|e| applied(e)).collect();
            if !done.is_empty() && done.iter().all(|e| truthy(&e["reverted"])) {
                return self.replay_run(writer, root, &run, actor);
            }
        }
        self.revert_entries(writer, root, &run, open, force, actor, false)
    }

    /// Undo one file of a run: every not-yet-reverted entry of `seq`'s path, or with
    /// `step` that write only (a later unreverted write of the path blocks it).
    #[allow(clippy::too_many_arguments)]
    pub fn revert_entry(&self, writer: &Writer, root: &Path, run_id: &str, seq: i64, force: bool, actor: &Map<String, Value>, step: bool) -> Result<Value, String> {
        let run = self.get_run(root, run_id)?;
        Self::require_revertable(&run)?;
        let entry = Self::entry(&run, seq)?;
        if truthy(&entry["sandbox"]) {
            return Ok(failed(run_id, SANDBOX_COPY.into()));
        }
        if step {
            if truthy(&entry["reverted"]) {
                return Ok(already(seq));
            }
            return self.revert_entries(writer, root, &run, vec![entry], force, actor, true);
        }
        let key = revert_key(&entry);
        let same: Vec<Value> = entries(&run).iter().filter(|e| revert_key(e) == key && !truthy(&e["reverted"])).cloned().collect();
        if same.is_empty() {
            return Ok(already(seq));
        }
        self.revert_entries(writer, root, &run, same, force, actor, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn revert_entries(&self, writer: &Writer, root: &Path, run: &Value, picked: Vec<Value>, force: bool, actor: &Map<String, Value>, step: bool) -> Result<Value, String> {
        let run_id = s(&run["run_id"]);
        // A sandbox copy's write: nothing in the project to undo (a file's other writes are).
        let picked: Vec<Value> = picked.into_iter().filter(|e| !truthy(&e["sandbox"])).collect();
        // `ensure_programs_ready`: every program must be up before anything is undone.
        for program in super::editor_revert::programs_of(&picked) {
            let reason = match writer.editor.as_deref() {
                Some(editor) => editor.offline_reason(&program),
                None if program == "uefn" => super::editor::UEFN_CLOSED.into(),
                None => format!("open/enable the plugin for {program}"),
            };
            if !reason.is_empty() {
                return Ok(failed(&run_id, reason));
            }
        }
        let pid = project_id(root);
        if project_id(&writer.root) != pid {
            return Ok(failed(&run_id, format!("writer root {} is not this project {}", writer.root.display(), root.display())));
        }
        let revert_run_id = format!("revert:{}", crate::api::uuid4().replace('-', ""));
        let meta = Self::revert_meta(run, actor, &revert_run_id);
        let (mut reverted, mut skipped, mut errors, mut touched, mut manual, mut blocked_by) = (Vec::new(), Vec::new(), Vec::new(), Vec::<String>::new(), Vec::new(), Vec::new());
        // Newest first; one restore per path, to the state before its earliest entry.
        let mut sorted = picked;
        sorted.sort_by_key(|e| std::cmp::Reverse(int(&e["seq"])));
        let mut by_path: Vec<(String, Vec<Value>)> = Vec::new();
        for entry in sorted {
            let key = revert_key(&entry);
            match by_path.iter_mut().find(|(k, _)| *k == key) {
                Some((_, group)) => group.push(entry),
                None => by_path.push((key, vec![entry])),
            }
        }
        if s(&run["source"]) == SOURCE_REVERT {
            // A redo puts files back first, then what was created, then the rest.
            by_path.sort_by_key(|(_, g)| if !is_editor(&g[0]) { 0 } else if super::editor_revert::is_creation(&g[g.len() - 1]) { 1 } else { 2 });
        }
        let (redo, mut built) = (s(&run["source"]) == SOURCE_REVERT, false);
        let mut remap = HashMap::new();
        for (key, group) in &by_path {
            let (newest, earliest) = (&group[0], &group[group.len() - 1]);
            let mut blocker = self.later_other_writer(&pid, key, run, earliest)?;
            if blocker.is_none() && step {
                blocker = Self::later_step_in_run(run, earliest);
            }
            if let Some(blocker) = blocker {
                blocked_by.push(blocker);
                continue;
            }
            if is_editor(earliest) {
                let name = Some(s(&newest["path"])).filter(|p| !p.is_empty()).unwrap_or_else(|| key.clone());
                // A redo re-creates devices whose class a restored file defines: build first.
                if redo && !built && super::editor_revert::is_creation(earliest) && touched.iter().any(|p| is_verse(p)) {
                    built = true;
                    if let Err(err) = self.build_verse(writer) {
                        errors.push(format!("{name}: {err}"));
                        continue;
                    }
                }
                let Some(editor) = writer.editor.as_deref() else {
                    errors.push(format!("{name}: {}", super::editor::UEFN_CLOSED));
                    break;
                };
                match super::editor_revert::revert_editor(editor, earliest, &mut remap) {
                    Ok("manual") => manual.push(super::editor_revert::manual_row(&name, newest, earliest)),
                    Ok(_) => {
                        reverted.extend(group.iter().map(|e| int(&e["seq"])));
                        touched.push(key.to_string());
                    }
                    Err(crate::bridge::listener::BridgeError::Offline(why)) => {
                        errors.push(format!("{name}: {why}"));
                        break;
                    }
                    Err(err) => errors.push(format!("{name}: {}", err.message())),
                }
                continue;
            }
            match self.revert_path(writer, key, newest, earliest, force, &meta) {
                Err(err) => errors.push(format!("{key}: {err}")),
                Ok("skipped") => skipped.push(json!({"seq": int(&newest["seq"]), "path": Some(s(&newest["path"])).filter(|p| !p.is_empty()).unwrap_or_else(|| key.clone())})),
                Ok("outside") => {
                    let name = Some(s(&newest["path"])).filter(|p| !p.is_empty()).unwrap_or_else(|| key.clone());
                    let target = Some(s(&newest["abs_path"])).filter(|p| !p.is_empty()).unwrap_or_else(|| name.clone());
                    manual.push(json!({"seq": int(&newest["seq"]), "path": name, "command": s(&newest["tool"]), "label": name, "target": target, "reason": OUTSIDE_WRITER_REASON, "summary": ""}));
                }
                Ok(_) => {
                    let rel = disk_rel(newest, earliest, key);
                    // Disk must match the restore: a journal flag is not enough.
                    if let Err(err) = Self::confirm_file_restored(writer, &rel, earliest) {
                        errors.push(format!("{key}: {err}"));
                        continue;
                    }
                    reverted.extend(group.iter().map(|e| int(&e["seq"])));
                    self.drop_deleted_verse(writer, &rel, newest);
                    touched.push(rel);
                }
            }
        }
        if touched.iter().any(|p| is_verse(p)) {
            if let Some(api) = &writer.app {
                let _inside = self.rt.enter();
                crate::verse_editor::revert::kick_verse_compile(api);
            }
        }
        if !reverted.is_empty() {
            let _held = self.guard();
            let mut fresh = self.load_run(&pid, &run_id)?.unwrap_or_else(|| run.clone());
            for entry in fresh["entries"].as_array_mut().into_iter().flatten() {
                if reverted.contains(&int(&entry["seq"])) {
                    entry["reverted"] = json!(true);
                    entry["reverted_by_run"] = json!(revert_run_id);
                }
            }
            let remaining = entries(&fresh).iter().any(|e| !truthy(&e["reverted"]) && applied(e));
            fresh["status"] = json!(if remaining { STATUS_PARTIALLY_REVERTED } else { STATUS_REVERTED });
            self.save_run(&pid, &fresh)?;
            if let Some(mut doc) = self.load_run(&pid, &revert_run_id)? {
                doc["reverts_run_id"] = json!(run_id);
                self.save_run(&pid, &doc)?;
            }
            if s(&fresh["source"]) == SOURCE_REVERT {
                self.restore_after_redo(&pid, &run_id, &s(&fresh["reverts_run_id"]), &touched)?;
            }
        }
        reverted.sort_unstable();
        Ok(json!({
            "ok": errors.is_empty() && skipped.is_empty() && blocked_by.is_empty(),
            "run_id": run_id,
            "revert_run_id": if reverted.is_empty() { String::new() } else { revert_run_id },
            "reverted": reverted,
            "skipped_modified": skipped,
            "manual": manual,
            "blocked_by": blocked_by,
            "errors": errors,
        }))
    }

    /// One path back to its state before `earliest`: reverted | skipped (changed since,
    /// no force) | outside (another writer's file).
    fn revert_path(&self, writer: &Writer, key: &str, newest: &Value, earliest: &Value, force: bool, meta: &Map<String, Value>) -> Result<&'static str, String> {
        let path = disk_rel(newest, earliest, key);
        let recorded = s(&newest["abs_path"]);
        let full = match writer.resolve(&path) {
            Ok((_, full, _)) => full,
            Err(_) if !recorded.is_empty() => return Ok("outside"),
            Err(err) => return Err(err),
        };
        if !recorded.is_empty() && !same_path(Path::new(&recorded), &full) {
            // An outside agent wrote it: this writer would restore a different file.
            return Ok("outside");
        }
        let op_new = s(&newest["op"]);
        if TEXT_OPS.contains(&op_new.as_str()) || op_new == "delete" {
            let expected = if op_new == "delete" { String::new() } else { s(&newest["after_hash"]) };
            if disk_hash(&full) != expected && !force {
                return Ok("skipped");
            }
        }
        let change = |op: Op, path: &str| Change { op, path: path.to_string(), tool: "changeset_revert".into(), ctx: None, writer: meta.clone() };
        let apply = |c: Change| writer.apply_now(c).map(|_| "reverted").map_err(|err| err.to_string());
        let unlink = || {
            if !full.is_file() {
                return Ok("skipped");
            }
            apply(change(Op::Delete { to_trash: None, trash_token: String::new() }, &path))?;
            Writer::prune_empty_parents(&full, &writer.root);
            Ok("reverted")
        };
        let op_old = s(&earliest["op"]);
        if truthy(&earliest["too_large"]) && matches!(op_old.as_str(), "write" | "create" | "delete") && truthy(&earliest["before_hash"]) {
            return Err(TOO_LARGE.into());
        }
        match op_old.as_str() {
            // The file did not exist before this run touched it.
            "write" | "create" if !truthy(&earliest["before_hash"]) => unlink(),
            "write" | "create" => {
                // An empty file has a hash but no blob. Any other missing blob (a file over the
                // writer's read cap) is never restored as "": that would empty the person's file.
                let empty = earliest["before_hash"] == content_hash("").as_str();
                let before = self.read_blob(&earliest["before_blob"]).or_else(|| empty.then(String::new)).ok_or(TOO_LARGE)?;
                apply(change(Op::Write { content: before, expected_hash: None }, &path))
            }
            "delete" => {
                let empty = earliest["before_hash"] == content_hash("").as_str();
                let before = self.read_blob(&earliest["before_blob"]).or_else(|| empty.then(String::new));
                let before = before.ok_or("deleted content was not captured (binary or folder)")?;
                apply(change(Op::Create { content: before }, &path))
            }
            "rename" | "move" => {
                let src = s(&earliest["from_path"]);
                if src.is_empty() {
                    return Err("no source recorded for the rename/move".into());
                }
                apply(change(Op::Move { from: path.clone() }, &src))
            }
            "copy" | "import" | "restore" if full.is_dir() => Err("folder operations are not auto-reverted".into()),
            "copy" | "import" | "restore" => unlink(),
            other => Err(format!("unknown op {}", pyrepr(other))),
        }
    }

    /// `_compile_verse_now`: the build a redo waits for.
    fn build_verse(&self, writer: &Writer) -> Result<(), String> {
        let api = writer.app.as_ref().ok_or("Verse Workflow Server not connected")?;
        self.rt.block_on(crate::verse_editor::revert::compile_verse_now(api)).map(drop)
    }

    /// A revert that deleted a `.verse` file drops the class and device UEFN built from it.
    fn drop_deleted_verse(&self, writer: &Writer, rel: &str, newest: &Value) {
        let Some(editor) = writer.editor.as_deref() else { return };
        if !is_verse(rel) || writer.resolve(rel).is_ok_and(|(_, full, _)| full.exists()) {
            return;
        }
        let source = self.read_blob(&newest["after_blob"]).unwrap_or_default();
        crate::verse_editor::revert::revert_uefn_for_deleted_verse(editor, rel, &source, &writer.root);
    }

    fn confirm_file_restored(writer: &Writer, path: &str, earliest: &Value) -> Result<(), String> {
        let full = writer.resolve(path)?.1;
        let op = s(&earliest["op"]);
        if TEXT_OPS.contains(&op.as_str()) && !truthy(&earliest["before_hash"]) {
            return if full.is_file() { Err("is still on disk".into()) } else { Ok(()) };
        }
        if matches!(op.as_str(), "copy" | "import" | "restore") {
            return if full.is_file() || full.is_dir() { Err("is still on disk".into()) } else { Ok(()) };
        }
        if op == "rename" || op == "move" {
            let src = s(&earliest["from_path"]);
            if full.is_file() {
                return Err("is still at the new location".into());
            }
            if !src.is_empty() && !writer.resolve(&src)?.1.is_file() {
                return Err(format!("{src} did not come back"));
            }
            return Ok(());
        }
        if disk_hash(&full) != s(&earliest["before_hash"]) {
            return Err("did not restore".into());
        }
        Ok(())
    }

    /// A later unreverted write of `key` from another chat, if any. Reverts and the
    /// person's own edits are not another chat.
    fn later_other_writer(&self, pid: &str, key: &str, run: &Value, earliest: &Value) -> Result<Option<Value>, String> {
        let (my_conv, my_run) = (s(&run["conv_id"]), s(&run["run_id"]));
        let (my_ts, my_started) = (float(&earliest["ts"]).unwrap_or(0.0), float(&run["started"]).unwrap_or(0.0));
        let mut best: Option<(f64, Value)> = None;
        for other in self.runs_docs(pid)? {
            let source = s(&other["source"]);
            if s(&other["run_id"]) == my_run || source == SOURCE_REVERT || source == SOURCE_USER || s(&other["conv_id"]) == my_conv {
                continue;
            }
            let other_started = float(&other["started"]).unwrap_or(0.0);
            for entry in entries(&other) {
                if revert_key(entry) != key || truthy(&entry["reverted"]) || !applied(entry) {
                    continue;
                }
                let ts = float(&entry["ts"]).unwrap_or(0.0);
                if ts < my_ts || (ts == my_ts && other_started <= my_started) {
                    continue;
                }
                if best.as_ref().is_none_or(|(at, _)| ts > *at) {
                    let row = json!({
                        "other_conv_id": s(&other["conv_id"]), "other_ducky": s(&other["ducky_name"]), "other_run_id": s(&other["run_id"]),
                        "other_seq": int(&entry["seq"]), "path": key,
                    });
                    best = Some((ts, row));
                }
            }
        }
        Ok(best.map(|(_, row)| row))
    }

    /// The newest unreverted later write of the same path in this run: a step revert
    /// walks newest to oldest.
    fn later_step_in_run(run: &Value, entry: &Value) -> Option<Value> {
        let (key, seq) = (revert_key(entry), int(&entry["seq"]));
        let later = entries(run)
            .iter()
            .filter(|o| int(&o["seq"]) > seq && revert_key(o) == key && !truthy(&o["reverted"]) && applied(o))
            .map(|o| int(&o["seq"]))
            .max()?;
        Some(json!({
            "other_conv_id": s(&run["conv_id"]), "other_ducky": s(&run["ducky_name"]), "other_run_id": s(&run["run_id"]),
            "other_seq": later, "path": key, "same_run": true,
        }))
    }

    /// Reverting a revert puts the original work back: clear its reverted flags.
    fn restore_after_redo(&self, pid: &str, revert_run_id: &str, hint_id: &str, touched: &[String]) -> Result<(), String> {
        let mut targets: Vec<Value> = Vec::new();
        if !hint_id.is_empty() {
            targets.extend(self.load_run(pid, hint_id)?);
        }
        if targets.is_empty() {
            targets = self
                .runs_docs(pid)?
                .into_iter()
                .filter(|other| s(&other["run_id"]) != revert_run_id && entries(other).iter().any(|e| e["reverted_by_run"] == revert_run_id))
                .collect();
        }
        let slots: Vec<String> = touched.iter().cloned().chain(touched.iter().map(|p| file_revert_key(p))).collect();
        for mut orig in targets {
            let mut changed = false;
            for entry in orig["entries"].as_array_mut().into_iter().flatten() {
                if entry["reverted_by_run"] == revert_run_id && (slots.contains(&s(&entry["path"])) || slots.contains(&revert_key(entry))) {
                    entry["reverted"] = json!(false);
                    entry["reverted_by_run"] = Value::Null;
                    changed = true;
                }
            }
            if changed {
                orig["status"] = json!(status_from_applied(&orig));
                self.save_run(pid, &orig)?;
            }
        }
        Ok(())
    }

    /// Put a fully reverted run back when its compensating run is gone or empty.
    fn replay_run(&self, writer: &Writer, root: &Path, run: &Value, actor: &Map<String, Value>) -> Result<Value, String> {
        let mut pending: Vec<Value> = entries(run).iter().filter(|e| applied(e) && truthy(&e["reverted"])).cloned().collect();
        if pending.iter().any(is_editor) {
            return Err(EDITOR_ENTRIES.into());
        }
        let (run_id, pid) = (s(&run["run_id"]), project_id(root));
        let revert_run_id = format!("revert:{}", crate::api::uuid4().replace('-', ""));
        let meta = Self::revert_meta(run, actor, &revert_run_id);
        pending.sort_by_key(|e| (if TEXT_OPS.contains(&s(&e["op"]).as_str()) { 0 } else { 2 }, int(&e["seq"])));
        let (mut replayed, mut errors) = (Vec::new(), Vec::new());
        for entry in &pending {
            let path = s(&entry["path"]);
            let op = s(&entry["op"]);
            let done = if TEXT_OPS.contains(&op.as_str()) {
                self.read_blob(&entry["after_blob"]).ok_or_else(|| "content was not captured".to_string()).and_then(|after| {
                    let change = Change { op: Op::Write { content: after, expected_hash: None }, path: path.clone(), tool: "changeset_revert".into(), ctx: None, writer: meta.clone() };
                    writer.apply_now(change).map_err(|err| err.to_string())
                })
            } else {
                Err(format!("cannot replay {}", pyrepr(&op)))
            };
            match done {
                Ok(_) => replayed.push(int(&entry["seq"])),
                Err(err) => errors.push(format!("{path}: {err}")),
            }
        }
        if !replayed.is_empty() {
            let _held = self.guard();
            let mut fresh = self.load_run(&pid, &run_id)?.unwrap_or_else(|| run.clone());
            for entry in fresh["entries"].as_array_mut().into_iter().flatten() {
                if replayed.contains(&int(&entry["seq"])) {
                    entry["reverted"] = json!(false);
                    entry["reverted_by_run"] = Value::Null;
                }
            }
            fresh["status"] = json!(status_from_applied(&fresh));
            self.save_run(&pid, &fresh)?;
            if let Some(mut doc) = self.load_run(&pid, &revert_run_id)? {
                doc["reverts_run_id"] = json!(run_id);
                self.save_run(&pid, &doc)?;
            }
        }
        replayed.sort_unstable();
        Ok(json!({
            "ok": errors.is_empty() && !replayed.is_empty(),
            "run_id": run_id,
            "revert_run_id": if replayed.is_empty() { String::new() } else { revert_run_id },
            "reverted": replayed,
            "skipped_modified": [],
            "manual": [],
            "blocked_by": [],
            "errors": errors,
        }))
    }

    /// `export_run`: one run as `ducky.changeset/1`, without file contents.
    pub fn export_run(&self, root: &Path, run_id: &str) -> Result<Value, String> {
        let run = self.get_run(root, run_id)?;
        let get = |key: &str, default: Value| run.get(key).cloned().unwrap_or(default);
        let mut head = Map::new();
        for key in ["run_id", "conv_id", "profile_id", "ducky_name", "model", "coding_agent"] {
            head.insert(key.into(), get(key, Value::Null));
        }
        head.insert("group_id".into(), get("group_id", json!("")));
        head.insert("started".into(), get("started", json!(0.0)));
        head.insert("ended".into(), get("ended", Value::Null));
        head.insert("status".into(), get("status", json!("")));
        head.insert("archived".into(), json!(truthy(&run["archived"])));
        let (mut files, mut editor) = (Vec::new(), Vec::new());
        for e in entries(&run) {
            let at = |key: &str, default: Value| e.get(key).cloned().unwrap_or(default);
            if e["op"] == "editor" {
                let spec = &e["editor"];
                let sp = |key: &str, default: Value| spec.get(key).cloned().unwrap_or(default);
                let target = &spec["targets"][0];
                let label = [&target["label"], &target["path"], &target["id"]].into_iter().map(s).find(|v| !v.is_empty()).unwrap_or_default();
                editor.push(json!({
                    "seq": int(&e["seq"]), "slot": at("path", Value::Null),
                    "command": Some(s(&spec["command"])).filter(|c| !c.is_empty()).unwrap_or_else(|| s(&e["tool"])),
                    "kind": sp("kind", Value::Null), "program": sp("program", Value::Null), "summary": sp("summary", Value::Null),
                    "reason": sp("reason", Value::Null), "label": label, "targets": sp("targets", json!([])),
                    "revertable": sp("revertable", json!("manual")), "outcome": at("outcome", json!(OK)), "reverted": truthy(&e["reverted"]),
                }));
                continue;
            }
            let conflict = e["conflict"].as_object().map(|c| json!({"kind": c.get("kind").cloned().unwrap_or(Value::Null)})).unwrap_or(Value::Null);
            files.push(json!({
                "seq": int(&e["seq"]), "path": at("path", Value::Null), "op": at("op", Value::Null), "from_path": at("from_path", Value::Null),
                "before_hash": at("before_hash", json!("")), "after_hash": at("after_hash", json!("")),
                "lines_added": int(&e["lines_added"]), "lines_removed": int(&e["lines_removed"]), "in_lane": at("in_lane", Value::Null),
                "outcome": at("outcome", json!(OK)), "conflict": conflict,
            }));
        }
        Ok(json!({
            "schema_version": SCHEMA_VERSION,
            "format": "ducky.changeset/1",
            "run": head,
            "author": {"id": Some(s(&run["profile_id"])).filter(|v| !v.is_empty()).unwrap_or_else(|| s(&run["conv_id"])), "name": s(&run["ducky_name"]), "model": get("model", Value::Null)},
            "lane": get("lane", Value::Null),
            "files": files,
            "editor": editor,
        }))
    }

    // ------------------------------------------------------------------ retention

    /// Move finished runs to or from the archive. Never touches the project.
    pub fn set_archived(&self, root: &Path, conv_id: &str, group_ids: &[String], run_id: &str, archived: bool) -> Result<Value, String> {
        self.set_archived_in(&[project_id(root)], conv_id, group_ids, run_id, archived)
    }

    /// [`Self::set_archived`] in every project's ledger: the Ledger lists them all.
    pub fn set_archived_everywhere(&self, root: &Path, conv_id: &str, group_ids: &[String], run_id: &str, archived: bool) -> Result<Value, String> {
        self.set_archived_in(&self.project_keys(root)?, conv_id, group_ids, run_id, archived)
    }

    fn set_archived_in(&self, pids: &[String], conv_id: &str, group_ids: &[String], run_id: &str, archived: bool) -> Result<Value, String> {
        let _held = self.guard();
        let mut updated = 0;
        for pid in pids {
            for mut run in self.runs_docs(pid)? {
                if !match_run(&run, conv_id.trim(), group_ids, run_id.trim()) || run["status"] == STATUS_RUNNING || truthy(&run["archived"]) == archived {
                    continue;
                }
                run["archived"] = json!(archived);
                run["archived_at"] = if archived { json!(now()) } else { Value::Null };
                self.save_run(pid, &run)?;
                updated += 1;
            }
        }
        Ok(json!({"updated": updated}))
    }

    /// Drop finished runs (and the index stamps they own). Never reverts anything.
    pub fn delete_runs(&self, root: &Path, conv_id: &str, group_ids: &[String], run_id: &str, archived_only: bool) -> Result<Value, String> {
        self.delete_runs_in(&[project_id(root)], conv_id, group_ids, run_id, archived_only)
    }

    /// [`Self::delete_runs`] in every project's ledger: the Ledger lists them all.
    pub fn delete_runs_everywhere(&self, root: &Path, conv_id: &str, group_ids: &[String], run_id: &str, archived_only: bool) -> Result<Value, String> {
        self.delete_runs_in(&self.project_keys(root)?, conv_id, group_ids, run_id, archived_only)
    }

    fn delete_runs_in(&self, pids: &[String], conv_id: &str, group_ids: &[String], run_id: &str, archived_only: bool) -> Result<Value, String> {
        let _held = self.guard();
        let mut removed_runs = 0;
        for pid in pids {
            let mut deleted: Vec<String> = Vec::new();
            for run in self.runs_docs(pid)? {
                if !match_run(&run, conv_id.trim(), group_ids, run_id.trim()) || run["status"] == STATUS_RUNNING || (archived_only && !truthy(&run["archived"])) {
                    continue;
                }
                let rid = s(&run["run_id"]);
                self.wait(ledger::run_delete(&self.store, pid.clone(), rid.clone()))?;
                deleted.push(rid);
            }
            removed_runs += deleted.len();
            deleted.retain(|rid| !rid.is_empty());
            if !deleted.is_empty() {
                let mut index = self.wait(ledger::index_get(&self.store, pid.clone()))?;
                index.retain(|_, stamp| !(stamp.is_object() && deleted.contains(&s(&stamp["run_id"]))));
                self.wait(ledger::index_replace(&self.store, pid.clone(), index))?;
            }
        }
        let removed_blobs = self.wait(ledger::sweep_blobs(&self.store))?;
        Ok(json!({"removed_runs": removed_runs, "removed_blobs": removed_blobs}))
    }

    /// `end_run`: an open run gets its last status (done, error or cancelled; anything
    /// else reads as done) and its end time, then old runs are pruned.
    pub fn end_run(&self, root: &Path, run_id: &str, status: &str) -> Result<(), String> {
        self.pending_seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(run_id);
        let pid = project_id(root);
        {
            let _held = self.guard();
            let Some(mut run) = self.load_run(&pid, run_id)? else { return Ok(()) };
            if run["status"] == STATUS_RUNNING {
                run["status"] = json!(if [STATUS_DONE, STATUS_ERROR, STATUS_CANCELLED].contains(&status) { status } else { STATUS_DONE });
            }
            run["ended"] = json!(now());
            self.save_run(&pid, &run)?;
        }
        let _ = self.prune(root, 30, 300); // housekeeping never fails the turn
        Ok(())
    }

    /// `close_orphan_runs`: runs still open whose agent is gone are cancelled. Answers
    /// `{run_id, conv_id}` for each.
    pub fn close_orphan_runs(&self, root: &Path, live_run_ids: &[String]) -> Result<Vec<Value>, String> {
        let pid = project_id(root);
        let open = self.wait(ledger::runs_with_status(&self.store, pid, vec![STATUS_RUNNING.into()]))?;
        let mut closed = Vec::new();
        for run in open {
            let rid = s(&run["run_id"]);
            if !rid.is_empty() && !live_run_ids.contains(&rid) {
                self.end_run(root, &rid, STATUS_CANCELLED)?;
                closed.push(json!({"run_id": rid, "conv_id": s(&run["conv_id"])}));
            }
        }
        Ok(closed)
    }

    /// `delete_entries`: drop blocked or failed rows of one run (in any project); applied
    /// writes stay (they anchor revert). A finished run left with no rows is removed.
    pub fn delete_entries(&self, root: &Path, run_id: &str, seqs: &[i64]) -> Result<Value, String> {
        let pid = self.locate(root, run_id)?.map_or_else(|| project_id(root), |(pid, _)| pid);
        let want: std::collections::HashSet<i64> = seqs.iter().copied().collect();
        let _held = self.guard();
        let Some(mut run) = self.load_run(&pid, run_id)? else { return Ok(json!({"removed": 0, "kept": want.len()})) };
        let before = entries(&run).len();
        let kept: Vec<Value> = entries(&run).iter().filter(|e| !(want.contains(&int(&e["seq"])) && e["outcome"] != OK)).cloned().collect();
        let removed = before - kept.len();
        let empty = kept.is_empty();
        run["entries"] = json!(kept);
        if !empty || run["status"] == STATUS_RUNNING {
            self.save_run(&pid, &run)?;
        } else {
            self.wait(ledger::run_delete(&self.store, pid, run_id.into()))?;
        }
        Ok(json!({"removed": removed, "kept": want.len() - removed}))
    }

    /// `journal_prune.prune`: keep archived and open runs, and of the rest the newest
    /// `keep_runs` started within `max_age_days`. The blob sweep runs only when a run went.
    pub fn prune(&self, root: &Path, max_age_days: i64, keep_runs: usize) -> Result<Value, String> {
        let removed_runs = self.prune_project(&project_id(root), max_age_days, keep_runs)?;
        let removed_blobs = if removed_runs > 0 { self.wait(ledger::sweep_blobs(&self.store))? } else { 0 };
        Ok(json!({"removed_runs": removed_runs, "removed_blobs": removed_blobs}))
    }

    /// One project's retention, without the blob sweep: how many runs went.
    fn prune_project(&self, pid: &str, max_age_days: i64, keep_runs: usize) -> Result<usize, String> {
        let cutoff = now() - (max_age_days.max(1) as f64) * 86400.0;
        let _held = self.guard();
        let mut runs = self.wait(ledger::runs_brief(&self.store, pid.into()))?;
        let started = |run: &Value| float(&run["started"]).unwrap_or(0.0);
        runs.sort_by(|a, b| started(b).total_cmp(&started(a)));
        let mut removed_runs = 0;
        for (i, run) in runs.iter().enumerate() {
            // A run still open after that long lost its agent (a crash): only its age counts.
            let old = started(run) < cutoff;
            if truthy(&run["archived"]) || !(old || (i >= keep_runs && run["status"] != STATUS_RUNNING)) {
                continue;
            }
            self.wait(ledger::run_delete(&self.store, pid.into(), s(&run["run_id"])))?;
            removed_runs += 1;
        }
        Ok(removed_runs)
    }

    /// Retention for every project (not only the one a turn just ended in), then the
    /// [`BLOB_CAP_BYTES`] cap, then one blob sweep. Answers what went and `freed_bytes`.
    pub fn prune_all(&self, max_age_days: i64, keep_runs: usize) -> Result<Value, String> {
        self.prune_all_capped(max_age_days, keep_runs, BLOB_CAP_BYTES, CAP_BATCH)
    }

    fn prune_all_capped(&self, max_age_days: i64, keep_runs: usize, cap: i64, batch: usize) -> Result<Value, String> {
        let before = self.wait(ledger::blob_bytes(&self.store))?;
        let mut removed_runs = self.drop_sandbox_ledgers()?;
        for pid in self.wait(ledger::project_ids(&self.store))? {
            removed_runs += self.prune_project(&pid, max_age_days, keep_runs)?;
        }
        let mut removed_blobs = self.wait(ledger::sweep_blobs(&self.store))?;
        let (evicted, swept) = self.cap_blobs(cap, batch)?;
        removed_blobs += swept;
        let after = self.wait(ledger::blob_bytes(&self.store))?;
        Ok(json!({"removed_runs": removed_runs + evicted, "removed_blobs": removed_blobs, "freed_bytes": (before - after).max(0)}))
    }

    /// The ledgers sandbox folders had before a sandbox copy's writes went in the ledger of
    /// the repo they copy (every entry's file in a sandbox, none marked a copy): hidden
    /// from every list, so dropped whole. Answers how many runs went.
    fn drop_sandbox_ledgers(&self) -> Result<usize, String> {
        let mut dropped = 0;
        for pid in self.wait(ledger::project_ids(&self.store))? {
            let places = self.wait(ledger::entry_places(&self.store, pid.clone()))?;
            if places.is_empty() || !places.iter().all(|(file, copy)| !copy && !file.is_empty() && is_sandbox_path(Path::new(file), "")) {
                continue;
            }
            let _held = self.guard();
            for run in self.wait(ledger::runs_brief(&self.store, pid.clone()))? {
                self.wait(ledger::run_delete(&self.store, pid.clone(), s(&run["run_id"])))?;
                dropped += 1;
            }
            self.wait(ledger::index_replace(&self.store, pid.clone(), Map::new()))?;
            self.wait(ledger::watch_replace(&self.store, pid, Map::new()))?;
        }
        Ok(dropped)
    }

    /// While the file text only runs keep is over `cap` bytes, drop the oldest finished,
    /// unarchived runs of any project and sweep. Answers (runs dropped, blobs swept).
    /// File versions don't count: Dec 2026, 1.2 GB of them held the total over the cap, so
    /// every daily pass dropped every finished run.
    /// Each batch is as many runs as the excess needs at the average run's size (at most
    /// `batch`), so a pass lands just under the cap instead of emptying the history.
    /// ponytail: a sweep per batch, each a full blobs scan; size runs by their own blobs
    /// if the estimate starts to overshoot.
    fn cap_blobs(&self, cap: i64, batch: usize) -> Result<(usize, usize), String> {
        let (mut evicted, mut swept) = (0, 0);
        loop {
            let bytes = self.wait(ledger::run_blob_bytes(&self.store))?;
            if bytes <= cap {
                break;
            }
            let runs = self.wait(ledger::runs_count(&self.store))?.max(1);
            let wanted = ((bytes - cap) as f64 / (bytes as f64 / runs as f64)).ceil() as usize;
            let oldest = self.wait(ledger::oldest_evictable(&self.store, wanted.clamp(1, batch)))?;
            if oldest.is_empty() {
                break; // the rest is archived or running: kept
            }
            {
                let _held = self.guard();
                for (pid, rid) in oldest {
                    self.wait(ledger::run_delete(&self.store, pid, rid))?;
                    evicted += 1;
                }
            }
            swept += self.wait(ledger::sweep_blobs(&self.store))?;
        }
        Ok((evicted, swept))
    }
}

/// Runs' stored file text above this is trimmed, oldest unarchived runs first.
pub const BLOB_CAP_BYTES: i64 = 512 * 1024 * 1024;
const CAP_BATCH: usize = 50;
/// A single file text above this is not kept: the entry has its hash and size only.
pub const BLOB_MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const TOO_LARGE: &str = "too large to keep (or not UTF-8 text): this file's earlier text was not stored";

impl Journal for Ledger {
    fn record(&self, record: &WriteRecord) -> Result<Map<String, Value>, String> {
        let at = now();
        let mut writer = record.writer.clone();
        let mut run_id = field(&writer, "run_id");
        if run_id.is_empty() && field(&writer, "source") == SOURCE_USER {
            run_id = self.human_run_id(at)?;
            writer.insert("run_id".into(), json!(run_id));
            let name = Some(field(&writer, "ducky_name")).filter(|n| !n.is_empty()).unwrap_or_else(|| "You".into());
            writer.insert("ducky_name".into(), json!(name));
        }
        let pid = project_id(&record.project_root);
        // A sandbox copy's write (an outside agent's, in the ledger of the repo it copies):
        // listed with that project's runs, but it changed no project file, so it moves no
        // last-writer stamp, meets no conflict and never reverts.
        // (An empty path is no file: `real_path` would read it as the working folder.)
        let sandbox = !record.abs_path.as_os_str().is_empty() && is_sandbox_path(&record.abs_path, "");
        let held = self.guard();
        let mut index = self.wait(ledger::index_get(&self.store, pid.clone()))?;
        if run_id.is_empty() {
            // Unattributed write: only the last-writer index moves.
            Self::apply_index(&mut index, record, "", &writer, at);
            self.wait(ledger::index_replace(&self.store, pid, index))?;
            return Ok(Map::new());
        }
        let mut run = match self.load_run(&pid, &run_id)? {
            Some(run) => run,
            None => {
                let mut run = Self::new_run(&run_id, record, &writer, at);
                let pending = self.pending_seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&run_id);
                for (path, seen) in pending.into_iter().flatten() {
                    run["seen"][path] = seen;
                }
                run
            }
        };
        let first_write = entries(&run).is_empty();
        let conflict = if sandbox { Value::Null } else { self.detect_conflict(&pid, &index, &run, record, at)? };
        let mut entry = self.make_entry(&run, record, &conflict, at)?;
        if sandbox {
            entry["sandbox"] = json!(true);
        }
        if record.outcome == OK && !sandbox {
            for prev in run["entries"].as_array_mut().into_iter().flatten() {
                if prev["path"] == record.path.as_str() && truthy(&prev["reverted"]) {
                    prev["reverted"] = json!(false);
                    prev["reverted_by_run"] = json!("");
                }
            }
            if run["status"] == STATUS_REVERTED || run["status"] == STATUS_PARTIALLY_REVERTED {
                run["status"] = json!(if run["ended"].is_null() { STATUS_RUNNING } else { STATUS_DONE });
            }
        }
        let answer = json!({"run_id": run_id, "seq": entry["seq"], "in_lane": entry["in_lane"], "conflict": conflict, "outcome": entry["outcome"]});
        if TEXT_OPS.contains(&record.op.as_str()) && record.outcome == OK && !sandbox {
            run["seen"][record.path.as_str()] = json!({"hash": record.after_hash, "ts": entry["ts"]});
        }
        if let Some(list) = run["entries"].as_array_mut() {
            list.push(entry);
        } else {
            run["entries"] = json!([entry]);
        }
        self.save_run(&pid, &run)?;
        if !sandbox {
            Self::apply_index(&mut index, record, &run_id, &writer, at);
            self.wait(ledger::index_replace(&self.store, pid.clone(), index))?;
        }
        drop(held);
        let mut warning = Self::conflict_warning(record, &conflict);
        let conv_id = record.ctx.as_ref().map_or_else(|| field(&writer, "conv_id"), |ctx| ctx.conv_id.clone());
        if first_write && warning.is_empty() && record.outcome == OK {
            warning = self.others_here_warning(&pid, &conv_id, &run_id);
        }
        let mut out = answer.as_object().cloned().unwrap_or_default();
        out.insert("warning".into(), json!(warning));
        Ok(out)
    }

    fn note_read(&self, path: &str, hash: &str, project_root: &Path, run_id: &str) {
        let (rel, seen) = (normalize_rel(path), json!({"hash": hash, "ts": now()}));
        let pid = project_id(project_root);
        let _held = self.guard();
        match self.load_run(&pid, run_id) {
            Ok(Some(mut run)) => {
                run["seen"][rel] = seen;
                let _ = self.save_run(&pid, &run); // conflict detection is a courtesy: never fail a read
            }
            _ => {
                self.pending_seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(run_id.to_string()).or_default().insert(rel, seen);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::writer::Ctx;
    use std::path::PathBuf;

    struct Fixture {
        dir: PathBuf,
        rt: tokio::runtime::Runtime,
        ledger: Arc<Ledger>,
    }

    impl Drop for Fixture {
        #[allow(clippy::disallowed_methods)]
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[allow(clippy::disallowed_methods)]
    fn fixture(name: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!("ducky-journal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Isle/Content")).unwrap();
        std::fs::write(dir.join("Isle/Isle.uefnproject"), "{}").unwrap();
        let db = dir.join("ducky.db");
        crate::store::migrate::ensure(&db).unwrap();
        let store = Store::open(&db).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let ledger = Ledger::new(store, rt.handle().clone());
        Fixture { dir, rt, ledger }
    }

    impl Fixture {
        fn root(&self) -> PathBuf {
            real_path(&self.dir.join("Isle"))
        }

        fn writer(&self) -> Writer {
            Writer { journal: Some(self.ledger.clone()), ..Writer::for_root(&self.root()) }
        }

        /// Run `f` as a blocking caller does, off the runtime's workers.
        fn blocking<T: Send + 'static>(&self, f: impl FnOnce() -> T + Send + 'static) -> T {
            self.rt.block_on(self.rt.spawn_blocking(f)).unwrap()
        }
    }

    fn write(path: &str, content: &str, conv: &str, run: &str) -> Change {
        let ctx = Ctx { run_id: run.into(), ..Ctx::agent(conv) };
        Change { op: Op::Write { content: content.into(), expected_hash: None }, path: path.into(), tool: "workspace_write_file".into(), ctx: Some(ctx), writer: Map::new() }
    }

    #[test]
    fn keys_match_pythons() {
        assert_eq!(file_revert_key("Content\\Verse/a.verse"), "Verse/a.verse");
        assert_eq!(file_revert_key("Verse/a.verse"), "Verse/a.verse");
        assert!(revert_key(&json!({"path": "uefn://actor/x/label"})).contains("://"));
        assert_eq!(disk_rel(&json!({"path": "Verse/a"}), &json!({"path": "Content/Verse/a"}), "k"), "Content/Verse/a");
        assert_eq!(status_from_applied(&json!({"entries": [{"reverted": true}, {"outcome": "blocked"}]})), STATUS_REVERTED);
        assert!(match_run(&json!({"conv_id": "c", "group_id": "g"}), "c", &["g".into()], ""));
        assert!(!match_run(&json!({"run_id": "r"}), "", &[], "q"));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_run_records_reverts_and_redoes() {
        let fx = fixture("revert");
        let root = fx.root();
        std::fs::write(root.join("Content/a.txt"), "one\n").unwrap();
        let writer = Arc::new(fx.writer());
        let w = writer.clone();
        let (first, second) = fx.blocking(move || {
            (w.apply_now(write("Content/a.txt", "two\n", "c1", "r1")).unwrap(), w.apply_now(write("Content/new.txt", "fresh\n", "c1", "r1")).unwrap())
        });
        assert_eq!((first.changeset["run_id"].clone(), first.changeset["seq"].clone()), (json!("r1"), json!(1)));
        assert_eq!(second.changeset["seq"], json!(2));
        let (ledger, w, r) = (fx.ledger.clone(), writer.clone(), root.clone());
        let run = fx.blocking(move || ledger.get_run(&r, "r1").unwrap());
        assert_eq!((run["status"].clone(), entries(&run).len()), (json!(STATUS_RUNNING), 2));
        let (ledger, r) = (fx.ledger.clone(), root.clone());
        let undone = fx.blocking(move || ledger.revert_run(&w, &r, "r1", false, &Map::new(), "").unwrap());
        assert_eq!((undone["ok"].clone(), undone["reverted"].clone()), (json!(true), json!([1, 2])), "{undone}");
        assert_eq!(std::fs::read_to_string(root.join("Content/a.txt")).unwrap(), "one\n");
        assert!(!root.join("Content/new.txt").exists());
        let (ledger, w, r) = (fx.ledger.clone(), writer.clone(), root.clone());
        let redone = fx.blocking(move || ledger.revert_run(&w, &r, "r1", false, &Map::new(), "").unwrap());
        assert_eq!(redone["ok"], json!(true), "{redone}");
        assert_eq!(std::fs::read_to_string(root.join("Content/new.txt")).unwrap(), "fresh\n");
        let (ledger, r) = (fx.ledger.clone(), root.clone());
        let listed = fx.blocking(move || ledger.list_runs(&r, "c1", &[], 50, Some(false), true).unwrap());
        assert!(listed.iter().any(|run| run["run_id"] == "r1" && run["status"] == STATUS_DONE));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_changed_file_is_skipped_and_another_chats_write_blocks() {
        let fx = fixture("blocks");
        let root = fx.root();
        std::fs::write(root.join("Content/a.txt"), "one\n").unwrap();
        let writer = Arc::new(fx.writer());
        let w = writer.clone();
        let later = fx.blocking(move || {
            w.apply_now(write("Content/a.txt", "two\n", "c1", "r1")).unwrap();
            w.apply_now(write("Content/a.txt", "three\n", "c2", "r2")).unwrap()
        });
        assert_eq!(later.changeset["conflict"]["kind"], json!(CONFLICT_CONCURRENT));
        let (ledger, w, r) = (fx.ledger.clone(), writer.clone(), root.clone());
        let answer = fx.blocking(move || ledger.revert_run(&w, &r, "r1", false, &Map::new(), "").unwrap());
        assert_eq!(answer["ok"], json!(false));
        assert_eq!(answer["blocked_by"][0]["other_run_id"], json!("r2"));
        assert_eq!(std::fs::read_to_string(root.join("Content/a.txt")).unwrap(), "three\n");
        let (ledger, w, r) = (fx.ledger.clone(), writer.clone(), root.clone());
        std::fs::write(root.join("Content/a.txt"), "edited by hand\n").unwrap();
        let skipped = fx.blocking(move || ledger.revert_run(&w, &r, "r2", false, &Map::new(), "").unwrap());
        assert_eq!(skipped["skipped_modified"][0]["path"], json!("Content/a.txt"), "{skipped}");
        assert_eq!(std::fs::read_to_string(root.join("Content/a.txt")).unwrap(), "edited by hand\n");
        let (ledger, r) = (fx.ledger.clone(), root.clone());
        let archived = fx.blocking(move || ledger.set_archived(&r, "", &[], "r2", true).unwrap());
        assert_eq!(archived["updated"], json!(0)); // still running: never archived
    }

    #[test]
    fn editor_entries_undo_through_the_editor_and_export() {
        use crate::files::editor::tests::StandIn;
        let fx = fixture("editor");
        let root = fx.root();
        let run = json!({"run_id": "e1", "conv_id": "c1", "source": "agent", "status": "done", "started": 1.0, "entries": [
            {"seq": 1, "ts": 1.0, "path": "uefn://actor/Cube_1/transform", "op": "editor", "tool": "set_actor_transform", "outcome": "ok", "reverted": false,
             "editor": {"command": "set_actor_transform", "program": "uefn", "targets": [{"path": "Cube_1", "label": "Cube"}], "revertable": "auto",
                        "inverse": [{"command": "set_actor_transform", "params": {"actor_path": "Cube_1"}}]}},
            {"seq": 2, "ts": 2.0, "path": "uefn://landscape/Land_1/paint", "op": "editor", "tool": "paint", "outcome": "ok", "reverted": false,
             "editor": {"command": "paint", "reason": "by hand"}},
        ]});
        let (ledger, r) = (fx.ledger.clone(), root.clone());
        let stand_in = Arc::new(StandIn::default());
        let (closed, open) = (fx.writer(), Writer { editor: Some(stand_in.clone()), ..fx.writer() });
        let (refused, undone, export) = fx.blocking(move || {
            ledger.save_run(&project_id(&r), &run).unwrap();
            let refused = ledger.revert_run(&closed, &r, "e1", false, &Map::new(), "").unwrap();
            let undone = ledger.revert_run(&open, &r, "e1", false, &Map::new(), "uefn").unwrap();
            (refused, undone, ledger.export_run(&r, "e1").unwrap())
        });
        assert_eq!((refused["ok"].clone(), refused["errors"].clone()), (json!(false), json!([crate::files::editor::UEFN_CLOSED])));
        assert_eq!((undone["ok"].clone(), undone["reverted"].clone(), undone["manual"][0]["seq"].clone()), (json!(true), json!([1]), json!(2)), "{undone}");
        assert_eq!(undone["manual"][0]["reason"], json!("by hand"));
        assert!(stand_in.calls.lock().unwrap()[0].starts_with("set_actor_transform {\"actor_path\":\"Cube_1\"}"));
        assert_eq!((export["format"].clone(), export["files"].clone()), (json!("ducky.changeset/1"), json!([])));
        assert_eq!((export["editor"][0]["label"].clone(), export["editor"][0]["reverted"].clone()), (json!("Cube"), json!(true)));
        assert_eq!((export["editor"][1]["revertable"].clone(), export["author"]["id"].clone()), (json!("manual"), json!("c1")));
    }

    /// What an agent placed with Epic's tool is a row of its run that says how to undo it, and
    /// undoing it reaches the editor. Through the real recorder: rows it wrote had no `editor`
    /// part, so every editor change read "by hand" while the test above passed.
    #[test]
    fn an_actor_placed_with_epics_tool_is_undone_from_its_own_row() {
        use crate::bridge::editor_record::{build, write_record};
        use crate::files::editor::tests::StandIn;
        let fx = fixture("epic");
        let root = fx.root();
        let args = json!({"toolset_name": "LevelToolset", "tool_name": "AddToSceneFromClass", "arguments": {"name": "Cube"}});
        let answer = json!({"returnValue": {"refPath": "/Isle/Map.Map:PersistentLevel.Cube_7"}}).to_string();
        let (command, params, side) = crate::files::tool_record::plan("unreal__call_tool", &args, &answer, "r1", "uefn").expect("a change");
        let change = build(&command, &params, &side, true, "", "r1").expect("not a read");
        let writer = json!({"source": "agent", "run_id": "r1", "conv_id": "c1"}).as_object().cloned().unwrap();
        let record = write_record(&change, writer, Some(Ctx { run_id: "r1".into(), ..Ctx::agent("c1") }), root.clone());
        let stand_in = Arc::new(StandIn::default());
        let (ledger, r, open) = (fx.ledger.clone(), root.clone(), Writer { editor: Some(stand_in.clone()), ..fx.writer() });
        let (run, undone) = fx.blocking(move || {
            ledger.record(&record).unwrap();
            (ledger.get_run(&r, "r1").unwrap(), ledger.revert_run(&open, &r, "r1", false, &Map::new(), "").unwrap())
        });
        assert_eq!((&run["entries"][0]["editor"]["summary"], &run["entries"][0]["editor"]["revertable"]), (&json!("placed Cube"), &json!("auto")), "{run}");
        assert_eq!((undone["ok"].clone(), undone["reverted"].clone()), (json!(true), json!([1])), "{undone}");
        let calls = stand_in.calls.lock().unwrap().clone();
        assert!(calls[0].starts_with("ducky_revert_creation ") && calls[0].contains("Cube_7"), "{calls:?}");
    }

    #[test]
    fn undoing_a_new_verse_file_drops_its_device_in_uefn() {
        use crate::files::editor::tests::StandIn;
        let fx = fixture("verse");
        let root = fx.root();
        let stand_in = Arc::new(StandIn::default());
        let w = Writer { editor: Some(stand_in.clone()), ..fx.writer() };
        let (ledger, r) = (fx.ledger.clone(), root.clone());
        let undone = fx.blocking(move || {
            w.apply_now(Change { op: Op::Create { content: "class a_device:\n".into() }, ..write("Content/Verse/a.verse", "", "c1", "r1") }).unwrap();
            ledger.revert_run(&w, &r, "r1", false, &Map::new(), "").unwrap()
        });
        assert_eq!(undone["reverted"], json!([1]), "{undone}");
        assert!(!root.join("Content/Verse/a.verse").exists());
        let calls = stand_in.calls.lock().unwrap().clone();
        assert_eq!(calls[0], "ducky_revert_creation {\"kind\":\"asset\",\"id\":\"/Isle/Verse/a_device\",\"guid\":\"\"}", "{calls:?}");
        assert_eq!(calls.len(), 3);
    }

    #[test]
    fn runs_end_orphans_close_applied_rows_stay_and_old_runs_go() {
        let fx = fixture("retention");
        let root = fx.root();
        let w = Arc::new(fx.writer());
        let (ledger, r) = (fx.ledger.clone(), root.clone());
        let (kept, closed, ended, pruned) = fx.blocking(move || {
            w.apply_now(write("Content/a.txt", "one\n", "c1", "r1")).unwrap();
            w.apply_now(write("Content/b.txt", "two\n", "c2", "r2")).unwrap();
            let kept = ledger.delete_entries(&r, "r1", &[1]).unwrap(); // an applied write anchors revert
            let closed = ledger.close_orphan_runs(&r, &["r1".into()]).unwrap();
            ledger.end_run(&r, "r1", "bogus").unwrap();
            let ended = [ledger.get_run(&r, "r1").unwrap()["status"].clone(), ledger.get_run(&r, "r2").unwrap()["status"].clone()];
            (kept, closed, ended, ledger.prune(&r, 30, 0).unwrap())
        });
        assert_eq!(kept, json!({"removed": 0, "kept": 1}));
        assert_eq!(closed, vec![json!({"run_id": "r2", "conv_id": "c2"})]);
        assert_eq!(ended, [json!(STATUS_DONE), json!(STATUS_CANCELLED)]);
        assert_eq!(pruned["removed_runs"], json!(2));
    }

    /// A finished run in `pid` started at `started`, its one entry holding `text` as a blob.
    fn old_run(ledger: &Ledger, pid: &str, run_id: &str, started: f64, archived: bool, text: &str) -> String {
        let blob = ledger.store_blob(text).unwrap();
        let run = json!({"run_id": run_id, "conv_id": "c", "status": "done", "started": started, "archived": archived,
                         "entries": [{"seq": 1, "ts": started, "path": "a.txt", "op": "write", "outcome": "ok", "before_blob": blob}]});
        ledger.save_run(pid, &run).unwrap();
        blob
    }

    #[test]
    fn prune_all_trims_every_project_and_only_their_blobs() {
        let fx = fixture("prune-all");
        let ledger = fx.ledger.clone();
        let (out, gone, kept, runs) = fx.blocking(move || {
            let old = now() - 40.0 * 86400.0;
            let a = old_run(&ledger, "isle-a", "ra", old, false, "only a");
            let b = old_run(&ledger, "isle-b", "rb", old, false, "only b");
            let keep = old_run(&ledger, "isle-b", "rkeep", old, true, "archived");
            let out = ledger.prune_all(30, 300).unwrap();
            let gone = [ledger.blob(&a), ledger.blob(&b)];
            let runs = [ledger.load_run("isle-a", "ra").unwrap().is_some(), ledger.load_run("isle-b", "rb").unwrap().is_some(), ledger.load_run("isle-b", "rkeep").unwrap().is_some()];
            (out, gone, ledger.blob(&keep), runs)
        });
        assert_eq!(out["removed_runs"], json!(2), "{out}");
        assert_eq!(gone, [None, None]);
        assert_eq!(kept.as_deref(), Some("archived"));
        assert_eq!(runs, [false, false, true]);
        assert!(out["freed_bytes"].as_i64().unwrap() > 0, "{out}");
    }

    #[test]
    fn blob_cap_evicts_the_oldest_run_first_and_never_an_archived_one() {
        let fx = fixture("blob-cap");
        let ledger = fx.ledger.clone();
        // Hex hashes barely compress: each run's blob is a few hundred stored bytes.
        let noise = |tag: &str| (0..40).map(|i| ledger::hash(&format!("{tag}{i}"))).collect::<String>();
        let alive = fx.blocking(move || {
            let t = now();
            old_run(&ledger, "isle", "archived", t - 300.0, true, &noise("x"));
            old_run(&ledger, "isle", "oldest", t - 200.0, false, &noise("y"));
            old_run(&ledger, "isle", "newest", t - 100.0, false, &noise("z"));
            let total = ledger.wait(ledger::blob_bytes(&ledger.store)).unwrap();
            ledger.prune_all_capped(30, 300, total - 1, 1).unwrap();
            ["archived", "oldest", "newest"].map(|rid| ledger.load_run("isle", rid).unwrap().is_some())
        });
        assert_eq!(alive, [true, false, true]);
    }

    #[test]
    fn file_versions_over_the_cap_cost_no_run_and_a_run_left_open_goes_with_age() {
        let fx = fixture("blob-cap-versions");
        let ledger = fx.ledger.clone();
        let alive = fx.blocking(move || {
            let content: String = (0..400).map(|i| ledger::hash(&format!("v{i}"))).collect();
            let version = crate::store::history::Version {
                entry_id: "1".into(), content, preview: String::new(), saved_at: 1, attribution: json!({}), schema_version: 1, content_hash: None,
            };
            let file = crate::store::history::File { project_id: "isle".into(), path: "a.verse".into() };
            ledger.wait(crate::store::history::put(&ledger.store, file, version)).unwrap();
            old_run(&ledger, "isle", "finished", now() - 100.0, false, "kept");
            for (rid, days) in [("open", 1.0), ("stuck", 40.0)] {
                ledger.save_run("isle", &json!({"run_id": rid, "conv_id": "c", "status": "running", "started": now() - days * 86400.0, "entries": []})).unwrap();
            }
            ledger.prune_all_capped(30, 300, 1000, 1).unwrap();
            ["finished", "open", "stuck"].map(|rid| ledger.load_run("isle", rid).unwrap().is_some())
        });
        assert_eq!(alive, [true, true, false]);
    }

    /// A finished run in `pid` whose one write landed at `abs_path` (a sandbox copy's: `copy`).
    fn run_at(ledger: &Ledger, pid: &str, run_id: &str, abs_path: &Path, copy: bool) {
        let mut entry = json!({"seq": 1, "ts": 1.0, "path": "a.txt", "abs_path": abs_path.to_string_lossy(), "op": "write", "outcome": "ok"});
        if copy {
            entry["sandbox"] = json!(true);
        }
        ledger.save_run(pid, &json!({"run_id": run_id, "conv_id": "c", "status": "done", "started": now(), "entries": [entry]})).unwrap();
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_sandbox_copys_write_is_listed_never_stamped_and_never_reverted() {
        let fx = fixture("sandbox-copy");
        let root = fx.root();
        std::fs::write(root.join("Content/a.txt"), "the project's\n").unwrap();
        let w = fx.writer();
        let (ledger, r) = (fx.ledger.clone(), root.clone());
        let (run, stamp, one, all) = fx.blocking(move || {
            let writer = json!({"source": "agent", "run_id": "r1", "conv_id": "c1"}).as_object().cloned().unwrap();
            let copy = crate::files::paths::sandboxes_root().join("c1").join("work").join("copy").join("Content").join("a.txt");
            let record = WriteRecord {
                op: "write".into(), path: "Content/a.txt".into(), from_path: String::new(), before: String::new(), after: "copy\n".into(),
                before_hash: String::new(), after_hash: content_hash("copy\n"), existed_before: true, tool: "Edit".into(), writer,
                ctx: Some(Ctx { run_id: "r1".into(), ..Ctx::agent("c1") }), ts: 0.0, lines_added: 1, lines_removed: 0,
                decision: crate::files::writer::Decision::allow(), project_root: r.clone(), abs_path: copy, trash_token: String::new(),
                outcome: OK.into(), reason: String::new(), editor: Value::Null,
            };
            ledger.record(&record).unwrap();
            let run = ledger.get_run(&r, "r1").unwrap();
            let stamp = ledger.index_stamp("Content/a.txt", &r).unwrap();
            let one = ledger.revert_entry(&w, &r, "r1", 1, false, &Map::new(), false).unwrap();
            (run, stamp, one, ledger.revert_run(&w, &r, "r1", false, &Map::new(), "").unwrap())
        });
        assert_eq!((run["entries"][0]["sandbox"].clone(), run["entries"][0]["conflict"].clone()), (json!(true), Value::Null));
        assert!(stamp.is_none(), "a copy's write moved the project's stamp: {stamp:?}");
        assert_eq!((one["ok"].clone(), one["errors"].clone()), (json!(false), json!([SANDBOX_COPY])));
        assert_eq!(all["reverted"], json!([]), "{all}");
        assert_eq!(std::fs::read_to_string(root.join("Content/a.txt")).unwrap(), "the project's\n");
        assert_eq!(status_from_applied(&run), STATUS_DONE);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn the_ledger_lists_every_projects_runs_and_reads_any_but_reverts_only_the_open_ones() {
        let fx = fixture("everywhere");
        let root = fx.root();
        let w = Arc::new(fx.writer());
        let (ledger, r) = (fx.ledger.clone(), root.clone());
        let (listed, found, refused, archived, left) = fx.blocking(move || {
            w.apply_now(write("Content/a.txt", "here\n", "c1", "r1")).unwrap();
            run_at(&ledger, "Other_0123456789abcdef", "r2", Path::new("C:/Other/a.txt"), false);
            let listed = ledger.list_all_runs(&r, "", &[], 50, Some(false)).unwrap();
            let found = ledger.find_run(&r, "r2").unwrap();
            let refused = ledger.revert_run(&w, &r, "r2", false, &Map::new(), "").unwrap_err();
            let archived = ledger.set_archived_everywhere(&r, "", &[], "", true).unwrap();
            (listed, found, refused, archived, ledger.list_all_runs(&r, "", &[], 50, Some(false)).unwrap())
        });
        let rows: Vec<(Value, Value, Value)> = listed.iter().map(|run| (run["run_id"].clone(), run["project_name"].clone(), run["open_project"].clone())).collect();
        assert_eq!(rows, vec![(json!("r2"), json!("Other"), json!(false)), (json!("r1"), json!("Isle"), json!(true))]);
        assert_eq!(found["entries"][0]["path"], json!("a.txt"));
        assert!(refused.contains("not found"), "{refused}");
        // r1 is still running: never archived; the other project's finished run is.
        assert_eq!((archived["updated"].clone(), left.len()), (json!(1), 1));
    }

    #[test]
    fn a_sandbox_folders_own_ledger_is_dropped_and_a_project_with_copies_stays() {
        let fx = fixture("sandbox-ledgers");
        let ledger = fx.ledger.clone();
        let left = fx.blocking(move || {
            let sandbox = crate::files::paths::sandboxes_root().join("c1").join("work").join("mem2").join("a.txt");
            run_at(&ledger, "mem2_0123456789abcdef", "old", &sandbox, false);
            run_at(&ledger, "Repo_0123456789abcdef", "copy", &sandbox, true);
            run_at(&ledger, "Repo_0123456789abcdef", "real", Path::new("C:/Repo/a.txt"), false);
            let out = ledger.prune_all(30, 300).unwrap();
            assert_eq!(out["removed_runs"], json!(1), "{out}");
            ["old", "copy", "real"].map(|rid| ledger.load_run(if rid == "old" { "mem2_0123456789abcdef" } else { "Repo_0123456789abcdef" }, rid).unwrap().is_some())
        });
        assert_eq!(left, [false, true, true]);
    }

    /// The perf budget `tests/perf/test_db_growth.py` runs (`--ignored`): 2,000 entries in 10
    /// projects, a 600 KB script repeated in many of them, then `prune_all` with a cap and the
    /// start-time vacuum. Prints one `history:` line of numbers.
    #[test]
    #[ignore = "perf budget: tests/perf/test_db_growth.py"]
    #[allow(clippy::disallowed_methods)]
    fn history_growth_budget() {
        const CAP: i64 = 4 * 1024 * 1024; // scaled down from BLOB_CAP_BYTES: same code path
        let dir = std::env::temp_dir().join(format!("ducky-history-growth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("ducky.db");
        crate::store::migrate::ensure(&db).unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let ledger = Ledger::new(Store::open(&db).unwrap(), rt.handle().clone());
        let script = "await tools.call('spawn_actor', {x: 1})\n".repeat(600 * 1024 / 40);
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut noise = move || {
            (0..1024)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    format!("{:016x}", seed)
                })
                .collect::<String>()
        };
        let (l, repeated) = (ledger.clone(), script.clone());
        let (before, script_rows) = rt.block_on(rt.spawn_blocking(move || {
            let t = now();
            for project in 0..10 {
                let pid = format!("isle-{project}");
                for run in 0..20 {
                    // Projects 0-4 were last touched 40 days ago.
                    let started = if project < 5 { t - 40.0 * 86400.0 - f64::from(run) } else { t - 3600.0 * f64::from(200 - run) };
                    let entries: Vec<Value> = (1..=10)
                        .map(|seq| {
                            let mut entry = json!({"seq": seq, "ts": started, "path": format!("Content/f{seq}.verse"), "op": "write", "outcome": "ok",
                                                   "before_blob": l.store_blob(&noise()).unwrap()});
                            if seq == 1 {
                                entry["editor"] = json!({"params": {"script": repeated.as_str()}});
                            }
                            entry
                        })
                        .collect();
                    let run = json!({"run_id": format!("{pid}-r{run}"), "conv_id": "c", "status": "done", "started": started, "entries": entries});
                    l.save_run(&pid, &run).unwrap();
                }
            }
            let rows: (i64, i64) = l
                .wait(l.store.readers.read(|conn| {
                    conn.query_row(
                        "SELECT count(*), count(DISTINCT t.value) FROM run_entries e, json_tree(e.doc) t WHERE e.doc LIKE '%\"$blob\"%' AND t.key='$blob'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                }))
                .unwrap();
            (l.wait(ledger::blob_bytes(&l.store)).unwrap(), rows)
        }))
        .unwrap();
        let l = ledger.clone();
        let (after, old_runs, script_blobs) = rt
            .block_on(rt.spawn_blocking(move || {
                l.prune_all_capped(30, 300, CAP, CAP_BATCH).unwrap();
                let old: i64 = l.wait(l.store.readers.read(|conn| conn.query_row("SELECT count(*) FROM runs WHERE started < ?1", [now() - 30.0 * 86400.0], |r| r.get(0)))).unwrap();
                let script_blobs: i64 = l.wait(l.store.readers.read(move |conn| conn.query_row("SELECT count(*) FROM blobs WHERE hash=?1", [ledger::hash(&script)], |r| r.get(0)))).unwrap();
                (l.wait(ledger::blob_bytes(&l.store)).unwrap(), old, script_blobs)
            }))
            .unwrap();
        drop(ledger);
        drop(rt);
        let share = || {
            let conn = rusqlite::Connection::open(&db).unwrap();
            let free: f64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)).unwrap();
            let pages: f64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap();
            free / pages
        };
        let free_before = share();
        let asked = crate::store::migrate::request_vacuum_if_sparse(&db);
        // As at a start: the rebuild waits until no connection holds the file (the store's
        // threads close theirs a moment after the drop).
        let marker = dir.join(crate::store::migrate::VACUUM_PENDING_NAME);
        for _ in 0..50 {
            crate::store::migrate::vacuum_if_requested(&db);
            if !marker.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let free_after = share();
        println!(
            "history: 2000 entries in 10 projects, blobs {:.1} MB -> {:.1} MB (cap {:.0} MB), script stored {script_blobs}x for {} entries, \
             old-project runs left {old_runs}, free pages {:.0}% -> {:.0}% (vacuum asked: {asked})",
            before as f64 / 1048576.0, after as f64 / 1048576.0, CAP as f64 / 1048576.0, script_rows.0, free_before * 100.0, free_after * 100.0
        );
        let _ = std::fs::remove_dir_all(&dir);
        assert!(after <= CAP, "blobs {after} > cap {CAP}");
        assert!(after > CAP / 2, "the cap emptied the history ({after} bytes left)");
        assert_eq!(script_rows.1, 1, "the 600 KB script is one blob");
        assert!(script_blobs <= 1);
        assert_eq!(old_runs, 0, "projects untouched for 40 days were pruned");
        assert!(free_after <= 0.2, "free pages {free_after}");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn blob_cap_a_huge_file_keeps_no_text_and_revert_says_so() {
        let fx = fixture("blob-cap-huge");
        let root = fx.root();
        std::fs::write(root.join("Content/big.txt"), "small\n").unwrap();
        let writer = Arc::new(fx.writer());
        let (ledger, w, r) = (fx.ledger.clone(), writer.clone(), root.clone());
        let (run, undone) = fx.blocking(move || {
            w.apply_now(write("Content/big.txt", &"b".repeat(BLOB_MAX_FILE_BYTES + 1), "c1", "r1")).unwrap();
            (ledger.get_run(&r, "r1").unwrap(), ledger.revert_run(&w, &r, "r1", false, &Map::new(), "").unwrap())
        });
        let entry = &entries(&run)[0];
        assert!(entry["before_blob"].is_null() && entry["after_blob"].is_null(), "{entry}");
        assert_eq!(entry["too_large"]["after_size"], json!(BLOB_MAX_FILE_BYTES + 1));
        assert!(undone["errors"][0].as_str().unwrap().ends_with(TOO_LARGE), "{undone}");
        assert_eq!(std::fs::metadata(root.join("Content/big.txt")).unwrap().len() as usize, BLOB_MAX_FILE_BYTES + 1);
    }

    /// A file over the writer's read cap, then a small write: its old text was never read, so
    /// an undo says so and never writes "" over the file.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn undo_never_empties_a_file_whose_old_text_was_over_the_read_cap() {
        let fx = fixture("over-read-cap");
        let root = fx.root();
        let huge = crate::files::writer::TEXT_READ_MAX_BYTES as usize + 1;
        std::fs::write(root.join("Content/huge.json"), "h".repeat(huge)).unwrap();
        let writer = Arc::new(fx.writer());
        let (ledger, w, r) = (fx.ledger.clone(), writer.clone(), root.clone());
        let (run, undone) = fx.blocking(move || {
            w.apply_now(write("Content/huge.json", "x", "c1", "r1")).unwrap();
            (ledger.get_run(&r, "r1").unwrap(), ledger.revert_run(&w, &r, "r1", false, &Map::new(), "").unwrap())
        });
        let entry = &entries(&run)[0];
        assert!(entry["before_blob"].is_null() && entry["before_hash"] != json!(content_hash("")), "{entry}");
        assert!(undone["errors"][0].as_str().unwrap().ends_with(TOO_LARGE), "{undone}");
        assert_eq!(std::fs::read_to_string(root.join("Content/huge.json")).unwrap(), "x", "never emptied");
    }

    /// A Latin-1 file reads as U+FFFD: undo never writes that back, and an edit is refused.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn undo_never_writes_replacement_characters_over_a_file_that_was_not_utf8() {
        let fx = fixture("not-utf8");
        let root = fx.root();
        std::fs::write(root.join("Content/latin1.txt"), b"caf\xe9\n").unwrap();
        let writer = Arc::new(fx.writer());
        let (ledger, w, r) = (fx.ledger.clone(), writer.clone(), root.clone());
        let (edit, undone) = fx.blocking(move || {
            let edit = Change { op: Op::Write { content: "x".into(), expected_hash: Some(content_hash("caf\u{fffd}\n")) }, ..write("Content/latin1.txt", "", "c1", "r0") };
            let refused = w.apply_now(edit).unwrap_err().to_string();
            w.apply_now(write("Content/latin1.txt", "x", "c1", "r1")).unwrap();
            (refused, ledger.revert_run(&w, &r, "r1", false, &Map::new(), "").unwrap())
        });
        assert!(edit.contains("not UTF-8 text"), "{edit}");
        assert!(undone["errors"][0].as_str().unwrap().ends_with(TOO_LARGE), "{undone}");
        assert_eq!(std::fs::read(root.join("Content/latin1.txt")).unwrap(), b"x", "no U+FFFD written");
    }
}

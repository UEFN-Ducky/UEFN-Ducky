//! `runs` / `run_entries` / `run_seen` / `path_index` / `blobs` / `watch_index`: what
//! the change journal stores (`backend/store/repos/ledger.py`). `project_id` is the
//! ledger folder name the journal derives (the project slug).
//!
//! ponytail: Python's panel process still sweeps the runs an earlier start left open on
//! its first ledger use; this backend does it only when asked (`close_stale_runs`),
//! until it is the one that starts runs.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::LazyLock;

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rusqlite::types::Value as Sql;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::pyjson::{dumps, float, float_repr, int, py_eq, pystr, truthy};
use super::{now, Error, Result, Store};

/// When this process started: a run older than it was left `running` by an earlier one.
pub static STARTED: LazyLock<f64> = LazyLock::new(now);

/// The first 16 hex characters of a SHA-256: an entry's change hash and a blob's name.
pub fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

/// Python's `str(value or default)`.
pub(super) fn text_or(value: &Value, default: &str) -> String {
    if truthy(value) { pystr(value) } else { default.to_string() }
}

/// A JSON value as sqlite3 binds it.
pub(super) fn sql(value: &Value) -> Sql {
    match value {
        Value::Null => Sql::Null,
        Value::Bool(b) => Sql::Integer(i64::from(*b)),
        Value::Number(n) => n.as_i64().map_or_else(|| Sql::Real(n.as_f64().unwrap_or(0.0)), Sql::Integer),
        Value::String(s) => Sql::Text(s.clone()),
        other => Sql::Text(dumps(other)),
    }
}

fn marks(n: usize) -> String {
    vec!["?"; n].join(",")
}

fn parse(text: &str) -> rusqlite::Result<Value> {
    serde_json::from_str(text).map_err(|err| Error(format!("a ledger row is not JSON: {err}")).into())
}

/// In a run entry doc, a string over this many bytes is kept as a blob behind a
/// `{"$blob": hash}` stub: the same editor script repeated in every step is stored once.
const DOC_INLINE_MAX: usize = 16 * 1024;
const BLOB_REF: &str = "$blob";

/// Texts on their way into `blobs`, by name, each with its compressed form once made.
type BigTexts = HashMap<String, (String, Option<Vec<u8>>)>;

/// Swaps the big strings of `value` for stubs; `names` hears which blobs it now needs.
fn spill_big_strings(value: &mut Value, texts: &mut BigTexts, names: &mut Vec<String>) {
    match value {
        Value::String(text) if text.len() > DOC_INLINE_MAX => {
            let name = hash(text);
            let text = std::mem::take(text);
            texts.entry(name.clone()).or_insert((text, None));
            *value = json!({(BLOB_REF): name});
            names.push(name);
        }
        Value::Array(items) => items.iter_mut().for_each(|item| spill_big_strings(item, texts, names)),
        Value::Object(fields) => fields.values_mut().for_each(|item| spill_big_strings(item, texts, names)),
        _ => {}
    }
}

fn fill_big_strings(conn: &Connection, value: &mut Value) -> rusqlite::Result<()> {
    if let Some(digest) = value.as_object().filter(|o| o.len() == 1).and_then(|o| o.get(BLOB_REF)).and_then(Value::as_str) {
        let text = read_blob(conn, digest)?.ok_or_else(|| Error(format!("run entry blob {digest} is missing")))?;
        *value = Value::String(text);
        return Ok(());
    }
    match value {
        Value::Array(items) => items.iter_mut().try_for_each(|item| fill_big_strings(conn, item)),
        Value::Object(fields) => fields.values_mut().try_for_each(|item| fill_big_strings(conn, item)),
        _ => Ok(()),
    }
}

/// An entry doc as stored: `body`, or `entry` with its big strings moved to `texts`, and
/// the names of those.
fn stored_doc(entry: &Value, body: String, texts: &mut BigTexts) -> (String, Vec<String>) {
    let mut names = Vec::new();
    if body.len() <= DOC_INLINE_MAX {
        return (body, names);
    }
    let mut slim = entry.clone();
    spill_big_strings(&mut slim, texts, &mut names);
    (dumps(&slim), names)
}

/// An entry doc read back, its big strings filled in from their blobs.
fn entry_doc(conn: &Connection, doc: &str) -> rusqlite::Result<Value> {
    let mut value = parse(doc)?;
    if doc.contains("\"$blob\"") {
        fill_big_strings(conn, &mut value)?;
    }
    Ok(value)
}

// --------------------------------------------------------------------------- runs

/// Runs still `running` that nobody will finish become `interrupted` with `ended = at`:
/// those started before `started_before` (default: this process's start), or exactly
/// `run_ids` (a dead agent host's runs). Answers how many.
pub async fn close_stale_runs(store: &Store, at: Option<f64>, started_before: Option<f64>, run_ids: Option<Vec<String>>) -> Result<usize> {
    if run_ids.as_ref().is_some_and(Vec::is_empty) {
        return Ok(0);
    }
    let at = at.unwrap_or_else(now);
    let mut args = vec![Sql::Real(at), Sql::Real(at)];
    let which = match run_ids {
        None => {
            args.push(Sql::Real(started_before.unwrap_or(*STARTED)));
            "started < ?".to_string()
        }
        Some(ids) => {
            let which = format!("run_id IN ({})", marks(ids.len()));
            args.extend(ids.into_iter().map(Sql::Text));
            which
        }
    };
    let sql = format!(
        "UPDATE runs SET status='interrupted', ended=?, doc=json_set(doc, '$.status', 'interrupted', '$.ended', ?) \
         WHERE status='running' AND {which}"
    );
    store.writer.write("ledger::close_stale_runs", move |conn| conn.execute(&sql, params_from_iter(args))).await
}

/// A run as the journal knows it: its document, entries in order and seen map.
fn assemble(conn: &Connection, run_id: &str, doc: &str) -> rusqlite::Result<Value> {
    let Value::Object(mut run) = parse(doc)? else {
        return Err(Error("a run document is not an object".into()).into());
    };
    run.insert("run_id".into(), json!(run_id));
    let entries = conn
        .prepare_cached("SELECT doc FROM run_entries WHERE run_id=?1 ORDER BY seq")?
        .query_map([run_id], |r| r.get::<_, String>(0))?
        .map(|doc| entry_doc(conn, &doc?))
        .collect::<rusqlite::Result<Vec<Value>>>()?;
    run.insert("entries".into(), Value::Array(entries));
    let mut seen = Map::new();
    let mut rows = conn.prepare_cached("SELECT path, doc FROM run_seen WHERE run_id=?1")?;
    for row in rows.query_map([run_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (path, doc) = row?;
        seen.insert(path, parse(&doc)?);
    }
    run.insert("seen".into(), Value::Object(seen));
    Ok(Value::Object(run))
}

pub async fn run_get(store: &Store, project_id: String, run_id: String) -> Result<Option<Value>> {
    store
        .readers
        .read(move |conn| {
            let doc: Option<String> =
                conn.query_row("SELECT doc FROM runs WHERE run_id=?1 AND project_id=?2", params![run_id, project_id], |r| r.get(0)).optional()?;
            doc.map(|doc| assemble(conn, &run_id, &doc)).transpose()
        })
        .await
}

/// `{run_id, conv_id}` of the runs in `statuses`, without loading their entries.
pub async fn runs_with_status(store: &Store, project_id: String, statuses: Vec<String>) -> Result<Vec<Value>> {
    if statuses.is_empty() {
        return Ok(Vec::new());
    }
    store
        .readers
        .read(move |conn| {
            let sql = format!(
                "SELECT run_id, conv_id FROM runs WHERE project_id=? AND status IN ({}) ORDER BY started DESC",
                marks(statuses.len())
            );
            let args = std::iter::once(project_id).chain(statuses);
            conn.prepare(&sql)?
                .query_map(params_from_iter(args), |r| Ok(json!({"run_id": r.get::<_, String>(0)?, "conv_id": r.get::<_, String>(1)?})))?
                .collect()
        })
        .await
}

/// Running runs in every project with the files they changed since `since`:
/// `{run_id, project_id, conv_id, group_id, ducky_name, files, last_ts}`, newest first.
/// One query; what lets a chat see what the others are changing right now, and where.
pub async fn active_work(store: &Store, since: f64, max_files: usize) -> Result<Vec<Value>> {
    store
        .readers
        .read(move |conn| {
            let sql = "SELECT r.run_id, r.project_id, r.conv_id, r.group_id, json_extract(r.doc, '$.ducky_name') AS ducky, \
                       e.path, MAX(e.ts) AS ts FROM runs r JOIN run_entries e ON e.run_id = r.run_id \
                       WHERE r.status='running' AND e.outcome='ok' AND e.ts>=?1 \
                       GROUP BY r.run_id, e.path ORDER BY ts DESC";
            let mut out: Vec<Value> = Vec::new();
            let mut rows = conn.prepare(sql)?;
            let mut rows = rows.query([since])?;
            while let Some(r) = rows.next()? {
                let run_id: String = r.get(0)?;
                let at = match out.iter().position(|run| run["run_id"] == run_id.as_str()) {
                    Some(at) => at,
                    None => {
                        // Python's `str(name or "")`.
                        let ducky = match r.get::<_, Sql>(4)? {
                            Sql::Text(name) => name,
                            Sql::Integer(n) if n != 0 => n.to_string(),
                            Sql::Real(n) if n != 0.0 => float_repr(n),
                            _ => String::new(),
                        };
                        out.push(json!({
                            "run_id": run_id, "project_id": r.get::<_, String>(1)?, "conv_id": r.get::<_, String>(2)?,
                            "group_id": r.get::<_, String>(3)?, "ducky_name": ducky, "files": [], "last_ts": r.get::<_, f64>(6)?,
                        }));
                        out.len() - 1
                    }
                };
                if let Some(files) = out[at]["files"].as_array_mut().filter(|files| files.len() < max_files) {
                    files.push(json!(r.get::<_, String>(5)?));
                }
            }
            Ok(out)
        })
        .await
}

/// Every run document in a project, newest first.
pub async fn runs_docs(store: &Store, project_id: String) -> Result<Vec<Value>> {
    store
        .readers
        .read(move |conn| {
            let runs: Vec<(String, String)> = conn
                .prepare("SELECT run_id, doc FROM runs WHERE project_id=?1 ORDER BY started DESC")?
                .query_map([project_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            runs.iter().map(|(run_id, doc)| assemble(conn, run_id, doc)).collect()
        })
        .await
}

/// `{run_id, started, status, archived}` per run, newest first: what retention needs.
pub async fn runs_brief(store: &Store, project_id: String) -> Result<Vec<Value>> {
    store
        .readers
        .read(move |conn| {
            conn.prepare("SELECT run_id, started, status, archived FROM runs WHERE project_id=?1 ORDER BY started DESC")?
                .query_map([project_id], |r| {
                    Ok(json!({
                        "run_id": r.get::<_, String>(0)?, "started": r.get::<_, Option<f64>>(1)?.unwrap_or(0.0),
                        "status": r.get::<_, String>(2)?, "archived": r.get::<_, Option<i64>>(3)?.unwrap_or(0) != 0,
                    }))
                })?
                .collect()
        })
        .await
}

/// Every project with runs: what retention walks.
pub async fn project_ids(store: &Store) -> Result<Vec<String>> {
    store.readers.read(|conn| conn.prepare("SELECT DISTINCT project_id FROM runs")?.query_map([], |r| r.get(0))?.collect()).await
}

/// `(abs_path, sandbox)` of every entry in a project's runs ("" when it has no file).
pub async fn entry_places(store: &Store, project_id: String) -> Result<Vec<(String, bool)>> {
    store
        .readers
        .read(move |conn| {
            conn.prepare(
                "SELECT coalesce(json_extract(e.doc, '$.abs_path'), ''), coalesce(json_extract(e.doc, '$.sandbox'), 0) \
                 FROM run_entries e JOIN runs r ON r.run_id = e.run_id WHERE r.project_id=?1",
            )?
            .query_map([project_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0)))?
            .collect()
        })
        .await
}

/// `(project_id, run_id)` of the oldest finished, unarchived runs in every project, at most `limit`.
pub async fn oldest_evictable(store: &Store, limit: usize) -> Result<Vec<(String, String)>> {
    store
        .readers
        .read(move |conn| {
            conn.prepare("SELECT project_id, run_id FROM runs WHERE coalesce(archived, 0)=0 AND status<>'running' ORDER BY started ASC LIMIT ?1")?
                .query_map([limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
        .await
}

/// How many runs every project holds.
pub async fn runs_count(store: &Store) -> Result<i64> {
    store.readers.read(|conn| conn.query_row("SELECT count(*) FROM runs", [], |r| r.get(0))).await
}

/// Bytes of stored file text.
pub async fn blob_bytes(store: &Store) -> Result<i64> {
    store.readers.read(|conn| conn.query_row("SELECT coalesce(SUM(size), 0) FROM blobs", [], |r| r.get(0))).await
}

/// Bytes of stored file text that only runs keep: what dropping runs can free. A text a file
/// version holds too stays however many runs go.
pub async fn run_blob_bytes(store: &Store) -> Result<i64> {
    let sql = "SELECT coalesce(SUM(size), 0) FROM blobs WHERE hash NOT IN (SELECT content_hash FROM file_versions)";
    store.readers.read(move |conn| conn.query_row(sql, [], |r| r.get(0))).await
}

fn entry_hashes(conn: &Connection, run_id: &str) -> rusqlite::Result<HashMap<i64, String>> {
    conn.prepare_cached("SELECT seq, hash FROM run_entries WHERE run_id=?1")?.query_map([run_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
}

/// What [`run_put`] stores, made before the write lock is taken.
struct ReadyRun {
    doc: String,
    /// Per entry its number, its hash, and its stored doc with the blobs that needs: none
    /// for a row that looked unchanged.
    entries: Vec<(i64, String, Option<(String, Vec<String>)>)>,
    texts: BigTexts,
    seen: HashMap<String, String>,
}

fn ready_run(conn: &Connection, run_id: &str, run: &Value) -> rusqlite::Result<ReadyRun> {
    let doc: Map<String, Value> = run
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| !matches!(key.as_str(), "entries" | "seen"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let before = entry_hashes(conn, run_id)?;
    let mut texts = BigTexts::new();
    let mut entries = Vec::new();
    for entry in run["entries"].as_array().into_iter().flatten() {
        let (seq, body) = (int(&entry["seq"]), dumps(entry));
        let h = hash(&body);
        let stored = (before.get(&seq) != Some(&h)).then(|| stored_doc(entry, body, &mut texts));
        entries.push((seq, h, stored));
    }
    for (name, (text, packed)) in &mut texts {
        if !has_blob(conn, name)? {
            *packed = Some(zlib(text));
        }
    }
    let seen = run["seen"].as_object().into_iter().flatten().map(|(path, stamp)| (path.clone(), dumps(stamp))).collect();
    Ok(ReadyRun { doc: dumps(&Value::Object(doc)), entries, texts, seen })
}

/// Upsert the run row; sync entries and the seen map, touching only rows that changed.
/// JSON, hashes and compression are made on a reader first: every other write in every
/// process waits while the write lock is held.
pub async fn run_put(store: &Store, project_id: String, run: Value) -> Result<()> {
    let Value::String(run_id) = &run["run_id"] else {
        return Err(Error("a run needs its run_id".into()));
    };
    let run_id = run_id.clone();
    let (run_id, run, mut ready) = store
        .readers
        .read(move |conn| {
            let ready = ready_run(conn, &run_id, &run)?;
            Ok((run_id, run, ready))
        })
        .await?;
    store
        .writer
        .write("ledger::run_put", move |conn| {
            let owner: Option<String> = conn.query_row("SELECT project_id FROM runs WHERE run_id=?1", [&run_id], |r| r.get(0)).optional()?;
            if owner.is_some_and(|owner| owner != project_id) {
                return Err(Error("Changeset run belongs to another project.".into()).into());
            }
            conn.execute(
                "INSERT INTO runs(run_id, project_id, conv_id, group_id, started, ended, status, archived, doc) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT(run_id) DO UPDATE SET project_id=excluded.project_id, \
                 conv_id=excluded.conv_id, group_id=excluded.group_id, started=excluded.started, ended=excluded.ended, \
                 status=excluded.status, archived=excluded.archived, doc=excluded.doc",
                params![
                    run_id,
                    project_id,
                    text_or(&run["conv_id"], ""),
                    text_or(&run["group_id"], ""),
                    float(&run["started"]).unwrap_or(0.0),
                    sql(&run["ended"]),
                    text_or(&run["status"], "running"),
                    i64::from(truthy(&run["archived"])),
                    ready.doc,
                ],
            )?;
            let mut existing = entry_hashes(conn, &run_id)?;
            let entries = run["entries"].as_array().into_iter().flatten();
            for (entry, (seq, h, stored)) in entries.zip(&ready.entries) {
                if existing.get(seq) == Some(h) {
                    continue;
                }
                // None: another process changed this row since the reader looked.
                let (doc, names) = stored.clone().unwrap_or_else(|| stored_doc(entry, dumps(entry), &mut ready.texts));
                for (name, (text, packed)) in names.iter().filter_map(|name| ready.texts.get_key_value(name)) {
                    insert_blob(conn, name, text, packed.as_deref())?;
                }
                conn.prepare_cached(
                    "INSERT INTO run_entries(run_id, seq, path, ts, outcome, before_blob, after_blob, hash, doc) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT(run_id, seq) DO UPDATE SET path=excluded.path, \
                     ts=excluded.ts, outcome=excluded.outcome, before_blob=excluded.before_blob, \
                     after_blob=excluded.after_blob, hash=excluded.hash, doc=excluded.doc",
                )?
                .execute(params![
                    run_id,
                    seq,
                    text_or(&entry["path"], ""),
                    float(&entry["ts"]).unwrap_or(0.0),
                    text_or(&entry["outcome"], "ok"),
                    text_or(&entry["before_blob"], ""),
                    text_or(&entry["after_blob"], ""),
                    h,
                    doc,
                ])?;
            }
            for (seq, ..) in &ready.entries {
                existing.remove(seq);
            }
            for seq in existing.keys() {
                conn.execute("DELETE FROM run_entries WHERE run_id=?1 AND seq=?2", params![run_id, seq])?;
            }
            let old: HashMap<String, String> =
                conn.prepare_cached("SELECT path, doc FROM run_seen WHERE run_id=?1")?.query_map([&run_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
            for path in old.keys().filter(|path| !ready.seen.contains_key(*path)) {
                conn.prepare_cached("DELETE FROM run_seen WHERE run_id=?1 AND path=?2")?.execute(params![run_id, path])?;
            }
            for (path, doc) in ready.seen.iter().filter(|(path, doc)| old.get(*path) != Some(*doc)) {
                conn.prepare_cached("INSERT INTO run_seen(run_id, path, doc) VALUES (?1, ?2, ?3) ON CONFLICT(run_id, path) DO UPDATE SET doc=excluded.doc")?
                    .execute(params![run_id, path, doc])?;
            }
            Ok(())
        })
        .await
}

pub async fn run_delete(store: &Store, project_id: String, run_id: String) -> Result<bool> {
    store
        .writer
        .write("ledger::run_delete", move |conn| {
            conn.execute("DELETE FROM run_entries WHERE run_id=?1", [&run_id])?;
            conn.execute("DELETE FROM run_seen WHERE run_id=?1", [&run_id])?;
            Ok(conn.execute("DELETE FROM runs WHERE run_id=?1 AND project_id=?2", params![run_id, project_id])? > 0)
        })
        .await
}

/// run_id -> `{conv_id, group_id, started, archived}` of a project's runs.
pub async fn catalog(store: &Store, project_id: String) -> Result<Map<String, Value>> {
    store
        .readers
        .read(move |conn| {
            conn.prepare("SELECT run_id, conv_id, group_id, started, archived FROM runs WHERE project_id=?1")?
                .query_map([project_id], |r| {
                    let run = json!({
                        "conv_id": r.get::<_, String>(1)?, "group_id": r.get::<_, String>(2)?,
                        "started": r.get::<_, f64>(3)?, "archived": r.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0,
                    });
                    Ok((r.get::<_, String>(0)?, run))
                })?
                .collect()
        })
        .await
}

/// Newest entry touching any of `paths` since `since`.
pub async fn latest_entry_for_path(store: &Store, project_id: String, paths: Vec<String>, since: f64) -> Result<Option<Value>> {
    if paths.is_empty() {
        return Ok(None);
    }
    store
        .readers
        .read(move |conn| {
            let sql = format!(
                "SELECT e.doc FROM run_entries e JOIN runs r ON r.run_id = e.run_id \
                 WHERE r.project_id=? AND e.path IN ({}) AND e.ts>=? ORDER BY e.ts DESC LIMIT 1",
                marks(paths.len())
            );
            let args = std::iter::once(Sql::Text(project_id)).chain(paths.into_iter().map(Sql::Text)).chain([Sql::Real(since)]);
            let doc: Option<String> = conn.query_row(&sql, params_from_iter(args), |r| r.get(0)).optional()?;
            doc.map(|doc| entry_doc(conn, &doc)).transpose()
        })
        .await
}

// --------------------------------------------------------------------------- path index

fn index_rows(conn: &Connection, project_id: &str) -> rusqlite::Result<Map<String, Value>> {
    let mut out = Map::new();
    let mut rows = conn.prepare_cached("SELECT path, doc FROM path_index WHERE project_id=?1")?;
    for row in rows.query_map([project_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (path, doc) = row?;
        out.insert(path, parse(&doc)?);
    }
    Ok(out)
}

pub async fn index_get(store: &Store, project_id: String) -> Result<Map<String, Value>> {
    store.readers.read(move |conn| index_rows(conn, &project_id)).await
}

/// Set the index to exactly `index`, touching only rows that changed.
pub async fn index_replace(store: &Store, project_id: String, index: Map<String, Value>) -> Result<()> {
    store
        .writer
        .write("ledger::index_replace", move |conn| {
            let current = index_rows(conn, &project_id)?;
            for path in current.keys().filter(|path| !index.contains_key(*path)) {
                conn.execute("DELETE FROM path_index WHERE project_id=?1 AND path=?2", params![project_id, path])?;
            }
            for (path, stamp) in index.iter().filter(|(path, stamp)| !current.get(*path).is_some_and(|old| py_eq(old, stamp))) {
                conn.prepare_cached(
                    "INSERT INTO path_index(project_id, path, doc) VALUES (?1, ?2, ?3) \
                     ON CONFLICT(project_id, path) DO UPDATE SET doc=excluded.doc",
                )?
                .execute(params![project_id, path, dumps(stamp)])?;
            }
            Ok(())
        })
        .await
}

// --------------------------------------------------------------------------- blobs

/// `blobs.codec`: 0 plain text, 1 zlib of the UTF-8 text.
pub const CODEC_ZLIB: i64 = 1;

fn zlib(text: &str) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    // Writing to a Vec never fails.
    let _ = encoder.write_all(text.as_bytes());
    encoder.finish().unwrap_or_default()
}

/// A blob row's text, plain or zlib.
pub(super) fn blob_text(stored: Sql, codec: i64) -> rusqlite::Result<String> {
    Ok(match stored {
        Sql::Blob(raw) if codec == CODEC_ZLIB => {
            let mut out = String::new();
            ZlibDecoder::new(raw.as_slice()).read_to_string(&mut out).map_err(|err| Error(format!("a blob does not inflate: {err}")))?;
            out
        }
        Sql::Text(text) => text,
        Sql::Blob(raw) => String::from_utf8_lossy(&raw).into_owned(),
        _ => String::new(),
    })
}

fn read_blob(conn: &Connection, digest: &str) -> rusqlite::Result<Option<String>> {
    let row: Option<(Sql, i64)> = conn.prepare_cached("SELECT text, codec FROM blobs WHERE hash=?1")?.query_row([digest], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    row.map(|(stored, codec)| blob_text(stored, codec)).transpose()
}

/// Inside a write: store a text, zlib-compressed, under its content hash (or `digest`),
/// the name it is read back by. A blob already there stays. `size` is the stored bytes.
pub(super) fn put_blob(conn: &Connection, text: &str, digest: Option<&str>) -> rusqlite::Result<String> {
    let name = blob_name(text, digest);
    insert_blob(conn, &name, text, None)?;
    Ok(name)
}

fn blob_name(text: &str, digest: Option<&str>) -> String {
    digest.filter(|digest| !digest.is_empty()).map_or_else(|| hash(text), str::to_string)
}

fn has_blob(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.prepare_cached("SELECT 1 FROM blobs WHERE hash=?1")?.exists([name])
}

/// `packed`: the compressed text, when it was made before the write lock was taken.
fn insert_blob(conn: &Connection, name: &str, text: &str, packed: Option<&[u8]>) -> rusqlite::Result<()> {
    if !has_blob(conn, name)? {
        let packed = packed.map_or_else(|| zlib(text), <[u8]>::to_vec);
        conn.prepare_cached("INSERT OR IGNORE INTO blobs(hash, text, size, created, codec) VALUES (?1, ?2, ?3, ?4, ?5)")?
            .execute(params![name, packed, packed.len() as i64, now(), CODEC_ZLIB])?;
    }
    Ok(())
}

pub async fn blob_put(store: &Store, text: String, digest: Option<String>) -> Result<String> {
    let (name, text, packed) = store
        .readers
        .read(move |conn| {
            let name = blob_name(&text, digest.as_deref());
            let packed = if has_blob(conn, &name)? { None } else { Some(zlib(&text)) };
            Ok((name, text, packed))
        })
        .await?;
    if packed.is_none() {
        return Ok(name);
    }
    store.writer.write("ledger::blob_put", move |conn| insert_blob(conn, &name, &text, packed.as_deref()).map(|()| name)).await
}

pub async fn blob_get(store: &Store, digest: String) -> Result<Option<String>> {
    if digest.is_empty() {
        return Ok(None);
    }
    store.readers.read(move |conn| read_blob(conn, &digest)).await
}

pub async fn blob_exists(store: &Store, digest: String) -> Result<bool> {
    store.readers.read(move |conn| has_blob(conn, &digest)).await
}

/// One batch of texts stored before `codec` existed, compressed: `(after, how many)`, where
/// `after` is the last hash looked at ("" at the start and when none is left). A text that
/// does not get smaller stays as it is.
pub async fn pack_old_blobs(store: &Store, after: String) -> Result<(String, usize)> {
    let (last, packed) = store
        .readers
        .read(move |conn| {
            let plain: Vec<(String, Sql)> = conn
                .prepare_cached("SELECT hash, text FROM blobs WHERE codec=0 AND hash>?1 ORDER BY hash LIMIT 64")?
                .query_map([after], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let last = plain.last().map(|(name, _)| name.clone()).unwrap_or_default();
            let mut packed = Vec::new();
            for (name, stored) in plain {
                let text = blob_text(stored, 0)?;
                let small = zlib(&text);
                if small.len() < text.len() {
                    packed.push((name, small));
                }
            }
            Ok((last, packed))
        })
        .await?;
    let count = packed.len();
    if count > 0 {
        store
            .writer
            .write("ledger::pack_old_blobs", move |conn| {
                let mut update = conn.prepare_cached("UPDATE blobs SET text=?1, size=?2, codec=?3 WHERE hash=?4 AND codec=0")?;
                for (name, small) in &packed {
                    update.execute(params![small, small.len() as i64, CODEC_ZLIB, name])?;
                }
                Ok(())
            })
            .await?;
    }
    Ok((last, count))
}

/// Drop blobs no run entry or file version references.
pub async fn sweep_blobs(store: &Store) -> Result<usize> {
    // ponytail: one statement; slice it as events::trim does when a `db_write` perf row
    // names this caller.
    store
        .writer
        .write("ledger::sweep_blobs", |conn| {
            conn.execute(
                "DELETE FROM blobs WHERE hash NOT IN (SELECT before_blob FROM run_entries WHERE before_blob<>'') \
                 AND hash NOT IN (SELECT after_blob FROM run_entries WHERE after_blob<>'') \
                 AND hash NOT IN (SELECT content_hash FROM file_versions) \
                 AND hash NOT IN (SELECT t.value FROM run_entries e, json_tree(e.doc) t WHERE e.doc LIKE '%\"$blob\"%' AND t.key='$blob')",
                [],
            )
        })
        .await
}

// --------------------------------------------------------------------------- watch index

fn watch_rows(conn: &Connection, project_id: &str) -> rusqlite::Result<Map<String, Value>> {
    conn.prepare_cached("SELECT path, hash FROM watch_index WHERE project_id=?1")?
        .query_map([project_id], |r| Ok((r.get::<_, String>(0)?, Value::String(r.get(1)?))))?
        .collect()
}

pub async fn watch_get(store: &Store, project_id: String) -> Result<Map<String, Value>> {
    store.readers.read(move |conn| watch_rows(conn, &project_id)).await
}

/// Set the watch index to exactly `seen` (path -> hash), touching only rows that changed.
pub async fn watch_replace(store: &Store, project_id: String, seen: Map<String, Value>) -> Result<()> {
    store
        .writer
        .write("ledger::watch_replace", move |conn| {
            let current = watch_rows(conn, &project_id)?;
            for path in current.keys().filter(|path| !seen.contains_key(*path)) {
                conn.execute("DELETE FROM watch_index WHERE project_id=?1 AND path=?2", params![project_id, path])?;
            }
            for (path, digest) in seen.iter().filter(|(path, digest)| current.get(*path) != Some(*digest)) {
                conn.prepare_cached(
                    "INSERT INTO watch_index(project_id, path, hash) VALUES (?1, ?2, ?3) \
                     ON CONFLICT(project_id, path) DO UPDATE SET hash=excluded.hash",
                )?
                .execute(params![project_id, path, sql(digest)])?;
            }
            Ok(())
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[allow(clippy::disallowed_methods)]
    async fn old_plain_texts_are_packed_once_and_read_the_same() {
        let dir = std::env::temp_dir().join(format!("ducky-blob-pack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("ducky.db");
        super::super::migrate::ensure(&db).unwrap();
        let store = Store::open(&db).unwrap();
        let text = "class a_device:\n".repeat(500);
        let old = text.clone();
        store
            .writer
            .write("test", move |conn| {
                let mut put = conn.prepare("INSERT INTO blobs(hash, text, size, created) VALUES (?1, ?2, ?3, 0)")?;
                put.execute(params!["big", old, old.len() as i64])?;
                put.execute(params!["tiny", "x", 1])
            })
            .await
            .unwrap();
        let (last, packed) = pack_old_blobs(&store, String::new()).await.unwrap();
        assert_eq!((last.as_str(), packed), ("tiny", 1), "one letter does not get smaller");
        assert_eq!(pack_old_blobs(&store, last).await.unwrap(), (String::new(), 0));
        assert_eq!(pack_old_blobs(&store, String::new()).await.unwrap().1, 0, "a second pass finds nothing");
        assert_eq!(blob_get(&store, "big".into()).await.unwrap(), Some(text));
        assert_eq!(blob_get(&store, "tiny".into()).await.unwrap().as_deref(), Some("x"));
        assert!(blob_bytes(&store).await.unwrap() < 200);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods)]
    async fn blob_codec_reads_both_forms_and_stores_a_repeated_big_field_once() {
        let dir = std::env::temp_dir().join(format!("ducky-blob-codec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("ducky.db");
        super::super::migrate::ensure(&db).unwrap();
        let store = Store::open(&db).unwrap();
        // A row from before the codec: plain text, codec 0.
        store.writer.write("test", |conn| conn.execute("INSERT INTO blobs(hash, text, size, created) VALUES ('old', 'plain text', 10, 0)", [])).await.unwrap();
        assert_eq!(blob_get(&store, "old".into()).await.unwrap().as_deref(), Some("plain text"));
        let text = "zipped ".repeat(1000);
        let digest = blob_put(&store, text.clone(), None).await.unwrap();
        assert_eq!(blob_get(&store, digest).await.unwrap(), Some(text));
        assert!(blob_bytes(&store).await.unwrap() < 1000, "7000 bytes of text are stored compressed");

        let script = "print('hi')\n".repeat(678 * 1024 / 12);
        let entries: Vec<Value> = (1..=5).map(|seq| json!({"seq": seq, "path": format!("uefn://epic/execute_tool_script/x-{seq}"), "op": "editor", "outcome": "ok", "editor": {"params": {"script": script}}})).collect();
        run_put(&store, "isle".into(), json!({"run_id": "r", "status": "done", "started": 1.0, "entries": entries})).await.unwrap();
        let (blobs, biggest): (i64, i64) = store
            .readers
            .read(|conn| conn.query_row("SELECT (SELECT count(*) FROM blobs WHERE hash NOT IN ('old')) , (SELECT max(length(doc)) FROM run_entries)", [], |r| Ok((r.get(0)?, r.get(1)?))))
            .await
            .unwrap();
        assert_eq!(blobs, 2, "the 5 scripts are one blob, beside the zipped text");
        assert!(biggest < 1024, "{biggest}");
        let run = run_get(&store, "isle".into(), "r".into()).await.unwrap().unwrap();
        assert_eq!(run["entries"][4]["editor"]["params"]["script"], json!(script));
        // The stub keeps its blob through a sweep; deleting the run frees it.
        sweep_blobs(&store).await.unwrap();
        assert!(run_get(&store, "isle".into(), "r".into()).await.unwrap().is_some_and(|run| run["entries"][0]["editor"]["params"]["script"] == json!(script)));
        run_delete(&store, "isle".into(), "r".into()).await.unwrap();
        sweep_blobs(&store).await.unwrap();
        let left: i64 = store.readers.read(|conn| conn.query_row("SELECT count(*) FROM blobs", [], |r| r.get(0))).await.unwrap();
        assert_eq!(left, 0);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

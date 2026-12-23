//! Settings → General → App Data → Database (`frontend/store_admin.py`): look into and
//! manage `ducky.db`. The page holds no SQL; secret material never leaves here (sealed
//! blobs, encrypted plugin rows and key-looking settings are masked).
#![allow(clippy::disallowed_methods)] // file work runs inside spawn_blocking

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, UNIX_EPOCH};

use regex::Regex;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::api::reports::boot::local_all;
use crate::api::Api;
use crate::store::pyjson::{dumps, int, pystr, truthy};
use crate::store::sealed_file::{is_sealed_file, sealed_for};
use crate::store::sealed_files::Files;
use crate::store::migrate::RESTORE_PENDING_NAME;
use crate::store::{backups, kv, ledger, migrate, now, Store};

type Fields = Map<String, Value>;

/// table, label, group, description, clearable (`TABLES`).
static TABLES: [(&str, &str, &str, &str, bool); 35] = [
    ("folders", "Chat folders", "chats", "Sidebar folders per project.", false),
    ("conversations", "Conversations", "chats", "One row per chat; state JSON holds profile, model and context.", false),
    ("messages", "Messages", "chats", "Every turn, searchable by body text.", false),
    ("message_parts", "Message payloads", "chats", "Large tool results and replies, stored once and compressed.", false),
    ("snapshots", "Prompt snapshots", "chats", "Deduplicated skill and context snapshots chats point at.", false),
    ("settings", "Settings", "settings", "One row per panel setting; absence means default.", false),
    ("secrets", "Secrets", "settings", "API keys and tokens, DPAPI-encrypted per row.", false),
    ("projects", "Projects", "settings", "Recent projects and their slugs.", false),
    ("workspace_state", "Workspace state", "settings", "Window bounds, dock layout, open editor tabs.", false),
    ("plugin_kv", "Plugin cache", "settings", "Per-plugin cache and prefs per account; sensitive rows are encrypted.", false),
    ("plugin_data", "Plugin data", "settings", "Plugin docs and file metadata, per account.", false),
    ("scope_sync", "Sync state", "settings", "Cursor and status per synced scope.", false),
    ("plugin_scopes", "Plugin data scopes", "settings", "Where each plugin's data lives (Local or one shared space), per account.", false),
    ("space_meta", "Shared spaces", "settings", "Per shared space: whether this account may change its workflows, and its web page.", false),
    ("mcp_servers", "MCP servers", "settings", "Nested MCP server blocks (mcp.json is an export).", false),
    ("meta", "Store metadata", "settings", "Import flags, clean-boot counter, integrity history.", false),
    ("runs", "Change runs", "changes", "Agent write runs the Changes tab can revert.", false),
    ("run_entries", "Change entries", "changes", "Per-file before/after within a run.", false),
    ("run_seen", "Seen marks", "changes", "Which changes you have reviewed.", false),
    ("path_index", "Path index", "changes", "Latest change per file.", false),
    ("blobs", "Content blobs", "changes", "Deduplicated file contents for reverts and history.", false),
    ("file_versions", "File history", "changes", "Local undo snapshots of Verse files (newest 100 per file).", true),
    ("watch_index", "Watch index", "changes", "Hashes the external-change watcher compares against.", true),
    ("plans", "Plans", "plans", "Plans and plan templates.", false),
    ("tasks", "Tasks", "plans", "Agent tasks and phases.", false),
    ("memory_entries", "Memory", "plans", "Project memory notes, searchable.", false),
    ("verse_diagnostics", "Verse diagnostics", "verse", "Problems cache per Verse file; rebuilt by the next scan.", true),
    ("digest_files", "Verse digests", "verse", "Indexed digest files (one row per file).", true),
    ("digest_lines", "Digest lines", "verse", "Trigram-searchable digest lines behind search_verse_digest.", true),
    ("events", "Events", "logs", "Errors, activity, crashes, plugin load errors, perf traces.", true),
    ("usage_calls", "Usage ledger", "logs", "Provider calls with tokens and cost (90-day retention).", true),
    ("cache_docs", "Cache documents", "logs", "Model lists, store catalog, skill manifests, perf reports.", true),
    ("captures", "Capture index", "logs", "Screenshots under tool_captures/, pruned by row.", true),
    ("search_docs", "Search index", "search", "Skills, sections, tools and plugin records agents search; rebuilt by itself (plugin records are kept).", true),
    ("search_vecs", "Search vectors", "search", "Meaning vectors for the search index; rebuilt by itself.", true),
];

const GROUPS: [(&str, &str); 7] = [
    ("chats", "Chats"),
    ("settings", "Settings & plugins"),
    ("changes", "Changes & file history"),
    ("plans", "Plans & memory"),
    ("verse", "Verse"),
    ("logs", "Logs & caches"),
    ("search", "Search"),
];

/// `switch.STORES`.
const STORES: [&str; 17] = [
    "settings", "secrets", "projects", "workspace_state", "cache_docs", "plugin_kv", "chats", "ledger", "plans", "memory", "usage", "events", "mcp", "captures",
    "diagnostics", "digests", "automations",
];

const SNAPSHOT_FINGERPRINT_KEY: &str = "snapshot_fingerprint";
const DOTS: &str = "••••••••";

static SENSITIVE_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(key|token|secret|password|credential|cookie)").expect("sensitive key pattern"));

fn table(name: &str) -> Option<&'static (&'static str, &'static str, &'static str, &'static str, bool)> {
    TABLES.iter().find(|row| row.0 == name)
}

/// `switch.use_db`.
fn use_db(store: &str) -> bool {
    let env = |name: String| std::env::var(name).unwrap_or_default().trim().to_lowercase();
    let one = env(format!("DUCKY_STORE_BACKEND_{}", store.to_uppercase()));
    if one.is_empty() {
        env("DUCKY_STORE_BACKEND".into()) != "files"
    } else {
        one != "files"
    }
}

fn failed(error: impl std::fmt::Display) -> Value {
    json!({"ok": false, "error": format!("Error: {error}")})
}

/// `_fmt_meta_json`: a meta value read as JSON, else as it is.
fn meta_json(raw: Option<String>) -> Value {
    raw.map_or(Value::Null, |raw| serde_json::from_str(&raw).unwrap_or(Value::String(raw)))
}

fn mtime(meta: &fs::Metadata) -> f64 {
    meta.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |at| at.as_secs_f64())
}

/// `_walk`: bytes and files under `path` (a file counts as itself).
fn walk(path: &Path) -> (u64, u64) {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => (meta.len(), 1),
        Ok(_) => {
            let mut files = Vec::new();
            crate::store::sealed_file::walk(path, &|_| true, &mut files);
            files.iter().filter_map(|file| fs::metadata(file).ok()).fold((0, 0), |(size, n), meta| (size + meta.len(), n + 1))
        }
        Err(_) => (0, 0),
    }
}

/// The children of `dir`, sorted by name the way Python sorts paths here.
fn sorted_children(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
    let key = |path: &PathBuf| {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if cfg!(windows) {
            name.to_lowercase()
        } else {
            name
        }
    };
    found.sort_by_key(key);
    found
}

/// Snapshots and `legacy/`, read from the folder (they show when the database won't open).
fn on_disk(root: &Path) -> (Vec<Value>, Value) {
    let mut found: Vec<(PathBuf, fs::Metadata)> = fs::read_dir(root.join("snapshots"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("ducky-") && name.ends_with(".db")
        })
        .filter_map(|path| fs::metadata(&path).ok().map(|meta| (path, meta)))
        .collect();
    found.sort_by(|a, b| mtime(&b.1).total_cmp(&mtime(&a.1)));
    let snapshots = found
        .iter()
        .map(|(path, meta)| json!({"name": path.file_name().unwrap_or_default().to_string_lossy(), "bytes": meta.len(), "ts": mtime(meta), "sealed": is_sealed_file(path)}))
        .collect();
    let legacy_dir = root.join("legacy");
    if !legacy_dir.is_dir() {
        return (snapshots, Value::Null);
    }
    let (mut total_bytes, mut total_files, mut stores) = (0, 0, Vec::new());
    for child in sorted_children(&legacy_dir) {
        let (size, files) = walk(&child);
        total_bytes += size;
        total_files += files;
        stores.push(json!({"name": child.file_name().unwrap_or_default().to_string_lossy(), "bytes": size, "files": files}));
    }
    (snapshots, json!({"rel": "legacy", "bytes": total_bytes, "files": total_files, "stores": stores}))
}

/// What the database says about itself: the overview's fields read in one go.
fn read_db(conn: &Connection) -> rusqlite::Result<Fields> {
    let pragma = |name: &str| conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get_ref(0).map(cell));
    let meta = |key: &str| conn.query_row("SELECT value FROM meta WHERE key=?1", [key], |row| row.get::<_, Option<String>>(0)).optional().map(Option::flatten);
    let mut out = Fields::new();
    out.insert("schema_version".into(), migrate::user_version(conn)?.into());
    out.insert("page_size".into(), pragma("page_size")?);
    out.insert("journal_mode".into(), pystr(&pragma("journal_mode")?).into());
    let groups = |id: &str| GROUPS.iter().find(|group| group.0 == id).map_or("", |group| group.1);
    let tables: Vec<Value> = TABLES
        .iter()
        .map(|(name, label, group, description, clearable)| {
            let rows = conn.query_row(&format!("SELECT count(*) FROM {name}"), [], |row| row.get::<_, i64>(0)).unwrap_or(-1);
            json!({"name": name, "label": label, "group": group, "group_label": groups(group), "description": description, "rows": rows, "clearable": clearable})
        })
        .collect();
    out.insert("tables".into(), tables.into());
    out.insert("integrity".into(), meta_json(meta("last_integrity")?));
    out.insert("last_restore".into(), meta("last_restore")?.map_or(Value::Null, Value::String));
    let boots = meta("clean_boots")?.filter(|boots| !boots.is_empty()).map_or(Ok(0), |boots| boots.trim().parse::<i64>().map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e))))?;
    out.insert("clean_boots".into(), boots.into());
    let mut query = conn.prepare("SELECT key, value, updated FROM meta WHERE key LIKE 'imported:%' ORDER BY updated")?;
    let importers = query
        .query_map([], |row| {
            let key: String = row.get(0)?;
            let ts = row.get::<_, Option<f64>>(2)?.unwrap_or(0.0);
            Ok(json!({"name": key.strip_prefix("imported:").unwrap_or(&key), "report": meta_json(row.get(1)?), "ts": ts}))
        })?
        .collect::<rusqlite::Result<Vec<Value>>>()?;
    out.insert("importers".into(), importers.into());
    Ok(out)
}

/// `overview`: the Database card.
pub async fn store_overview(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let root = api.repos.data_dir().to_path_buf();
    let path = root.join("ducky.db");
    let backends: Fields = STORES.iter().map(|store| (store.to_string(), json!(if use_db(store) { "rows" } else { "files" }))).collect();
    let mut out = json!({
        "path": path.to_string_lossy(), "exists": path.exists(), "sqlite_version": rusqlite::version(), "backends": backends,
        "size_bytes": 0, "wal_bytes": 0, "schema_version": 0, "head_version": migrate::head(), "tables": [], "snapshots": [], "legacy": null,
        "importers": [], "integrity": null, "last_restore": null, "restore_pending": root.join(RESTORE_PENDING_NAME).exists(), "clean_boots": 0,
        "clean_boots_needed": 3, "error": "",
    });
    if !use_db("settings") {
        out["error"] = "The row store is switched off (DUCKY_STORE_BACKEND=files).".into();
        return Ok(out);
    }
    let size = |name: &str| fs::metadata(root.join(name)).map_or(0, |meta| meta.len());
    match api.repos.store().await {
        Ok(store) => match store.readers.read(read_db).await {
            Ok(read) => {
                out["size_bytes"] = size("ducky.db").into();
                out["wal_bytes"] = size("ducky.db-wal").into();
                if let Some(map) = out.as_object_mut() {
                    map.extend(read);
                }
            }
            Err(error) => out["error"] = format!("Error: {}", error.0).into(),
        },
        Err(error) => out["error"] = format!("Error: {}", error.0).into(),
    }
    // Asked again: opening a database that could not open until now puts a staged backup in place.
    out["restore_pending"] = root.join(RESTORE_PENDING_NAME).exists().into();
    let (snapshots, legacy) = tokio::task::spawn_blocking(move || on_disk(&root)).await.map_err(|e| e.to_string())?;
    out["snapshots"] = snapshots.into();
    out["legacy"] = legacy;
    Ok(out)
}

/// A cell as Python's sqlite3 reads it; bytes as `<n bytes>` (`_mask_row` shows no more).
fn cell(value: ValueRef) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => n.into(),
        ValueRef::Real(n) => n.into(),
        ValueRef::Text(text) => String::from_utf8_lossy(text).into_owned().into(),
        ValueRef::Blob(bytes) => format!("<{} bytes>", bytes.len()).into(),
    }
}

/// `_mask_row`.
fn mask(table: &str, columns: &[String], cells: Vec<Value>, blobs: &[bool]) -> Fields {
    let row: Fields = columns.iter().cloned().zip(cells).collect();
    let hidden = |value: &Value, dots: &str| if truthy(value) { Value::from(dots) } else { value.clone() };
    let mut out = Fields::new();
    for (at, column) in columns.iter().enumerate() {
        let value = &row[column];
        let shown = if blobs[at] {
            value.clone()
        } else if table == "secrets" && column != "name" {
            hidden(value, DOTS)
        } else if column == "value" && ((table == "plugin_kv" && row.get("encrypted").is_some_and(truthy)) || table == "plugin_data") {
            hidden(value, "•••••••• (encrypted)")
        } else if table == "settings" && column == "value" && SENSITIVE_KEY.is_match(&pystr(row.get("key").unwrap_or(&Value::Null))) {
            if value.is_null() || value == "" || value == "null" { value.clone() } else { DOTS.into() }
        } else if let Some(text) = value.as_str().filter(|text| text.chars().count() > 400) {
            let kept: String = text.chars().take(400).collect();
            format!("{kept}… (+{} chars)", text.chars().count() - 400).into()
        } else {
            value.clone()
        };
        out.insert(column.clone(), shown);
    }
    out
}

/// `(columns, masked rows)` of `sql`.
fn masked_rows(conn: &Connection, table: &str, sql: &str, params: impl rusqlite::Params) -> rusqlite::Result<(Vec<String>, Vec<Fields>)> {
    let mut query = conn.prepare(sql)?;
    let columns: Vec<String> = query.column_names().map(str::to_string).collect();
    let width = columns.len();
    let mut rows = query.query(params)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let refs: Vec<ValueRef> = (0..width).map(|at| row.get_ref(at)).collect::<rusqlite::Result<_>>()?;
        let blobs: Vec<bool> = refs.iter().map(|value| matches!(value, ValueRef::Blob(_))).collect();
        out.push(mask(table, &columns, refs.into_iter().map(cell).collect(), &blobs));
    }
    Ok((columns, out))
}

pub async fn store_table_preview(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let name = args.get("table").filter(|value| truthy(value)).map(pystr).unwrap_or_default();
    if table(&name).is_none() {
        return Ok(json!({"ok": false, "error": format!("unknown table: {name}"), "columns": [], "rows": [], "total": 0}));
    }
    let number = |key: &str, or: i64| args.get(key).filter(|value| truthy(value)).map_or(or, int);
    let (limit, offset) = (number("limit", 50).clamp(1, 500), number("offset", 0).max(0));
    let store = api.repos.store().await.map_err(|e| e.0)?;
    let read = name.clone();
    let (total, (columns, rows)) = store
        .readers
        .read(move |conn| {
            let total: i64 = conn.query_row(&format!("SELECT count(*) FROM {read}"), [], |row| row.get(0))?;
            Ok((total, masked_rows(conn, &read, &format!("SELECT * FROM {read} LIMIT ?1 OFFSET ?2"), (limit, offset))?))
        })
        .await
        .map_err(|e| e.0)?;
    Ok(json!({"ok": true, "table": name, "columns": columns, "rows": rows, "total": total, "offset": offset, "limit": limit}))
}

// ------------------------------------------------------------------------ actions

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f).await.map_err(|e| e.to_string())
}

async fn check(store: &Store) -> Result<Value, String> {
    let result: String = store.readers.read(|conn| conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))).await.map_err(|e| e.0)?;
    kv::meta_set(store, "last_integrity".into(), dumps(&json!({"result": result, "ts": now()}))).await.map_err(|e| e.0)?;
    Ok(json!({"ok": result == "ok", "result": result}))
}

fn vacuum(path: PathBuf) -> rusqlite::Result<Value> {
    let before = fs::metadata(&path).map_or(0, |meta| meta.len());
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.execute_batch("VACUUM")?;
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    Ok(json!({"ok": true, "before": before, "after": fs::metadata(&path).map_or(0, |meta| meta.len())}))
}

/// `stage_restore`: put a snapshot beside the database; the next start swaps it in
/// (`migrate::ensure`). A plain one needs no open store: the person restores a backup
/// exactly when ducky.db won't open.
async fn stage_restore(api: &Api, name: &str) -> Result<Value, String> {
    let root = api.repos.data_dir().to_path_buf();
    let file = Path::new(name).file_name().map(|file| file.to_string_lossy().into_owned()).unwrap_or_default();
    let src = root.join("snapshots").join(&file);
    if !src.is_file() || !file.starts_with("ducky-") || !file.ends_with(".db") {
        return Ok(json!({"ok": false, "error": "unknown snapshot"}));
    }
    let pending = root.join(RESTORE_PENDING_NAME);
    let owner = {
        let src = src.clone();
        blocking(move || sealed_for(&src)).await?
    };
    // A sealed copy is opened to the pending file first, then checked there.
    if owner.is_some() {
        let store = api.repos.store().await.map_err(|e| e.0)?;
        let who = api.repos.who().await.map_err(|e| e.0)?;
        let files = Files { store, root: &root };
        if let Err(error) = files.open_to(src.clone(), pending.clone(), None, &who).await {
            return Ok(json!({"ok": false, "error": error.0}));
        }
    }
    let staged = pending.clone();
    let from = file.clone();
    let checked = blocking(move || -> rusqlite::Result<String> {
        let checked = if owner.is_some() { &staged } else { &src };
        let result: String = Connection::open_with_flags(checked, OpenFlags::SQLITE_OPEN_READ_ONLY)?.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if result != "ok" {
            return Ok(result);
        }
        if owner.is_none() {
            fs::copy(&src, &staged).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        }
        let conn = Connection::open(&staged)?;
        if let Some(owner) = &owner {
            conn.execute("INSERT OR REPLACE INTO meta(key, value, updated) VALUES ('rows_claimed_by', ?1, ?2)", (owner, now()))?;
        }
        // The start that swaps it in names the snapshot on the Database tab.
        conn.execute("INSERT OR REPLACE INTO meta(key, value, updated) VALUES (?1, ?2, ?3)", (migrate::RESTORE_FROM_KEY, &from, now()))?;
        Ok(result)
    })
    .await?
    .map_err(|e| format!("Error: {e}"))?;
    if checked != "ok" {
        let _ = fs::remove_file(&pending);
        return Ok(json!({"ok": false, "error": format!("snapshot fails integrity_check: {checked}")}));
    }
    Ok(json!({"ok": true, "staged": file, "restart_required": true}))
}

fn cancel_restore(root: &Path) -> Value {
    match fs::remove_file(root.join(RESTORE_PENDING_NAME)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => failed(error),
        _ => json!({"ok": true}),
    }
}

fn delete_snapshot(root: &Path, name: &str) -> Value {
    let file = Path::new(name).file_name().map(|file| file.to_string_lossy().into_owned()).unwrap_or_default();
    let target = root.join("snapshots").join(&file);
    if !target.is_file() || !file.starts_with("ducky-") {
        return json!({"ok": false, "error": "unknown snapshot"});
    }
    match fs::remove_file(target) {
        Ok(()) => json!({"ok": true}),
        Err(error) => failed(error),
    }
}

/// `_clear_table`.
/// ponytail: Python also drops its in-process digest and diagnostics caches; this backend
/// reads both from the table, so emptying it is the whole job.
async fn clear_table(api: &Api, store: &Store, name: &str) -> Result<Value, String> {
    if !table(name).is_some_and(|row| row.4) {
        return Ok(json!({"ok": false, "error": "not clearable"}));
    }
    let name = name.to_string();
    let captures = api.repos.data_dir().join("tool_captures");
    let (removed, names) = store
        .writer
        .write("store_admin::clear_table", {
            let name = name.clone();
            move |conn| {
                let mut names: Vec<String> = Vec::new();
                if name == "captures" {
                    names = conn.prepare("SELECT filename FROM captures")?.query_map([], |row| row.get_ref(0).map(|value| pystr(&cell(value))))?.collect::<rusqlite::Result<_>>()?;
                }
                if name == "digest_files" {
                    conn.execute("DELETE FROM digest_lines", [])?;
                }
                if name == "search_docs" || name == "search_vecs" {
                    // Forget what was indexed so the next refresh rebuilds every source.
                    conn.execute("DELETE FROM search_state", [])?;
                }
                let removed = if name == "search_docs" {
                    // Plugin records have no other source: kept, their vectors re-made.
                    conn.execute("DELETE FROM search_vecs WHERE doc_id IN (SELECT id FROM search_docs WHERE kind='record')", [])?;
                    let removed = conn.execute("DELETE FROM search_docs WHERE kind != 'record'", [])?;
                    conn.execute("INSERT INTO search_fts(search_fts) VALUES ('rebuild')", [])?;
                    removed
                } else {
                    conn.execute(&format!("DELETE FROM {name}"), [])?
                };
                Ok((removed, names))
            }
        })
        .await
        .map_err(|e| e.0)?;
    let removed_files = blocking(move || names.iter().filter(|file| fs::remove_file(captures.join(file)).is_ok()).count()).await?;
    if name == "search_docs" || name == "search_vecs" {
        crate::search::indexer::request_refresh(&api.repos);
    }
    Ok(json!({"ok": true, "removed": removed, "removed_files": removed_files}))
}

/// `export_table`: the whole table as JSON lines under `exports/`, masked.
async fn export_table(api: &Api, store: &Store, name: &str) -> Result<Value, String> {
    if table(name).is_none() {
        return Ok(json!({"ok": false, "error": format!("unknown table: {name}")}));
    }
    let (read, root) = (name.to_string(), api.repos.data_dir().to_path_buf());
    let (_, rows) = store.readers.read(move |conn| masked_rows(conn, &read, &format!("SELECT * FROM {read}"), [])).await.map_err(|e| e.0)?;
    let name = name.to_string();
    blocking(move || {
        let dir = root.join("exports");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let stamp = local_all("%Y%m%d-%H%M%S", &[now()]).pop().unwrap_or_default();
        let target = dir.join(format!("{name}-{stamp}.jsonl"));
        let text: String = rows.iter().map(|row| format!("{}\n", dumps(&Value::Object(row.clone())))).collect();
        fs::write(&target, text).map_err(|e| e.to_string())?;
        Ok::<_, String>(json!({"ok": true, "path": target.to_string_lossy(), "rows": rows.len()}))
    })
    .await?
}

fn retire_legacy(root: &Path) -> Value {
    let legacy = root.join("legacy");
    if !legacy.is_dir() {
        return json!({"ok": true, "removed": 0});
    }
    let (size, files) = walk(&legacy);
    let _ = fs::remove_dir_all(&legacy);
    if legacy.exists() {
        return json!({"ok": false, "error": "some legacy files are in use; try again after a restart"});
    }
    json!({"ok": true, "removed": files, "bytes": size})
}

async fn run(api: &Arc<Api>, name: &str, arg: &str) -> Result<Value, String> {
    let root = api.repos.data_dir().to_path_buf();
    // Folder work first: these answer while ducky.db can't open, which is when they are needed.
    match name {
        "restore" => return stage_restore(api, arg).await,
        "cancel_restore" => return blocking(move || cancel_restore(&root)).await,
        "delete_snapshot" => {
            let arg = arg.to_string();
            return blocking(move || delete_snapshot(&root, &arg)).await;
        }
        "retire_legacy" => return blocking(move || retire_legacy(&root)).await,
        _ => {}
    }
    let store = api.repos.store().await.map_err(|e| e.0)?;
    Ok(match name {
        "check" => check(store).await?,
        "vacuum" => blocking(move || vacuum(root.join("ducky.db"))).await?.map_err(|e| format!("Error: {e}"))?,
        "snapshot" => {
            let named = blocking(move || backups::snapshot(&root, "manual")).await?.map_err(|e| e.0)?;
            kv::meta_set(store, SNAPSHOT_FINGERPRINT_KEY.into(), dumps(&named)).await.map_err(|e| e.0)?;
            json!({"ok": true, "snapshot": named["name"]})
        }
        "clear_table" => clear_table(api, store, arg).await?,
        "export_table" => export_table(api, store, arg).await?,
        "sweep_blobs" => json!({"ok": true, "removed": ledger::sweep_blobs(store).await.map_err(|e| e.0)?}),
        "import_now" => json!({"ok": true, "reports": crate::api::maintenance::import_legacy_stores(api).await?}),
        "optimize" => {
            store
                .writer
                .write("store_admin::optimize", |conn| {
                    conn.query_row("PRAGMA optimize", [], |_| Ok(())).optional()?;
                    for fts in ["message_fts", "memory_fts", "digest_fts"] {
                        let _ = conn.execute(&format!("INSERT INTO {fts}({fts}) VALUES('optimize')"), []);
                    }
                    Ok(())
                })
                .await
                .map_err(|e| e.0)?;
            json!({"ok": true})
        }
        _ => json!({"ok": false, "error": format!("unknown action: {name}")}),
    })
}

/// `action`: every change the Database tab makes. A failure is an answer, never an error.
pub async fn store_action(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let said = |key: &str| args.get(key).filter(|value| truthy(value)).map(pystr).unwrap_or_default();
    Ok(run(&api, &said("action"), &said("arg")).await.unwrap_or_else(|error| json!({"ok": false, "error": if error.starts_with("Error: ") { error } else { format!("Error: {error}") }})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::http::Repos;

    fn act(action: &str, arg: &str) -> Fields {
        Fields::from_iter([("action".to_string(), json!(action)), ("arg".to_string(), json!(arg))])
    }

    #[tokio::test]
    async fn a_backup_is_staged_cancelled_and_put_in_place_while_the_database_cannot_open() {
        let dir = std::env::temp_dir().join(format!("ducky-store-admin-{}", crate::api::uuid4()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("ducky.db");
        migrate::ensure(&db).unwrap();
        let snapshot = {
            let conn = Connection::open(&db).unwrap();
            conn.execute("INSERT INTO meta(key, value, updated) VALUES ('which', 'backup', 0)", []).unwrap();
            let snapshot = migrate::vacuum_into(&conn, &dir, "-daily").unwrap();
            // Only a newer app opens the file now: this one is locked out of it.
            conn.pragma_update(None, "user_version", migrate::head() + 1).unwrap();
            snapshot
        };
        let name = snapshot.file_name().unwrap().to_string_lossy().into_owned();
        let pending = dir.join(RESTORE_PENDING_NAME);
        let api = Api::new(Arc::new(Repos::new(dir.clone())), Default::default());
        assert!(api.repos.store().await.is_err());

        let staged = store_action(Arc::clone(&api), act("restore", &name)).await.unwrap();
        assert!(staged["ok"] == true && pending.is_file(), "{staged}");
        let cancelled = store_action(Arc::clone(&api), act("cancel_restore", "")).await.unwrap();
        assert!(cancelled["ok"] == true && !pending.exists(), "{cancelled}");
        assert_eq!(store_action(Arc::clone(&api), act("cancel_restore", "")).await.unwrap()["ok"], true, "nothing staged is not a failure");
        let overview = store_overview(Arc::clone(&api), Fields::new()).await.unwrap();
        assert!(overview["restore_pending"] == false && overview["snapshots"][0]["name"] == name.as_str(), "{overview}");
        assert!(overview["error"].as_str().is_some_and(|error| error.contains("newer")), "{overview}");

        // Staged again: the next open, here the tab's own, puts it in place, and the same answer
        // names it and no longer asks for a restart.
        assert_eq!(store_action(Arc::clone(&api), act("restore", &name)).await.unwrap()["ok"], true);
        let overview = store_overview(Arc::clone(&api), Fields::new()).await.unwrap();
        assert!(overview["last_restore"].as_str().is_some_and(|note| note.starts_with(&format!("{name}: restored as asked"))), "{overview}");
        assert!(overview["restore_pending"] == false && overview["error"] == "", "{overview}");
        let store = api.repos.store().await.unwrap();
        let which: String = store.readers.read(|conn| conn.query_row("SELECT value FROM meta WHERE key='which'", [], |row| row.get(0))).await.unwrap();
        assert_eq!(which, "backup");

        // The database is open now: a staged backup waits for the next start and can be cancelled.
        assert_eq!(store_action(Arc::clone(&api), act("restore", &name)).await.unwrap()["ok"], true);
        assert_eq!(store_overview(Arc::clone(&api), Fields::new()).await.unwrap()["restore_pending"], true);
        assert_eq!(store_action(Arc::clone(&api), act("cancel_restore", "")).await.unwrap()["ok"], true);
        assert_eq!(store_overview(Arc::clone(&api), Fields::new()).await.unwrap()["restore_pending"], false);
        drop(api);
        let _ = fs::remove_dir_all(&dir);
    }
}

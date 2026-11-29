//! Phase 3 (`importers/phase3.py`): `changesets/<slug>/` (runs, index, blobs,
//! human_index) and `file_history/<slug>/<path>/<id>.json`. Every run is read back and
//! compared; sources move under `legacy/`.
#![allow(clippy::disallowed_methods)] // every file call below runs inside `blocking`

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::{children, has_ext, read_json, sort_key, stem, to_legacy, walk_files, with_ext};
use crate::store::history::{self, File, Version};
use crate::store::ledger;
use crate::store::pyjson::{py_eq, pystr, truthy};
use crate::store::{blocking, Error, Result, Store};

/// `history.ATTRIBUTION`: who made a version.
const ATTRIBUTION: [&str; 9] = ["source", "run_id", "conv_id", "profile_id", "ducky_name", "model", "tool", "group_id", "coding_agent"];

fn bump(report: &mut Value, key: &str, by: usize) {
    report[key] = json!(report[key].as_u64().unwrap_or(0) + by as u64);
}

/// `int(value or default)` for a JSON number or numeric text.
fn int_or(value: &Value, default: i64) -> i64 {
    let n = match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    };
    n.filter(|n| *n != 0).unwrap_or(default)
}

/// One ledger folder as read from disk: blobs (`None` = unreadable), runs, index, human index.
struct LedgerDir {
    blobs: Vec<(String, Option<String>)>,
    runs: Vec<Option<Value>>,
    index: Option<Value>,
    human: Option<Value>,
}

fn read_ledger_dir(dir: &Path) -> LedgerDir {
    let blobs = with_ext(&dir.join("blobs"), "txt").into_iter().map(|b| (stem(&b), std::fs::read_to_string(&b).ok())).collect();
    let runs = with_ext(&dir.join("runs"), "json").into_iter().map(|r| read_json(&r)).collect();
    LedgerDir { blobs, runs, index: read_json(&dir.join("index.json")), human: read_json(&dir.join("human_index.json")) }
}

async fn import_ledger_dir(store: &Store, root: &Path, project_dir: PathBuf, report: &mut Value) -> Result<()> {
    let slug = project_dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    bump(report, "ledgers", 1);
    let dir = project_dir.clone();
    let found = blocking(move || Ok(read_ledger_dir(&dir))).await?;
    for (digest, text) in found.blobs {
        match text {
            Some(text) => {
                ledger::blob_put(store, text, Some(digest)).await?;
                bump(report, "blobs", 1);
            }
            None => bump(report, "skipped_unreadable", 1),
        }
    }
    for run in found.runs {
        let Some(mut run) = run.filter(|r| r.is_object() && truthy(&r["run_id"])) else {
            bump(report, "skipped_unreadable", 1);
            continue;
        };
        let rid = pystr(&run["run_id"]);
        run["run_id"] = json!(rid);
        if ledger::run_get(store, slug.clone(), rid.clone()).await?.is_some() {
            if let Some(collisions) = report["run_id_collisions"].as_array_mut() {
                collisions.push(json!(format!("{slug}/{rid}")));
            }
        }
        ledger::run_put(store, slug.clone(), run.clone()).await?;
        let back = ledger::run_get(store, slug.clone(), rid.clone()).await?.ok_or_else(|| Error(format!("ledger import verification failed: {slug}/{rid}")))?;
        for key in ["entries", "seen", "status", "conv_id", "archived"] {
            if !py_eq(back.get(key).unwrap_or(&Value::Null), run.get(key).unwrap_or(&Value::Null)) {
                return Err(Error(format!("ledger import verification failed: {slug}/{rid} {key}")));
            }
        }
        bump(report, "runs", 1);
        bump(report, "entries", run["entries"].as_array().map_or(0, Vec::len));
    }
    if let Some(Value::Object(index)) = found.index {
        let n = index.len();
        ledger::index_replace(store, slug.clone(), index.into_iter().filter(|(_, v)| v.is_object()).collect()).await?;
        bump(report, "index_paths", n);
    }
    if let Some(Value::Object(human)) = found.human {
        let mut seen = Map::new();
        for (key, value) in human {
            let hash = if value.is_object() { &value["hash"] } else { &value };
            let digest = if truthy(hash) { pystr(hash) } else { String::new() };
            if !key.is_empty() && !digest.is_empty() {
                seen.insert(key, json!(digest));
            }
        }
        let n = seen.len();
        ledger::watch_replace(store, slug, seen).await?;
        bump(report, "watch_paths", n);
    }
    to_legacy(root, project_dir, "changesets").await
}

/// Every `*.json` under `dir`, sorted, with its parsed document.
fn history_files(dir: &Path) -> Vec<(PathBuf, Option<Value>)> {
    let mut files = Vec::new();
    walk_files(dir, &mut files);
    files.retain(|f| has_ext(f, "json"));
    files.sort_by_key(|f| sort_key(f));
    files.into_iter().map(|f| (f.clone(), read_json(&f))).collect()
}

async fn import_history_dir(store: &Store, root: &Path, project_dir: PathBuf, report: &mut Value) -> Result<()> {
    let slug = project_dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let dir = project_dir.clone();
    for (entry_path, data) in blocking(move || Ok(history_files(&dir))).await? {
        let Some(data) = data.filter(|d| d["content"].is_string()) else {
            bump(report, "skipped_unreadable", 1);
            continue;
        };
        let rel = if truthy(&data["path"]) {
            pystr(&data["path"])
        } else {
            let parent = entry_path.parent().and_then(|p| p.strip_prefix(&project_dir).ok()).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
            if parent.is_empty() { ".".into() } else { parent }
        };
        let entry_id = if truthy(&data["id"]) { pystr(&data["id"]) } else { stem(&entry_path) };
        let content = data["content"].as_str().unwrap_or_default().to_string();
        let attribution: Map<String, Value> = ATTRIBUTION.iter().filter(|k| data[**k].is_string()).map(|k| (k.to_string(), data[*k].clone())).collect();
        let file = File { project_id: slug.clone(), path: rel.clone() };
        let version = Version {
            entry_id: entry_id.clone(),
            content: content.clone(),
            preview: if truthy(&data["preview"]) { pystr(&data["preview"]) } else { String::new() },
            saved_at: int_or(&data["saved_at"], 0),
            attribution: Value::Object(attribution),
            schema_version: int_or(&data["schema_version"], 1),
            content_hash: None,
        };
        history::put(store, file.clone(), version).await?;
        if history::content(store, file, entry_id.clone()).await?.as_deref() != Some(content.as_str()) {
            return Err(Error(format!("history import verification failed: {slug}/{rel}/{entry_id}")));
        }
        bump(report, "versions", 1);
    }
    to_legacy(root, project_dir, "file_history").await
}

pub async fn import_ledger_and_history(store: &Store, root: &Path) -> Result<Value> {
    let mut report = json!({
        "ledgers": 0, "runs": 0, "entries": 0, "blobs": 0, "index_paths": 0, "watch_paths": 0,
        "versions": 0, "skipped_unreadable": 0, "run_id_collisions": [],
    });
    let at = root.to_path_buf();
    let (ledgers, histories) = blocking(move || {
        let dirs = |name: &str| children(&at.join(name)).into_iter().filter(|p| p.is_dir()).collect::<Vec<_>>();
        Ok((dirs("changesets"), dirs("file_history")))
    })
    .await?;
    for dir in ledgers {
        import_ledger_dir(store, root, dir, &mut report).await?;
    }
    for dir in histories {
        import_history_dir(store, root, dir, &mut report).await?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ints_follow_python_or_default() {
        assert_eq!(int_or(&json!(12.9), 0), 12);
        assert_eq!(int_or(&json!("7"), 0), 7);
        assert_eq!(int_or(&json!(0), 1), 1);
        assert_eq!(int_or(&Value::Null, 1), 1);
    }
}

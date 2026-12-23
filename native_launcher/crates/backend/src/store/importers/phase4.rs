//! Phase 4 (`importers/phase4.py`): plan templates, project memory, the usage ledger and
//! the rolling JSONL logs (once per database), and the per-project fold of
//! `<project>/.ducky/plans` and `.ducky/tasks` (once per project), which moves task
//! artifacts under App Data so the island keeps no side files.
#![allow(clippy::disallowed_methods)] // every file call below runs inside `blocking`

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::{children, copy_tree, jsonl_rows, lift_content_dot_ducky, read_json, stem, to_legacy, with_ext, IMPORTING};
use crate::agent::plans::tree::normalize_doc;
use crate::api::project_paths::project_slug;
use crate::store::memory::{self, Entry};
use crate::store::pyjson::{dumps, pystr, truthy};
use crate::store::{blocking, events, kv, plans, usage, Result, Store};

// --------------------------------------------------------------------------- templates

pub async fn import_templates(store: &Store, root: &Path) -> Result<Value> {
    let directory = root.join("plan_templates");
    let dir = directory.clone();
    let Some(found) = blocking(move || Ok(dir.is_dir().then(|| with_ext(&dir, "json").into_iter().map(|p| (stem(&p), read_json(&p))).collect::<Vec<_>>()))).await? else {
        return Ok(json!({"templates": 0}));
    };
    let mut n = 0;
    for (name, data) in found {
        let Some(data) = data.filter(Value::is_object) else { continue };
        let doc = normalize_doc(&data, "template");
        let tid = if truthy(doc.get("id").unwrap_or(&Value::Null)) { pystr(&doc["id"]) } else { name };
        let tid = tid.trim().to_string();
        if !tid.is_empty() {
            plans::plan_put(store, plans::TEMPLATE_PROJECT.into(), tid, "template".into(), Value::Object(doc)).await?;
            n += 1;
        }
    }
    to_legacy(root, directory, "plan_templates").await?;
    Ok(json!({"templates": n}))
}

// --------------------------------------------------------------------------- memory

const PRIVATE_PREFIX: &str = "private:";
const MAX_DESCRIPTION_CHARS: usize = 140;

/// `project._parse_entry`: `--- key: value ---` frontmatter, then the body.
fn parse_entry(text: &str) -> (Map<String, Value>, String) {
    let mut meta = Map::new();
    let mut body = text;
    if text.starts_with("---") {
        let parts: Vec<&str> = text.splitn(3, "---").collect();
        if parts.len() == 3 {
            for line in parts[1].lines() {
                if let Some((key, value)) = line.split_once(':') {
                    meta.insert(key.trim().to_string(), json!(value.trim()));
                }
            }
            body = parts[2].trim_start_matches('\n');
        }
    }
    (meta, body.to_string())
}

/// `project._default_description`: the first non-empty line without its `#`/`-` marks.
fn default_description(body: &str) -> String {
    body.lines()
        .map(|line| line.trim().trim_start_matches(['#', '-', ' ']).trim())
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(MAX_DESCRIPTION_CHARS).collect())
        .unwrap_or_default()
}

/// `project.is_true`.
fn is_true(value: &Value) -> bool {
    let text = if truthy(value) { pystr(value) } else { String::new() };
    ["true", "yes", "1"].contains(&text.trim().to_lowercase().as_str())
}

fn entry_of(name: String, text: &str) -> Entry {
    let (meta, body) = parse_entry(text);
    let field = |key: &str| meta.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let description = Some(field("description")).filter(|d| !d.is_empty()).unwrap_or_else(|| default_description(&body));
    let author = field("author");
    let author = if is_true(meta.get("private").unwrap_or(&Value::Null)) { format!("{PRIVATE_PREFIX}{author}") } else { author };
    Entry { name, description, author, updated: field("updated"), body: body.trim().to_string() }
}

/// `(project id, entries)` of `memory/projects/`, in the order Python reads them.
fn memory_files(base: &Path) -> Vec<(String, Vec<Entry>)> {
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    let mut out = Vec::new();
    for project_dir in children(base).into_iter().filter(|p| p.is_dir()) {
        let pid = project_dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let mut entries = Vec::new();
        for path in with_ext(&project_dir, "md") {
            entries.extend(read(&path).map(|t| entry_of(stem(&path), &t)));
        }
        for sub_dir in children(&project_dir).into_iter().filter(|p| p.is_dir()) {
            let sub = sub_dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
            entries.extend(read(&sub_dir.join("MEMORY.md")).map(|t| entry_of(sub.clone(), &t)));
            for path in with_ext(&sub_dir, "md").into_iter().filter(|p| p.file_name().is_some_and(|n| n != "MEMORY.md")) {
                entries.extend(read(&path).map(|t| entry_of(format!("{sub}/{}", stem(&path)), &t)));
            }
        }
        out.push((pid, entries));
    }
    out
}

pub async fn import_memory(store: &Store, root: &Path) -> Result<Value> {
    let base = root.join("memory").join("projects");
    let Some(found) = blocking(move || Ok(base.is_dir().then(|| memory_files(&base)))).await? else {
        return Ok(json!({"projects": 0, "entries": 0}));
    };
    let (projects, mut entries) = (found.len(), 0);
    for (pid, rows) in found {
        for entry in rows {
            memory::put(store, pid.clone(), entry).await?;
            entries += 1;
        }
    }
    to_legacy(root, root.join("memory"), "memory").await?;
    Ok(json!({"projects": projects, "entries": entries}))
}

// --------------------------------------------------------------------------- usage

/// `usage.COLUMNS`.
const USAGE_COLUMNS: [&str; 11] =
    ["ts", "provider", "model", "input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens", "conv_id", "agent", "ducky_label", "cost_usd"];

/// `float(value or 0.0)` for a JSON number or numeric text.
fn number(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse().unwrap_or(0.0),
        Value::Bool(b) => f64::from(u8::from(*b)),
        _ => 0.0,
    }
}

/// One legacy usage line as its row, or None without a provider.
fn usage_row(row: &Value) -> Option<Value> {
    if !truthy(&row["provider"]) {
        return None;
    }
    let mut entry: Map<String, Value> = USAGE_COLUMNS.iter().map(|c| (c.to_string(), row[*c].clone())).collect();
    for c in ["input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens"] {
        entry.insert(c.into(), json!(number(&row[c]).trunc() as i64));
    }
    entry.insert("ts".into(), json!(number(&row["ts"])));
    for c in ["provider", "model", "conv_id", "agent", "ducky_label"] {
        entry.insert(c.into(), json!(if truthy(&row[c]) { pystr(&row[c]) } else { String::new() }));
    }
    Some(Value::Object(entry))
}

pub async fn import_usage(store: &Store, root: &Path) -> Result<Value> {
    let path = root.join("provider_usage.jsonl");
    let p = path.clone();
    let Some(rows) = blocking(move || Ok(p.is_file().then(|| jsonl_rows(&p)))).await? else {
        return Ok(json!({"rows": 0}));
    };
    let mut n = 0;
    for entry in rows.iter().filter_map(usage_row) {
        usage::insert(store, entry, None).await?;
        n += 1;
    }
    to_legacy(root, path, "usage").await?;
    Ok(json!({"rows": n}))
}

// --------------------------------------------------------------------------- events

/// The old log files and their row kinds; structured rows keep the whole line.
const LOG_KINDS: [(&str, &str, bool); 4] = [
    ("errors.jsonl", "error", false),
    ("activity.jsonl", "activity", false),
    ("agent_crashes.jsonl", "agent_crash", true),
    ("verse_error_stats.jsonl", "verse_stat", true),
];

pub async fn import_logs(store: &Store, root: &Path) -> Result<Value> {
    let mut report = Map::new();
    for (name, kind, structured) in LOG_KINDS {
        let path = root.join(name);
        let p = path.clone();
        let Some(rows) = blocking(move || Ok(p.is_file().then(|| jsonl_rows(&p)))).await? else { continue };
        let n = rows.len();
        let pick = |r: Value| if structured { json!({"ts": r["ts"], "payload": r}) } else { json!({"ts": r["ts"], "source": r["source"], "message": r["message"]}) };
        events::insert_many(store, kind.into(), rows.into_iter().map(pick).collect()).await?;
        report.insert(kind.into(), json!(n));
        to_legacy(root, path, "logs").await?;
    }
    Ok(Value::Object(report))
}

// --------------------------------------------------------------------------- per-project .ducky fold

/// `.ducky/plans` and `.ducky/tasks` as read, with each task's artifacts copied under
/// `<app root>/tasks/<slug>/<id>/artifacts` and its paths pointing there.
struct Fold {
    plans: Vec<(String, Value)>,
    tasks: Vec<Value>,
    artifacts: usize,
    bak_dropped: usize,
}

fn read_fold(dot: &Path, app_root: &Path, slug: &str) -> std::io::Result<Fold> {
    let mut fold = Fold { plans: Vec::new(), tasks: Vec::new(), artifacts: 0, bak_dropped: 0 };
    for path in children(&dot.join("plans")).into_iter().filter(|p| p.is_file()) {
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        if name.contains(".bak.") || path.extension().is_none_or(|e| e != "json") {
            fold.bak_dropped += 1;
            continue;
        }
        if let Some(data) = read_json(&path).filter(Value::is_object) {
            let doc = normalize_doc(&data, "project");
            let chat_id = if truthy(doc.get("chat_id").unwrap_or(&Value::Null)) { pystr(&doc["chat_id"]) } else { stem(&path) };
            let chat_id = chat_id.trim().to_string();
            if !chat_id.is_empty() {
                fold.plans.push((chat_id, Value::Object(doc)));
            }
        }
    }
    let tasks_dir = dot.join("tasks");
    for path in with_ext(&tasks_dir, "json") {
        let Some(mut data) = read_json(&path).filter(|d| d.is_object() && truthy(&d["id"])) else { continue };
        let tid = pystr(&data["id"]);
        let src_art = tasks_dir.join(&tid).join("artifacts");
        if src_art.is_dir() {
            let dst_art = app_root.join("tasks").join(slug).join(&tid).join("artifacts");
            std::fs::create_dir_all(&dst_art)?;
            for f in children(&src_art).into_iter().filter(|f| f.is_file()) {
                std::fs::copy(&f, dst_art.join(f.file_name().unwrap_or_default()))?;
                fold.artifacts += 1;
            }
            for art in data["artifacts"].as_array_mut().into_iter().flatten() {
                if art.is_object() && truthy(&art["name"]) {
                    art["path"] = json!(dst_art.join(pystr(&art["name"])).to_string_lossy());
                }
            }
        }
        fold.tasks.push(data);
    }
    Ok(fold)
}

/// `.ducky/plans` and `.ducky/tasks` move to `<app root>/legacy/projects/<slug>/`; an
/// emptied `.ducky` goes.
fn park_fold(dot: &Path, app_root: &Path, slug: &str) {
    let legacy_dir = app_root.join("legacy").join("projects").join(slug);
    for sub in ["plans", "tasks"] {
        let src = dot.join(sub);
        if !src.exists() || std::fs::create_dir_all(&legacy_dir).is_err() {
            continue;
        }
        let dest = legacy_dir.join(sub);
        let _ = std::fs::remove_dir_all(&dest);
        if std::fs::rename(&src, &dest).is_err() && copy_tree(&src, &dest).is_ok() {
            let _ = std::fs::remove_dir_all(&src);
        }
    }
    if std::fs::read_dir(dot).is_ok_and(|mut d| d.next().is_none()) {
        let _ = std::fs::remove_dir(dot);
    }
}

/// `phase4.ensure_project`: fold `<project>/.ducky/plans` and `.ducky/tasks` into rows, once
/// per project. A stray `Content/.ducky` is lifted out first, every time. The plans land under
/// the project; `plans::merge_into_one_list` then puts them where plans are read.
pub async fn ensure_project(store: &Store, app_root: &Path, project_root: &str) -> Result<Option<Value>> {
    let root = project_root.trim().to_string();
    if root.is_empty() {
        return Ok(None);
    }
    let at = PathBuf::from(&root);
    blocking(move || Ok(lift_content_dot_ducky(&at))).await?;
    let slug = project_slug(&root);
    let flag = format!("imported:project_dotducky:{slug}");
    if kv::meta_get(store, flag.clone()).await?.is_some() {
        return Ok(None);
    }
    // The sweep at start and a first plan call may both get here: the second finds it done.
    let _turn = IMPORTING.lock().await;
    if kv::meta_get(store, flag.clone()).await?.is_some() {
        return Ok(None);
    }
    let dot = Path::new(&root).join(".ducky");
    let (d, a, s) = (dot.clone(), app_root.to_path_buf(), slug.clone());
    let fold = blocking(move || Ok(read_fold(&d, &a, &s)?)).await?;
    let report = json!({"plans": fold.plans.len(), "tasks": fold.tasks.len(), "artifacts": fold.artifacts, "bak_dropped": fold.bak_dropped});
    for (chat_id, doc) in fold.plans {
        plans::plan_put(store, slug.clone(), chat_id, "project".into(), doc).await?;
    }
    for task in fold.tasks {
        plans::task_put(store, slug.clone(), task).await?;
    }
    let (a, s) = (app_root.to_path_buf(), slug);
    blocking(move || {
        park_fold(&dot, &a, &s);
        Ok(())
    })
    .await?;
    kv::meta_set(store, flag, dumps(&report)).await?;
    Ok(Some(report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_entries_parse_as_python_does() {
        let e = entry_of("n".into(), "---\ndescription: \nauthor: Kim\nprivate: Yes\nupdated: 2026-01-01\n---\n\n# Title line\nbody\n");
        assert_eq!((e.description.as_str(), e.author.as_str(), e.updated.as_str(), e.body.as_str()), ("Title line", "private:Kim", "2026-01-01", "# Title line\nbody"));
        let plain = entry_of("p".into(), "no frontmatter");
        assert_eq!((plain.description.as_str(), plain.author.as_str(), plain.body.as_str()), ("no frontmatter", "", "no frontmatter"));
    }

    #[test]
    fn usage_rows_coerce_and_need_a_provider() {
        assert_eq!(usage_row(&json!({"model": "m"})), None);
        let row = usage_row(&json!({"provider": "p", "input_tokens": 3.7, "ts": "5", "model": null, "cost_usd": 0.1})).unwrap();
        assert_eq!(row["input_tokens"], json!(3));
        assert_eq!(row["output_tokens"], json!(0));
        assert_eq!(row["ts"], json!(5.0));
        assert_eq!(row["model"], json!(""));
        assert_eq!(row["cost_usd"], json!(0.1));
    }
}

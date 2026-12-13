//! One release path at a time (`panel_ai_plugins.py`: `start_release_run`, `release_busy`,
//! `finish_release_run`): a release workflow run started for a plan step holds its plugin
//! in `ai_plugins/.releases/<plugin>.json` until it ends, so nothing else publishes under it.
//! The terminal's release.py check (`tools/panel/release.rs`) reads the same record.
//!
//! Nothing here starts, publishes or uploads anything: the caller starts the run, then
//! records it with [`start_release_run`]. Hold [`RELEASE_START`] across check, start and
//! record, so two calls can't both pass (`_release_start_lock`).
#![allow(clippy::disallowed_methods)] // the record reads run inside spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::store::normalize_plugin_id;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::workflows::runner::live_runs;

/// `_release_start_lock`: held across `release_busy`, the run's start and `start_release_run`.
pub static RELEASE_START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn record_path(data_dir: &Path, plugin_id: &str) -> Result<PathBuf, String> {
    Ok(data_dir.join("ai_plugins").join(".releases").join(format!("{}.json", normalize_plugin_id(plugin_id)?)))
}

fn read(path: &Path) -> Option<Value> {
    std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()).filter(Value::is_object)
}

/// `str(rec.get(name))`: a missing value reads `None`, as Python formats it.
fn shown(rec: &Value, name: &str) -> String {
    rec.get(name).map_or_else(|| "None".into(), pystr)
}

/// The record `start_release_run` writes, and its answer.
fn record(data_dir: &Path, plugin_id: &str, fields: [&str; 5]) -> Result<Value, String> {
    let pid = normalize_plugin_id(plugin_id)?;
    let [workflow_id, run_id, chat_id, step_id, clone] = fields;
    let rec = json!({"plugin": pid, "workflow_id": workflow_id, "run_id": run_id, "chat_id": chat_id, "step_id": step_id, "clone": clone});
    let path = record_path(data_dir, &pid)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&rec).unwrap_or_default()).map_err(|e| e.to_string())?;
    let mut out = Map::from_iter([("ok".to_string(), json!(true))]);
    out.extend(rec.as_object().cloned().unwrap_or_default());
    Ok(Value::Object(out))
}

/// What holds a plugin.
#[derive(Debug, PartialEq)]
enum Hold {
    Free,
    /// "release workflow <run> is running".
    Running(String),
    /// The recorded run has ended (its live record, None when gone): finish it.
    Ended(Option<Value>),
}

fn hold(data_dir: &Path, plugin_id: &str, run_id: &str) -> Result<Hold, String> {
    let Some(rec) = read(&record_path(data_dir, plugin_id)?) else { return Ok(Hold::Free) };
    if !run_id.is_empty() && rec.get("run_id") == Some(&json!(run_id)) {
        return Ok(Hold::Free);
    }
    let workflow = rec.get("workflow_id").filter(|w| truthy(w)).map(pystr).unwrap_or_default();
    let data = live_runs::runs(data_dir, &workflow).into_iter().find(|d| d.get("run") == rec.get("run_id"));
    if data.as_ref().is_some_and(|d| d["state"] == "started") {
        return Ok(Hold::Running(format!("release workflow {} is running", shown(&rec, "run_id"))));
    }
    Ok(Hold::Ended(data))
}

/// The ended run's state and the note line: `workflow run <run> PASSED`, its last error,
/// and the clone's uncommitted files.
fn ended_line(rec: &Value, data: Option<&Value>, dirty: &[String]) -> (String, String) {
    let data = data.cloned().unwrap_or(Value::Null);
    let state = data.get("state").filter(|s| truthy(s)).map(pystr).unwrap_or_else(|| "ended".into());
    let errors: Vec<String> = data["events"].as_array().into_iter().flatten().filter(|e| e["type"] == "workflow_run" && truthy(&e["error"])).map(|e| pystr(&e["error"])).collect();
    let word = match state.as_str() {
        "done" => "PASSED".to_string(),
        "error" => "FAILED".into(),
        "stopped" => "STOPPED".into(),
        other => other.to_uppercase(),
    };
    let mut line = format!("workflow run {} {word}", shown(rec, "run_id"));
    if let Some(last) = errors.last() {
        line += &format!(": {last}");
    }
    if !dirty.is_empty() {
        line += &format!("; clone has {} uncommitted files: {}", dirty.len(), dirty.iter().take(10).cloned().collect::<Vec<_>>().join(", "));
    }
    (state, line)
}

/// `git status --porcelain` paths of `clone`; none when it is no folder or git fails.
async fn uncommitted(clone: &str) -> Vec<String> {
    if clone.is_empty() || !Path::new(clone).is_dir() {
        return Vec::new();
    }
    // Inside the walls when the clone is a sandbox folder; refused there without walls.
    let (argv, at) = (vec!["status".to_string(), "--porcelain".to_string()], std::path::PathBuf::from(clone));
    let Ok(Ok(mut command)) = tokio::task::spawn_blocking(move || crate::sandbox::walls::wrapper::tokio_command("git", &argv, &at)).await else { return Vec::new() };
    command.stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let Ok(Ok(out)) = tokio::time::timeout(std::time::Duration::from_secs(60), command.output()).await else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout).lines().filter(|line| !line.trim().is_empty()).map(|line| line.chars().skip(3).collect()).collect()
}

/// `_append_step_note`: `line` added to the step's notes in the chat's plan.
async fn append_step_note(api: &Arc<Api>, chat_id: &str, step_id: &str, line: &str) -> Result<(), String> {
    fn find<'a>(nodes: &'a Value, id: &str) -> Option<&'a Value> {
        nodes.as_array()?.iter().find_map(|node| if node["id"] == id { Some(node) } else { find(&node["children"], id) })
    }
    let root = pystr(crate::api::settings::load(api).await?.get("uefn_project_root")).trim().to_string();
    let plan = crate::agent::plans::store::load_plan(api, chat_id, &root).await?.map(Value::Object).unwrap_or(Value::Null);
    let body = find(&plan["nodes"], step_id).map(|node| pystr(&node["body_markdown"])).unwrap_or_default();
    let args = [("chat_id", chat_id.to_string()), ("node_id", step_id.into()), ("body_markdown", format!("{body}\n\n{line}").trim().to_string())];
    let done = crate::agent::plans::plan_update_node(api.clone(), args.into_iter().map(|(k, v)| (k.to_string(), json!(v))).collect()).await?;
    if done["ok"] == true { Ok(()) } else { Err(pystr(&done["error"])) }
}

/// `start_release_run(plugin_id, workflow_id, run_id, chat_id=, step_id=, clone=)`: record
/// that release workflow `run_id` publishes the plugin, and say so on the plan step.
/// `clone` is the folder the run works in, checked for leftovers when it ends.
pub async fn start_release_run(api: Arc<Api>, plugin_id: &str, workflow_id: &str, run_id: &str, chat_id: &str, step_id: &str, clone: &str) -> Result<Value, String> {
    let (pid, fields) = (plugin_id.to_string(), [workflow_id, run_id, chat_id, step_id, clone].map(str::to_string));
    let out = tokio::task::spawn_blocking(move || record(&crate::app_data_dir(), &pid, fields.each_ref().map(String::as_str))).await.map_err(|e| e.to_string())??;
    if !chat_id.is_empty() && !step_id.is_empty() {
        // The lock holds without the note.
        let _ = append_step_note(&api, chat_id, step_id, &format!("Release workflow run `{run_id}` started.")).await;
    }
    Ok(out)
}

/// `release_busy(plugin_id, run_id=)`: "release workflow <run> is running" while another
/// release run holds the plugin, else "". A run that has ended is finished here (notes,
/// leftovers) and frees the plugin.
pub async fn release_busy(api: Arc<Api>, plugin_id: &str, run_id: &str) -> Result<String, String> {
    let (pid, run) = (plugin_id.to_string(), run_id.to_string());
    let held = tokio::task::spawn_blocking(move || hold(&crate::app_data_dir(), &pid, &run)).await.map_err(|e| e.to_string())??;
    match held {
        Hold::Free => Ok(String::new()),
        Hold::Running(why) => Ok(why),
        Hold::Ended(data) => finish_release_run(api, plugin_id, data.as_ref()).await.map(|_| String::new()),
    }
}

/// `finish_release_run(plugin_id, data)`: the ended run's result and its clone's
/// uncommitted files go in the step's notes, then the plugin is free. `data` is the run's
/// live record (None: it is gone).
pub async fn finish_release_run(api: Arc<Api>, plugin_id: &str, data: Option<&Value>) -> Result<Value, String> {
    let path = record_path(&crate::app_data_dir(), plugin_id)?;
    let Some(rec) = read(&path) else { return Ok(json!({"ok": false, "error": "no release run recorded"})) };
    let dirty = uncommitted(&rec.get("clone").map(pystr).unwrap_or_default()).await;
    let (state, line) = ended_line(&rec, data, &dirty);
    let (chat, step) = (rec.get("chat_id").map(pystr).unwrap_or_default(), rec.get("step_id").map(pystr).unwrap_or_default());
    if !chat.is_empty() && !step.is_empty() {
        // A finished step refuses notes; the result is still answered.
        let _ = append_step_note(&api, &chat, &step, &line).await;
    }
    let _ = std::fs::remove_file(&path);
    Ok(json!({"ok": true, "state": state, "dirty": dirty, "note": line}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorded_run_holds_its_plugin_until_it_ends() {
        let data = std::env::temp_dir().join(format!("ducky-releases-{}", crate::api::uuid4()));
        assert_eq!(hold(&data, "island-media-kit", "").unwrap(), Hold::Free);
        let out = record(&data, "Island-Media-Kit", ["wf", "7f3a", "lead", "s1", ""]).unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["plugin"], "island-media-kit");
        // Never started here: the record holds nothing that runs, so it has ended.
        assert_eq!(hold(&data, "island-media-kit", "").unwrap(), Hold::Ended(None));
        live_runs::start(&data, "wf", "7f3a");
        assert_eq!(hold(&data, "island-media-kit", "").unwrap(), Hold::Running("release workflow 7f3a is running".into()));
        // The run's own step is never held up by its own record.
        assert_eq!(hold(&data, "island-media-kit", "7f3a").unwrap(), Hold::Free);
        assert!(record(&data, "Bad Id!", ["wf", "r", "", "", ""]).is_err());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn an_ended_run_is_noted_as_python_notes_it() {
        let rec = json!({"run_id": "7f3a"});
        let failed = json!({"state": "error", "events": [{"type": "workflow_run", "error": "first"}, {"type": "workflow_step", "error": "x"}, {"type": "workflow_run", "error": "boom"}]});
        assert_eq!(ended_line(&rec, Some(&failed), &[]), ("error".into(), "workflow run 7f3a FAILED: boom".into()));
        assert_eq!(ended_line(&rec, None, &["a.py".into()]), ("ended".into(), "workflow run 7f3a ENDED; clone has 1 uncommitted files: a.py".into()));
        assert_eq!(ended_line(&json!({}), Some(&json!({"state": "done"})), &[]).1, "workflow run None PASSED");
    }
}

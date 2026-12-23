//! The task tools (`ducky_list_tasks` … `ducky_verify_task` of `ducky_panel.py`) and the
//! task store under them (`coding_agents/epic.py`): one `tasks` row per task in ducky.db,
//! its artifacts as files in `<app data>/tasks/<project slug>/<task id>/artifacts/`, so
//! Python and Rust read each other's tasks.
//!
//! ponytail: the rows backend only (`use_db("plans")`, the shipped default). An island's old
//! `.ducky/tasks` become rows in the sweep at start or with its first plan call
//! (`importers::phase4::ensure_project`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::agent::plans::{rules, store as plan_store, tree};
use crate::api::project_paths::project_slug;
use crate::api::Api;
use crate::store::plans as rows;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{answer, arg_bool, arg_str, tool_json};
use crate::tools::Run;

type Task = Map<String, Value>;

const NO_EVIDENCE: &str = "No check tool returned ok this turn. Run workspace_compile_verse, get_verse_editables, ListClassicDeviceOptions, verse_test_run, validate_uefn_asset, take_high_res_screenshot, or changeset_list before claiming verified.";

/// The tools here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("ducky_list_tasks", (|args, _| Box::pin(run("ducky_list_tasks", args, Value::Null))) as Run),
        ("ducky_create_task", |args, _| Box::pin(run("ducky_create_task", args, Value::Null))),
        ("ducky_add_task_phase", |args, _| Box::pin(run("ducky_add_task_phase", args, Value::Null))),
        ("ducky_task_handoff", |args, _| Box::pin(run("ducky_task_handoff", args, Value::Null))),
        ("ducky_verify_task", |args, who| Box::pin(run("ducky_verify_task", args, who))),
    ])
}

async fn run(name: &'static str, args: Value, who: Value) -> Value {
    let out = work(name, &args, &who).await.map(|out| tool_json(&out, arg_bool(&args, "pretty")));
    answer(name, out)
}

async fn work(name: &str, args: &Value, who: &Value) -> Result<Value, String> {
    let api = crate::bridge::island_host::app().ok_or("tasks unavailable: this is not the app process")?;
    let tasks = Tasks::open(api).await?;
    let task_id = arg_str(args, "task_id");
    match name {
        "ducky_list_tasks" => Ok(json!({"tasks": tasks.list().await?})),
        "ducky_create_task" => Ok(Value::Object(tasks.create(&arg_str(args, "title"), &arg_str(args, "goal")).await?)),
        "ducky_add_task_phase" => Ok(Value::Object(tasks.add_phase(&task_id, &arg_str(args, "title"), &arg_str(args, "plan")).await?)),
        "ducky_task_handoff" => Ok(json!({"ok": true, "prompt": tasks.handoff(&task_id, &arg_str(args, "phase_id")).await?})),
        _ => tasks.verify(&task_id, &arg_str(args, "phase_id"), &arg_str(args, "implementation_summary"), who).await,
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|since| since.as_secs_f64()).unwrap_or_default()
}

/// `uuid.uuid4().hex[:n]`.
fn short_id(n: usize) -> String {
    crate::api::uuid4().replace('-', "")[..n].to_string()
}

/// `str(x)[:n]` on characters.
fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `str(x or default)`.
fn or(value: &Value, default: &str) -> String {
    if truthy(value) {
        pystr(value)
    } else {
        default.to_string()
    }
}

/// `safe` in `write_artifact`: letters, digits and `-_.` kept, at most 80, then `.md`.
fn safe_name(name: &str) -> String {
    let name = if name.is_empty() { "artifact" } else { name };
    let mut safe: String = name.chars().map(|c| if c.is_alphanumeric() || "-_.".contains(c) { c } else { '_' }).take(80).collect();
    if !safe.ends_with(".md") {
        safe.push_str(".md");
    }
    safe
}

/// The phase `id` names, else the one `fallback` picks.
fn pick<'a>(phases: &'a [Value], id: &str, fallback: impl FnOnce(&'a [Value]) -> Option<&'a Value>) -> Option<&'a Value> {
    let named = if id.is_empty() { None } else { phases.iter().find(|p| p.is_object() && p["id"] == id) };
    named.or_else(|| fallback(phases))
}

struct Tasks {
    api: &'static Api,
    store: &'static crate::store::Store,
    root: String,
    project: String,
}

impl Tasks {
    async fn open(api: &'static std::sync::Arc<Api>) -> Result<Self, String> {
        let root = super::plans::project_root(api).await;
        let store = api.repos.store().await.map_err(|e| e.0)?;
        Ok(Self { api, store, project: project_slug(&root), root })
    }

    async fn list(&self) -> Result<Vec<Value>, String> {
        rows::task_docs(self.store, self.project.clone()).await.map_err(|e| e.0)
    }

    async fn load(&self, task_id: &str) -> Result<Task, String> {
        let found = rows::task_get(self.store, self.project.clone(), task_id.trim().to_string()).await.map_err(|e| e.0)?;
        match found {
            Some(Value::Object(task)) => Ok(task),
            _ => Err("task not found".into()),
        }
    }

    /// `save_task`: stamped `updated`, then the row.
    async fn save(&self, mut task: Task) -> Result<Task, String> {
        task.insert("updated".into(), json!(now()));
        rows::task_put(self.store, self.project.clone(), Value::Object(task.clone())).await.map_err(|e| e.0)?;
        Ok(task)
    }

    async fn create(&self, title: &str, goal: &str) -> Result<Task, String> {
        let at = now();
        let title = if title.is_empty() { "Untitled task" } else { title };
        let task = json!({
            "id": short_id(12),
            "title": cut(title.trim(), 200),
            "goal": goal.trim(),
            "created": at,
            "updated": at,
            "status": "open",
            "phases": [],
            "conv_ids": [],
            "artifacts": [],
        });
        rows::task_put(self.store, self.project.clone(), task.clone()).await.map_err(|e| e.0)?;
        Ok(task.as_object().cloned().unwrap_or_default())
    }

    async fn add_phase(&self, task_id: &str, title: &str, plan: &str) -> Result<Task, String> {
        let mut task = self.load(task_id).await?;
        let title = if title.is_empty() { "Phase" } else { title };
        let phase = json!({"id": short_id(10), "title": cut(title.trim(), 200), "plan": plan.trim(), "status": "pending", "created": now()});
        let mut phases = task.get("phases").and_then(Value::as_array).cloned().unwrap_or_default();
        phases.push(phase);
        task.insert("phases".into(), Value::Array(phases));
        self.save(task).await
    }

    /// `write_artifact`: the file, and its entry in place of one with the same name.
    async fn write_artifact(&self, task_id: &str, name: &str, content: String, kind: &str) -> Result<Value, String> {
        let mut task = self.load(task_id).await?;
        let safe = safe_name(name);
        let dir: PathBuf = crate::app_data_dir().join("tasks").join(&self.project).join(task_id).join("artifacts");
        let path = dir.join(&safe);
        let target = path.clone();
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;
        tokio::fs::write(&target, content).await.map_err(|e| e.to_string())?;
        let entry = json!({"id": short_id(10), "name": safe, "kind": if kind.is_empty() { "spec" } else { kind }, "path": path.to_string_lossy(), "updated": now()});
        let mut artifacts: Vec<Value> = task.get("artifacts").and_then(Value::as_array).cloned().unwrap_or_default();
        artifacts.retain(|a| a.is_object() && a["name"] != json!(safe));
        artifacts.push(entry.clone());
        task.insert("artifacts".into(), Value::Array(artifacts));
        self.save(task).await?;
        Ok(entry)
    }

    /// `build_handoff_prompt`.
    async fn handoff(&self, task_id: &str, phase_id: &str) -> Result<String, String> {
        let task = self.load(task_id).await?;
        let get = |key: &str| task.get(key).cloned().unwrap_or(Value::Null);
        let mut lines = vec![format!("# Task: {}", pystr(&get("title"))), String::new(), "## Goal".into(), or(&get("goal"), "(none)"), String::new()];
        let phases = get("phases").as_array().cloned().unwrap_or_default();
        let target = pick(&phases, phase_id, |all| all.iter().find(|p| p.is_object() && p["status"] == "pending").or(all.first()));
        if let Some(phase) = target.filter(|p| p.is_object()) {
            lines.extend([format!("## Phase: {}", pystr(&phase["title"])), or(&phase["plan"], ""), String::new(), "Implement this phase. When done, summarize what changed.".into()]);
        }
        let artifacts = get("artifacts").as_array().cloned().unwrap_or_default();
        if !artifacts.is_empty() {
            lines.push("## Artifacts".into());
            for a in artifacts.iter().filter(|a| a.is_object()) {
                lines.push(format!("- {}: {} ({})", pystr(&a["kind"]), pystr(&a["name"]), pystr(&a["path"])));
            }
        }
        Ok(lines.join("\n"))
    }

    /// `verify_against_plan`: review comments, the phase marked, a review artifact.
    async fn verify(&self, task_id: &str, phase_id: &str, summary: &str, who: &Value) -> Result<Value, String> {
        let mut task = self.load(task_id).await?;
        let mut phases = task.get("phases").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut target = pick(&phases, phase_id, |all| all.last().filter(|p| p.is_object())).cloned();
        let plan = target.as_ref().map(|t| t["plan"].clone()).filter(truthy).or_else(|| task.get("goal").cloned()).filter(truthy).map(|v| pystr(&v)).unwrap_or_default();
        let mut comments: Vec<Value> = Vec::new();
        let mut say = |severity: &str, text: String| comments.push(json!({"severity": severity, "text": text}));
        if summary.trim().is_empty() {
            say("Critical", "No implementation summary provided — cannot verify against the plan.".into());
        }
        let scope = (arg_str(who, "conv_id").trim().to_string(), arg_str(who, "run_id").trim().to_string());
        let app_data = crate::app_data_dir();
        let names = crate::agent::turn::evidence::names(&app_data, &scope).await;
        if crate::agent::turn::evidence::has_evidence(&app_data, &scope, crate::agent::turn::evidence::verse_build_available()).await {
            say("Minor", format!("Check tools this turn: {}", names.join(", ")));
        } else {
            say("Critical", NO_EVIDENCE.into());
        }
        if plan.trim().is_empty() {
            say("Minor", "Task has no written plan; treat the summary as the source of truth.".into());
        }
        for cid in task.get("conv_ids").and_then(Value::as_array).cloned().unwrap_or_default() {
            let Ok(Some(doc)) = plan_store::load_plan(self.api, &pystr(&cid), &self.root).await else { continue };
            let nodes = doc.get("nodes").and_then(Value::as_array).cloned().unwrap_or_default();
            for node in tree::flatten(&nodes).into_iter().filter(|n| rules::is_verify_leaf(n)) {
                if node["status"] != "completed" {
                    say("Major", format!("Verify leaf `{}` is not completed: {}", pystr(&node["id"]), or(&node["content"], "")));
                }
            }
        }
        if let Some(Value::Object(phase)) = target.as_mut() {
            let critical = comments.iter().any(|c| c["severity"] == "Critical");
            phase.insert("status".into(), json!(if critical { "needs_work" } else { "verified" }));
            phase.insert("verify_comments".into(), Value::Array(comments.clone()));
            phase.insert("verified_at".into(), json!(now()));
            for slot in phases.iter_mut().filter(|p| p.is_object() && p["id"] == phase["id"]) {
                *slot = Value::Object(phase.clone());
            }
            task.insert("phases".into(), Value::Array(phases));
            self.save(task).await?;
        }
        let review = comments.iter().map(|c| format!("- **{}**: {}", pystr(&c["severity"]), pystr(&c["text"]))).collect::<Vec<_>>().join("\n");
        let id = target.as_ref().map(|t| t["id"].clone()).filter(truthy).map(|v| pystr(&v)).unwrap_or_else(|| "task".into());
        let artifact = self.write_artifact(task_id, &format!("verify-{id}"), format!("# Verification\n\n{review}"), "review").await?;
        Ok(json!({"ok": true, "comments": comments, "artifact": artifact, "task_id": task_id}))
    }
}

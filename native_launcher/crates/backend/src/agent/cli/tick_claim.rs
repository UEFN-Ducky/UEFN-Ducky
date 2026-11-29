//! Undo plan ticks made in a turn whose reply lists files that are not there
//! (`coding_agents/tick_claim_guard.py`).
//!
//! A tick is never refused while the turn runs (a refused member resent its tick 219 times),
//! and a step can honestly be done in a turn that changes nothing. The ticks stand until the
//! turn ends and are undone only on proof, all of it: the reply names files as written, this
//! turn wrote none of them and the project has none of them, and the turn changed nothing.
//! Then every step this turn ticked is pending again, its notes say why, and the reply says so.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::agent::plans::rules::{Actor, NodeEdit};
use crate::agent::plans::tree::s as text_of;
use crate::agent::plans::{store, team, tree};
use crate::agent::turn::guard::effective_name;
use crate::agent::turn::guards::{claimed_paths, normalize_rel};
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

pub const TICK_TOOLS: &[&str] = &["ducky_plan_update_node", "ducky_update_plan"];
pub const REOPEN_NOTE: &str = "Reopened by Ducky: the reply that ticked this listed files that are not in the project, and that turn changed nothing.";
const SKIP_DIRS: &[&str] = &[".git", "node_modules", "__pycache__", ".venv", "Intermediate", "Saved", "DerivedDataCache"];
const MAX_WALK: usize = 20000;
const MAX_SHOWN: usize = 8;

/// `_args`: (the tool really called, its arguments), through a `ducky_call_tool` wrapper.
fn args_of(name: &str, arguments: &Value) -> (String, Value) {
    let args = if arguments.is_object() { arguments.clone() } else { json!({}) };
    let real = effective_name(name, &args);
    if name.trim() == "ducky_call_tool" && args["arguments"].is_object() {
        return (real, args["arguments"].clone());
    }
    (real, args)
}

pub fn is_tick_tool(name: &str, arguments: &Value) -> bool {
    TICK_TOOLS.contains(&args_of(name, arguments).0.as_str())
}

/// `_refused`: a plan tool answers a refusal as `{"ok": false, ...}`, not as a failed call.
fn refused(result: &Value) -> bool {
    let parsed;
    let result = match result {
        Value::String(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(value) => {
                parsed = value;
                &parsed
            }
            Err(_) => return false,
        },
        other => other,
    };
    result.get("ok") == Some(&Value::Bool(false))
}

fn completed(status: &Value) -> bool {
    !text_of(status).trim().is_empty() && tree::normalize_status(status) == "completed"
}

fn walk_completed(nodes: &Value, out: &mut Vec<String>) {
    let parsed;
    let nodes = match nodes {
        Value::String(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(value) => {
                parsed = value;
                &parsed
            }
            Err(_) => return,
        },
        other => other,
    };
    for node in nodes.as_array().into_iter().flatten().filter(|n| n.is_object()) {
        let nid = text_of(&node["id"]).trim().to_string();
        if !nid.is_empty() && completed(&node["status"]) {
            out.push(nid);
        }
        walk_completed(&node["children"], out);
    }
}

/// `ticked_steps`: step ids a plan tool call that worked set to completed (a whole-plan update
/// names every completed step it carries; the caller drops what was done before the turn).
pub fn ticked_steps(name: &str, arguments: &Value, status: &str, result: &Value) -> Vec<String> {
    let (name, args) = args_of(name, arguments);
    if !TICK_TOOLS.contains(&name.as_str()) || status != "success" || refused(result) {
        return Vec::new();
    }
    if name == "ducky_plan_update_node" {
        let nid = text_of(&args["node_id"]).trim().to_string();
        return if !nid.is_empty() && completed(&args["status"]) { vec![nid] } else { Vec::new() };
    }
    let mut out = Vec::new();
    walk_completed(&args["todos"], &mut out);
    walk_completed(&args["nodes"], &mut out);
    let mut seen = BTreeSet::new();
    out.retain(|nid| seen.insert(nid.clone()));
    out
}

/// `_plan_of`: the plan this chat ticks in, its own, else its team's.
async fn plan_of(api: &Api, chat_id: &str, root: &str) -> Option<Value> {
    if let Ok(Some(plan)) = store::load_plan(api, chat_id, root).await {
        if !plan.is_empty() {
            return Some(Value::Object(plan));
        }
    }
    team::team_plan_for(api, chat_id, root).await.ok().flatten().filter(truthy)
}

/// `completed_steps`: ids of the steps already completed in the plan this chat ticks in.
pub async fn completed_steps(api: &Api, chat_id: &str, root: &str) -> BTreeSet<String> {
    let plan = plan_of(api, chat_id, root).await.unwrap_or(Value::Null);
    tree::flatten(tree::nodes_of(&plan)).into_iter().filter(|n| n["status"] == "completed").map(|n| pystr(&n["id"])).collect()
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking (invented_files)
fn verse_names(root: &Path) -> BTreeSet<String> {
    let (mut names, mut seen, mut stack) = (BTreeSet::new(), 0usize, vec![root.to_path_buf()]);
    while let Some(folder) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&folder) else { continue };
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => {
                    if !SKIP_DIRS.contains(&name.as_str()) {
                        stack.push(entry.path());
                    }
                }
                Ok(_) => {
                    seen += 1;
                    if name.to_lowercase().ends_with(".verse") {
                        names.insert(name.to_lowercase());
                    }
                }
                Err(_) => {}
            }
        }
        // ponytail: os.walk stops after the folder that crossed MAX_WALK; so does this.
        if seen > MAX_WALK {
            break;
        }
    }
    names
}

/// `invented_files`: files the reply says were written that this turn did not write and the
/// project does not have, by path or by name anywhere in it. [] when that can't be told.
/// Blocking: it walks the project.
pub fn invented_files(text: &str, written: &[String], project_root: &str) -> Vec<String> {
    let root = PathBuf::from(project_root);
    if project_root.is_empty() || !root.is_dir() {
        return Vec::new();
    }
    let done: BTreeSet<String> = written.iter().filter(|p| !p.is_empty()).map(|p| normalize_rel(p)).collect();
    let missing: Vec<String> = claimed_paths(text).into_iter().filter(|p| !done.contains(&normalize_rel(p))).collect();
    let mut names: Option<BTreeSet<String>> = None;
    let mut out = Vec::new();
    for claimed in missing {
        let rel = claimed.replace('\\', "/").trim_start_matches('/').to_string();
        if root.join(&rel).is_file() || root.join("Content").join(&rel).is_file() {
            continue;
        }
        let file = Path::new(&rel).file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        if !names.get_or_insert_with(|| verse_names(&root)).contains(&file) {
            out.push(claimed);
        }
    }
    out
}

/// A journal run's entries hold a change to the project: a file, the editor, a plugin's
/// program. Ducky's own rows (a seated chat, a sent message) are not one.
pub fn entries_changed(entries: &[Value]) -> bool {
    entries.iter().any(|entry| entry.get("outcome").is_none_or(|outcome| outcome == "ok") && text_of(&entry["editor"]["program"]) != "ducky")
}

/// `run_changed_project`: true when the change journal holds a change this run made; true when
/// it can't be told, so an unknown never undoes a tick.
pub async fn run_changed_project(api: &Api, run_id: &str, project_root: &str) -> bool {
    if run_id.is_empty() {
        return true;
    }
    let Ok(db) = api.repos.store().await else { return true };
    let ledger = crate::files::journal::Ledger::new(db.clone(), tokio::runtime::Handle::current());
    let (root, run_id) = (PathBuf::from(project_root), run_id.to_string());
    match tokio::task::spawn_blocking(move || ledger.get_run(&root, &run_id)).await {
        Ok(Ok(run)) => entries_changed(run["entries"].as_array().map_or(&[], Vec::as_slice)),
        // No row for this run: it journaled nothing.
        Ok(Err(err)) if err.starts_with("Changeset run not found") => false,
        _ => true,
    }
}

/// `reopen_steps`: put these completed steps back to pending with [`REOPEN_NOTE`] in their
/// notes. Returns the outline numbers of the ones reopened; a step that can't be is skipped.
pub async fn reopen_steps(api: &Api, chat_id: &str, step_ids: &[String], root: &str) -> Vec<String> {
    let Some(plan) = plan_of(api, chat_id, root).await else { return Vec::new() };
    let nodes = tree::nodes_of(&plan);
    let labels: std::collections::HashMap<String, String> = tree::outline_numbers(nodes).into_iter().map(|(label, n)| (pystr(&n["id"]), label)).collect();
    let by_id: std::collections::HashMap<String, Value> = tree::flatten(nodes).into_iter().map(|n| (pystr(&n["id"]), n.clone())).collect();
    let (mut reopened, mut seen, mut last) = (Vec::new(), BTreeSet::new(), None);
    for nid in step_ids {
        if !seen.insert(nid.clone()) {
            continue;
        }
        let Some(node) = by_id.get(nid) else { continue };
        if truthy(&node["children"]) || pystr(&node["status"]) != "completed" {
            continue;
        }
        let body = text_of(&node["body_markdown"]).trim_end().to_string();
        let note = if body.contains(REOPEN_NOTE) { body } else { format!("{body}\n\n{REOPEN_NOTE}").trim().to_string() };
        let edit = NodeEdit { status: Some("pending".into()), body_markdown: Some(note), ..NodeEdit::default() };
        let id = nid.clone();
        let saved = store::edit_step(api, chat_id, nid, "", root, move |mut doc: tree::Doc, actor: Actor| async move {
            let mut edit = edit;
            if let Some(body) = edit.body_markdown.take() {
                edit.body_markdown = Some(store::cap_notes(api, &doc, &id, &body, root).await?);
            }
            // Python's plain `plans.update_node` call: no actor, as the plan view.
            crate::agent::plans::rules::update_node(&mut doc, &id, &edit, &Actor { by_user: true, ..actor }, false, crate::store::now())?;
            Ok(doc)
        })
        .await;
        match saved {
            Ok(doc) => {
                last = Some(doc);
                reopened.push(labels.get(nid).cloned().unwrap_or_else(|| nid.clone()));
            }
            Err(err) => eprintln!("[tick_claim] could not reopen step {nid}: {err}"),
        }
    }
    if let Some(doc) = last {
        store::push_plan_updated(api, &doc);
    }
    reopened
}

fn shown(items: &[String]) -> String {
    let head = items.iter().take(MAX_SHOWN).cloned().collect::<Vec<_>>().join(", ");
    if items.len() > MAX_SHOWN {
        format!("{head} and {} more", items.len() - MAX_SHOWN)
    } else {
        head
    }
}

/// The line the reply gets for the steps reopened and the files it listed.
pub fn reply_line(reopened: &[String], missing: &[String]) -> String {
    let plural = if reopened.len() != 1 { "s" } else { "" };
    format!(
        "{} plan step{plural} ticked this turn {} reopened ({}): the reply lists {}, which {} not in the project, and this turn changed nothing. Do the work, then tick.",
        reopened.len(),
        if plural.is_empty() { "was" } else { "were" },
        shown(reopened),
        shown(missing),
        if missing.len() != 1 { "are" } else { "is" },
    )
}

/// `undo_unearned_ticks`: reopen the steps this turn ticked when its reply lists files that
/// are not there and the turn changed nothing. The line for the reply, or None.
/// `project_root` "": the island's (`uefn_project_root`).
pub async fn undo_unearned_ticks(api: &Api, chat_id: &str, run_id: &str, ticked: &[String], text: &str, written: &[String], project_root: &str) -> Option<String> {
    let mut seen = BTreeSet::new();
    let steps: Vec<String> = ticked.iter().filter(|s| !s.is_empty() && seen.insert((*s).clone())).cloned().collect();
    if steps.is_empty() {
        return None;
    }
    let root = if project_root.is_empty() {
        crate::api::settings::load(api).await.map(|cfg| text_of(cfg.get("uefn_project_root")).trim().to_string()).unwrap_or_default()
    } else {
        project_root.to_string()
    };
    let (claim, done, walk_root) = (text.to_string(), written.to_vec(), root.clone());
    let missing = tokio::task::spawn_blocking(move || invented_files(&claim, &done, &walk_root)).await.unwrap_or_default();
    if missing.is_empty() || run_changed_project(api, run_id, &root).await {
        return None;
    }
    let reopened = reopen_steps(api, chat_id, &steps, &root).await;
    (!reopened.is_empty()).then(|| reply_line(&reopened, &missing))
}

/// `/__rs/cli/tick_claim`: `{records, invented: {text, written, root}, entries, lines,
/// undo: {chat_id, nodes, ticked, text, written, root}}`.
pub async fn probe(api: &Api, body: &Value) -> Value {
    let strings = |value: &Value| value.as_array().into_iter().flatten().map(pystr).collect::<Vec<_>>();
    let ticked: Vec<Value> = body["records"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| json!(ticked_steps(&text_of(&r["name"]), &r["arguments"], &text_of(&r["status"]), &r["result"])))
        .collect();
    let invented = &body["invented"];
    let (text, written, root) = (text_of(&invented["text"]), strings(&invented["written"]), text_of(&invented["root"]));
    let invented = tokio::task::spawn_blocking(move || invented_files(&text, &written, &root)).await.unwrap_or_default();
    let changed: Vec<bool> = body["entries"].as_array().into_iter().flatten().map(|e| entries_changed(e.as_array().map_or(&[], Vec::as_slice))).collect();
    let lines: Vec<String> = body["lines"].as_array().into_iter().flatten().map(|l| reply_line(&strings(&l[0]), &strings(&l[1]))).collect();
    let mut undo = Value::Null;
    if let Some(case) = body["undo"].as_object() {
        let (chat_id, root) = (text_of(&case["chat_id"]), text_of(&case["root"]));
        let new = store::NewPlan { title: "Plan".into(), nodes: Some(case["nodes"].clone()), ..store::NewPlan::default() };
        if let Err(err) = store::create_plan(api, &chat_id, new, &root, false).await {
            return json!({"ok": false, "error": err});
        }
        let before = completed_steps(api, &chat_id, &root).await;
        let run_id = format!("no-such-run-{}", tree::new_id(8));
        let line = undo_unearned_ticks(api, &chat_id, &run_id, &strings(&case["ticked"]), &text_of(&case["text"]), &strings(&case["written"]), &root).await;
        let plan = plan_of(api, &chat_id, &root).await.unwrap_or(Value::Null);
        let steps: serde_json::Map<String, Value> = tree::flatten(tree::nodes_of(&plan)).into_iter().map(|n| (pystr(&n["id"]), json!({"status": n["status"], "body_markdown": n["body_markdown"]}))).collect();
        let _ = store::delete_plan(api, &chat_id, &root).await;
        undo = json!({"line": line, "steps": steps, "completed_before": before});
    }
    json!({"ok": true, "ticked": ticked, "invented": invented, "changed": changed, "lines": lines, "undo": undo})
}

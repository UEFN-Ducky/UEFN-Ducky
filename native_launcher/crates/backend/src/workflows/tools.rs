//! The workflow agent tools (`backend/tools/panel/panel_automations.py`), in
//! `tools::table()`'s shape: what a ducky authors, shares and runs Workflows with. The work
//! is the panel's own (store, bundles, templates, runner, Code tab); here are the agent
//! rules on top (code kept out of reads, wire and lock checks, the person's yes before a
//! delete, a chat that allows everything approving code) and the editor focus events.
//! A tour and a Show me ask the window through the question broker and wait for its answer;
//! a plugin release run holds its plugin (`plugins::releases`) while it runs.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::runtime::Handle;

use super::catalog::{filter_nodes, list_nodes, node_specs, plugins, trigger_types};
use super::code_check::code_sha;
use super::code_edit::{self, changed_nodes, check_wires, group_members, locked_changes, Edit};
use super::graph::text;
use super::runner::{self, DraftRun, Start};
use super::store::{self, CODE_TYPE, LOCAL, NOT_FOUND};
use super::{bundles, codegen, finder, grants, templates};
use crate::api::{uuid4, Api};
use crate::store::pyjson::{dumps, dumps_ascii, pystr, truthy};
use crate::tools::core::{arg_bool, arg_int, arg_str, tool_json};
use crate::tools::Run;

type Fields = Map<String, Value>;
type Answer = Result<Value, String>;

/// What one focus event may carry: the editor lights up and frames these nodes.
const FOCUS_MAX_NODES: usize = 60;
const NOTE_MAX: usize = 280;
const REPO_FINDERS: [&str; 2] = ["ducky_plugin_find_repo", "find_plugin_repo"];
/// `AGENTS_FOLDER`: a team member's new workflows go under `<this>/<team>`.
const AGENTS_FOLDER: &str = "Made by agents";
/// `panel_rpc`'s waits: a Show me, and a whole tour (the person reads every card).
const SHOW_WAIT: Duration = Duration::from_secs(30);
const TOUR_WAIT: Duration = Duration::from_secs(600);
/// `_record_release_run`: how long a started release run gets to show up in the live runs.
const RELEASE_SEEN_WAIT: Duration = Duration::from_secs(10);

/// The agent tools here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    macro_rules! table {
        ($($name:ident,)*) => {
            // A write a tool makes in a shared space is the agent's (history, presence).
            HashMap::from([$((stringify!($name), (|args, who| Box::pin(async move { answer(&args, store::as_agent(text(who.get("ducky_name")), $name(&args, &who)).await) })) as Run),)*])
        };
    }
    let mut tools = table! {
        list_workflow_nodes,
        list_workflow_templates,
        list_workflows,
        get_workflow,
        save_workflow,
        show_workflow,
        tour_workflow,
        move_workflow_folder,
        add_workflow_folder,
        export_workflow_folder,
        import_workflow_bundle,
        copy_workflow_folder,
        clear_workflow_runs,
        list_workflow_versions,
        restore_workflow_version,
        set_workflow_folder,
        copy_workflow,
        delete_workflow,
        find_workflows,
        create_workflow_from_template,
        run_workflow,
        run_workflow_node,
        stop_workflow,
        emit_workflow_trigger,
        save_workflow_template,
        delete_workflow_template,
        get_workflow_node_code,
        edit_workflow_node_code,
        test_workflow_node,
        workflow_code_api,
    };
    // FastMCP checks `steps: list[dict]` before the tool runs: a step that isn't an object is a raised error.
    tools.insert("tour_workflow", |args, who| {
        Box::pin(async move {
            match bad_step(&args["steps"]) {
                Some(why) => crate::tools::core::error("tour_workflow", why),
                None => answer(&args, tour_workflow(&args, &who).await),
            }
        })
    });
    tools
}

/// Pydantic's refusal of a `steps` entry that isn't a dict, or None.
fn bad_step(steps: &Value) -> Option<String> {
    let (at, step) = steps.as_array()?.iter().enumerate().find(|(_, s)| !s.is_object())?;
    let kind = match step {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        _ => "list",
    };
    Some(format!("1 validation error for tour_workflowArguments\nsteps.{at}\n  Input should be a valid dictionary [type=dict_type, input_value={step}, input_type={kind}]"))
}

// --------------------------------------------------------------------------- shared

fn answer(args: &Value, out: Answer) -> Value {
    let out = out.unwrap_or_else(|why| json!({"ok": false, "error": why}));
    crate::tools::core::text(tool_json(&out, arg_bool(args, "pretty")))
}

fn app() -> Result<Arc<Api>, String> {
    crate::bridge::island_host::app().cloned().ok_or_else(|| "Ducky's app is not running.".to_string())
}

fn fields(args: &Value) -> Fields {
    args.as_object().cloned().unwrap_or_default()
}

/// The chat whose ducky called (`_resolve_ask_user_conv_id`), from the trusted identity;
/// a call a running workflow makes runs for the chat that started the run.
fn conv(who: &Value) -> String {
    Some(who["conv_id"].as_str().unwrap_or_default().trim().to_string()).filter(|c| !c.is_empty()).unwrap_or_else(|| grants::run_chat(who))
}

/// `_chat_allows_everything`: the calling chat's "Allow everything" is its yes.
async fn chat_allows(who: &Value) -> bool {
    let chat = conv(who);
    !chat.is_empty() && crate::terminals::tools::chat_allows_everything(&chat).await
}

/// `_reveal_graph`: the open Workflows editor glides to `nodes` and lights them up.
fn reveal(api: &Api, workflow_id: &str, action: &str, nodes: &[String], select: bool, note: &str) {
    let wid = workflow_id.trim();
    if wid.is_empty() {
        return;
    }
    let mut event = json!({"type": "graph_focus", "id": wid, "action": action});
    if !nodes.is_empty() {
        event["nodes"] = json!(nodes.iter().take(FOCUS_MAX_NODES).collect::<Vec<_>>());
    }
    if select {
        event["select"] = json!(true);
    }
    if !note.trim().is_empty() {
        event["note"] = json!(note.trim().chars().take(NOTE_MAX).collect::<String>());
    }
    api.publish(vec![event]);
}

fn is_local(wf: &Value) -> bool {
    Some(text(wf["owner"].get("kind"))).filter(|k| !k.is_empty()).unwrap_or_else(|| LOCAL.into()) == LOCAL
}

fn code_nodes(wf: &Value) -> impl Iterator<Item = &Value> {
    wf["graph"]["nodes"].as_array().into_iter().flatten().filter(|n| n.is_object() && n["type"] == CODE_TYPE)
}

/// `code_approval.approve_workflow`: the code every Custom code node of a Local workflow holds now.
async fn approve_workflow(api: &Api, wf: &Value, by: &str) -> Result<(), String> {
    if !is_local(wf) {
        return Ok(());
    }
    for node in code_nodes(wf) {
        if let Some(code) = node["config"]["code"].as_str() {
            store::approve_code(api, &text(wf.get("id")), &pystr(&node["id"]), &code_sha(code), by).await?;
        }
    }
    Ok(())
}

/// `_agents_folder`: where a new workflow goes, and the chat that made it. A team member's
/// new workflow without a folder goes under "Made by agents/<team>", never loose at the top
/// of the person's list; a chat the person talks to directly files at the top, as asked.
async fn agents_folder(api: &Api, folder: Option<String>, who: &Value) -> (Option<String>, Option<Value>) {
    let chat = conv(who);
    if chat.is_empty() {
        return (folder, None);
    }
    // `_agent_maker` reads nothing on a failure: no name, no team.
    let (name, team) = crate::api::chats::for_teams::chat_name_and_team(api, &chat).await.ok().flatten().unwrap_or_default();
    (filed(folder, &team), Some(json!({"conv_id": chat, "name": name})))
}

fn filed(folder: Option<String>, team: &str) -> Option<String> {
    if folder.as_deref().is_some_and(|f| !f.trim().is_empty()) || team.is_empty() {
        return folder;
    }
    Some(format!("{AGENTS_FOLDER}/{team}"))
}

/// `str.splitlines()`.
fn py_lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut chars) = (0, text.char_indices().peekable());
    while let Some((at, c)) = chars.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&text[start..at]);
            let mut end = at + c.len_utf8();
            if c == '\r' && chars.peek().is_some_and(|(_, n)| *n == '\n') {
                chars.next();
                end += 1;
            }
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `without_code`: each Custom code node's code swapped for its line count.
fn without_code(wf: &Value) -> Value {
    if code_nodes(wf).next().is_none() {
        return wf.clone();
    }
    let mut out = wf.clone();
    for node in out["graph"]["nodes"].as_array_mut().into_iter().flatten() {
        if node["type"] != CODE_TYPE || !node["config"].is_object() {
            continue;
        }
        let Some(lines) = node["config"]["code"].as_str().map(|code| py_lines(code).len()) else { continue };
        if let Some(cfg) = node["config"].as_object_mut() {
            cfg.shift_remove("code");
            cfg.insert("code_lines".into(), json!(lines));
        }
    }
    out
}

/// `with_saved_code`: a graph as `without_code` gave it, each Custom code node's stored code
/// put back while its `code_sha` still matches, `code_lines` dropped.
fn with_saved_code(graph: &Value, before: &Value) -> Value {
    if !graph["nodes"].is_array() {
        return graph.clone();
    }
    let stored: HashMap<String, &Value> =
        before["nodes"].as_array().into_iter().flatten().filter(|n| n["type"] == CODE_TYPE && n["config"].is_object()).map(|n| (pystr(&n["id"]), &n["config"])).collect();
    let mut out = graph.clone();
    for node in out["nodes"].as_array_mut().into_iter().flatten() {
        if node["type"] != CODE_TYPE || !node["config"].is_object() {
            continue;
        }
        let was = stored.get(&pystr(&node["id"])).copied().cloned().unwrap_or(json!({}));
        if let Some(cfg) = node["config"].as_object_mut() {
            cfg.shift_remove("code_lines");
            let sha = cfg.get("code_sha").cloned().unwrap_or(Value::Null);
            if !cfg.get("code").is_some_and(Value::is_string) && truthy(&sha) && sha == was["code_sha"] && was["code"].is_string() {
                cfg.insert("code".into(), was["code"].clone());
            }
        }
    }
    out
}

/// `_review_hint`: a run refused because Custom code waits for a person's Review says so
/// to the agent (`needs_review`, and a hint naming the nodes).
async fn review_hint(api: &Api, mut out: Value, workflow_id: &str, node_ids: &[String]) -> Value {
    let review = runner::code::REVIEW;
    let said = |value: &Value| if value.is_object() { text(value.get("message")) } else if truthy(value) { pystr(value) } else { String::new() };
    if !out.get("needs_review").is_some_and(truthy) && !said(&out["error"]).contains(review) {
        return out;
    }
    out["needs_review"] = json!(true);
    if out.get("hint").is_some_and(truthy) {
        return out;
    }
    let wf = store::get_workflow(api, workflow_id).await.ok().flatten().unwrap_or(json!({}));
    let labels: HashMap<String, String> = wf["graph"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|n| n.is_object())
        .map(|n| (pystr(&n["id"]), pystr(if truthy(&n["label"]) { &n["label"] } else { &n["id"] })))
        .collect();
    let held: Vec<String> = out["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s.is_object() && said(&s["error"]).contains(review))
        .map(|s| labels.get(&pystr(&s["id"])).cloned().unwrap_or_else(|| [&s["label"], &s["id"]].into_iter().find(|v| truthy(v)).map(pystr).unwrap_or_default()))
        .collect();
    let picked = if held.is_empty() { node_ids.iter().map(|i| labels.get(i).cloned().unwrap_or_else(|| i.clone())).collect() } else { held };
    let mut names: Vec<String> = Vec::new();
    for name in picked.into_iter().filter(|n| !n.is_empty()) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    if names.is_empty() {
        names.push("the Custom code node".into());
    }
    out["hint"] = json!(format!("Ask the user to press Review on {} (or run it once); a dry run works now.", names.join(", ")));
    out
}

fn short_id() -> String {
    uuid4().replace('-', "").chars().take(12).collect()
}

// --------------------------------------------------------------------------- catalog, list, read

async fn list_workflow_nodes(args: &Value, _who: &Value) -> Answer {
    let api = app()?;
    Ok(json!({"ok": true, "nodes": filter_nodes(list_nodes(&plugins(&api).await), &arg_str(args, "plugin"), &arg_str(args, "fields"))}))
}

async fn list_workflow_templates(args: &Value, _who: &Value) -> Answer {
    templates::list_workflow_templates(app()?, fields(args)).await
}

/// `_row`: one flat row, small enough that 30+ workflows fit one result.
fn row(w: &Value) -> Value {
    let desc = text(w.get("description"));
    let sig = &w["signature"];
    let signature = if truthy(sig) {
        let inputs: Vec<String> = sig["inputs"].as_array().into_iter().flatten().filter(|i| i.is_object()).map(|i| i.get("name").map(pystr).unwrap_or_default()).collect();
        let outputs: Vec<String> = sig["outputs"].as_array().into_iter().flatten().map(pystr).collect();
        format!("{} -> {}", inputs.join(","), outputs.join(","))
    } else {
        String::new()
    };
    let description = if desc.chars().count() <= 120 { desc } else { desc.chars().take(119).collect::<String>() + "…" };
    json!({
        "id": w.get("id"),
        "name": w.get("name"),
        "folder": w.get("folder").filter(|f| truthy(f)).cloned().unwrap_or(json!("")),
        "enabled": w.get("enabled").is_some_and(truthy),
        "trigger": w["trigger"].get("label").cloned().unwrap_or(json!("")),
        "owner": w["owner"].get("id").cloned().unwrap_or(json!("")),
        "last_run": w["last_run"].as_f64().unwrap_or(0.0) as i64,
        "nodes": w.get("node_count").filter(|n| truthy(n)).cloned().unwrap_or(json!(0)),
        "description": description,
        "signature": signature,
    })
}

/// The list rows (`store.list_workflows`).
async fn summaries(api: &Api) -> Result<Vec<Value>, String> {
    let triggers = trigger_types(&plugins(api).await);
    Ok(store::all_workflows(api).await?.iter().map(|wf| store::summary(wf, &triggers)).collect())
}

async fn list_workflows(_args: &Value, _who: &Value) -> Answer {
    let api = app()?;
    let rows = summaries(&api).await?;
    let mut owners = Vec::new();
    for owner in store::owners(&api).await? {
        let mut view = owner.owner();
        view["folders"] = json!(store::folders_of(&api, &text(view.get("id")), &[]).await?);
        owners.push(view);
    }
    Ok(json!({"ok": true, "workflows": rows.iter().map(row).collect::<Vec<_>>(), "owners": owners}))
}

async fn get_workflow(args: &Value, _who: &Value) -> Answer {
    let api = app()?;
    Ok(match store::get_workflow(&api, &arg_str(args, "workflow_id")).await? {
        Some(wf) => json!({"ok": true, "workflow": if arg_bool(args, "include_code") { wf } else { without_code(&wf) }}),
        None => json!({"ok": false, "error": NOT_FOUND}),
    })
}

// --------------------------------------------------------------------------- save

/// `save_workflow`: create or replace, held to the wire and lock rules.
async fn save(api: &Arc<Api>, args: &Value, who: &Value) -> Answer {
    let wid = arg_str(args, "workflow_id").trim().to_string();
    let before = if wid.is_empty() { None } else { store::get_workflow(api, &wid).await? }.unwrap_or(json!({}));
    let had = before.as_object().is_some_and(|b| !b.is_empty());
    let new_graph = match args.get("graph").filter(|g| !g.is_null()) {
        Some(graph) => with_saved_code(graph, &before["graph"]),
        None => before.get("graph").filter(|g| truthy(g)).cloned().unwrap_or_else(|| json!({"nodes": [], "edges": []})),
    };
    let specs = node_specs(&plugins(api).await);
    let sigs = code_edit::signatures(api, &new_graph).await;
    let misfits = check_wires(&new_graph, &specs, &sigs);
    if !misfits.is_empty() {
        let shown: Vec<&str> = misfits.iter().take(10).map(String::as_str).collect();
        return Ok(json!({"ok": false, "error": format!("Some data wires don't fit: {}", shown.join("; ")), "wires": misfits}));
    }
    if had && !arg_bool(args, "allow_locked_changes") {
        let held = locked_changes(&before["graph"], &new_graph);
        if !held.is_empty() {
            return Ok(json!({
                "ok": false,
                "error": format!("The user locked {}. Leave locked nodes and groups exactly as they are, or ask the user; pass allow_locked_changes=true only after they agree.", held.join(", ")),
                "locked": held,
            }));
        }
    }
    let name = [arg_str(args, "name"), arg_str(&before, "name")].into_iter().find(|n| !n.is_empty()).unwrap_or_else(|| "Untitled".into());
    let description = args.get("description").filter(|d| !d.is_null()).cloned().unwrap_or_else(|| json!(arg_str(&before, "description")));
    let enabled = if args.get("enabled").is_some_and(|e| !e.is_null()) { arg_bool(args, "enabled") } else { before.get("enabled").is_none_or(truthy) };
    let mut doc = json!({"name": name, "description": description, "enabled": enabled, "graph": new_graph});
    if !wid.is_empty() {
        doc["id"] = json!(wid);
    }
    let mut folder = args.get("folder").filter(|f| !f.is_null()).map(pystr);
    if !had {
        let (chosen, made_by) = agents_folder(api, folder, who).await;
        folder = chosen;
        if let Some(made_by) = made_by {
            doc["created_by"] = made_by;
        }
    }
    if let Some(folder) = folder {
        doc["folder"] = json!(folder);
    }
    let owner = args.get("owner").map_or_else(|| LOCAL.to_string(), pystr);
    let out = store::save_workflow(api.clone(), Fields::from_iter([("doc".into(), doc), ("owner".into(), json!(owner))])).await?;
    if out["ok"] != true {
        return Ok(json!({"ok": false, "error": out["error"]}));
    }
    let saved = out["workflow"].clone();
    if chat_allows(who).await {
        approve_workflow(api, &saved, "chat").await?;
    }
    reveal(api, &text(saved.get("id")), "saved", &changed_nodes(&before["graph"], &saved["graph"]), false, "");
    Ok(json!({"ok": true, "workflow": without_code(&saved)}))
}

async fn save_workflow(args: &Value, who: &Value) -> Answer {
    save(&app()?, args, who).await
}

async fn restore_workflow_version(args: &Value, who: &Value) -> Answer {
    let api = app()?;
    let wid = arg_str(args, "workflow_id");
    let found = store::get_workflow_version(api.clone(), fields(&json!({"workflow_id": wid, "version_id": arg_str(args, "version_id")}))).await?;
    if found["ok"] != true || !truthy(&found["workflow"]) {
        return Ok(json!({"ok": false, "error": "version not found"}));
    }
    let version = &found["workflow"];
    let restored = json!({
        "graph": version.get("graph").filter(|g| truthy(g)).cloned().unwrap_or_else(|| json!({"nodes": [], "edges": []})),
        "name": arg_str(version, "name"),
        "description": arg_str(version, "description"),
        "enabled": version.get("enabled").is_none_or(truthy),
        "workflow_id": wid,
        "allow_locked_changes": arg_bool(args, "allow_locked_changes"),
    });
    save(&api, &restored, who).await
}

// --------------------------------------------------------------------------- show

async fn show_workflow(args: &Value, _who: &Value) -> Answer {
    let api = app()?;
    let wid = arg_str(args, "workflow_id").trim().to_string();
    let wf = if wid.is_empty() { None } else { store::get_workflow(&api, &wid).await? };
    let Some(wf) = wf else { return Ok(json!({"ok": false, "error": NOT_FOUND})) };
    let graph = &wf["graph"];
    let present: Vec<String> = graph["nodes"].as_array().into_iter().flatten().map(|n| pystr(&n["id"])).collect();
    let mut wanted: Vec<String> = args["node_ids"].as_array().into_iter().flatten().map(pystr).collect();
    let group = arg_str(args, "group_id");
    if !group.trim().is_empty() {
        let groups = graph["groups"].as_array().cloned().unwrap_or_default();
        if !groups.iter().any(|g| g["id"] == group.trim()) {
            return Ok(json!({"ok": false, "error": format!("group not found: {group}")}));
        }
        wanted.extend(group_members(&groups, group.trim()));
    }
    let mut unique: Vec<String> = Vec::new();
    for id in wanted {
        if !unique.contains(&id) {
            unique.push(id);
        }
    }
    let (shown, missing): (Vec<String>, Vec<String>) = unique.into_iter().partition(|id| present.contains(id));
    let (title, body) = (arg_str(args, "title"), arg_str(args, "body"));
    let headline = if title.is_empty() { body.clone() } else { title };
    if !headline.trim().is_empty() && (!shown.is_empty() || !group.trim().is_empty()) {
        let named = args["node_ids"].as_array().is_some_and(|n| !n.is_empty());
        let target = if !group.trim().is_empty() && !named {
            json!(format!("workflows.group.{}", group.trim()))
        } else if shown.len() == 1 {
            json!(format!("workflows.node.{}", shown[0]))
        } else {
            json!(shown.iter().map(|n| format!("workflows.node.{n}")).collect::<Vec<_>>())
        };
        let params = fields(&json!({
            "target": target,
            "workflow_id": wid,
            "title": headline.trim().chars().take(120).collect::<String>(),
            "body": body.trim(),
        }));
        let played = crate::tools::panel::ui::panel_rpc(&api, "show", params, SHOW_WAIT).await;
        if truthy(&played["error"]) {
            return Ok(json!({"ok": false, "error": played["error"], "shown": shown, "missing": missing}));
        }
        return Ok(json!({"ok": true, "shown": shown, "missing": missing, "show_me": true}));
    }
    let select = args.get("select").is_none_or(|_| arg_bool(args, "select"));
    reveal(&api, &wid, "show", &shown, select && !shown.is_empty(), &arg_str(args, "note"));
    Ok(json!({"ok": true, "shown": shown, "missing": missing}))
}

/// `tour_workflow`: Next / Back through the workflow in the editor, the window's answer
/// (`{ok, completed, skipped, steps}`) once the person finishes or skips.
async fn tour_workflow(args: &Value, _who: &Value) -> Answer {
    let api = app()?;
    let wid = arg_str(args, "workflow_id").trim().to_string();
    let wf = if wid.is_empty() { None } else { store::get_workflow(&api, &wid).await? };
    let Some(wf) = wf else { return Ok(json!({"ok": false, "error": NOT_FOUND})) };
    let steps = match tour_steps(&wf["graph"], &args["steps"]) {
        Ok(steps) => steps,
        Err(why) => return Ok(json!({"ok": false, "error": why})),
    };
    let auto = arg_bool(args, "auto");
    if steps.is_empty() && !auto {
        return Ok(json!({"ok": false, "error": "give steps, or auto=true to build them from the graph"}));
    }
    let params = fields(&json!({"workflow_id": wid, "steps": steps, "auto": auto && steps.is_empty()}));
    Ok(crate::tools::panel::ui::panel_rpc(&api, "tour_workflow", params, TOUR_WAIT).await)
}

/// The tour's steps, each on nodes or a group of this workflow, or a window target.
fn tour_steps(graph: &Value, steps: &Value) -> Result<Vec<Value>, String> {
    let ids = |list: &Value| list.as_array().into_iter().flatten().map(|n| pystr(&n["id"])).collect::<Vec<_>>();
    let (present, groups) = (ids(&graph["nodes"]), ids(&graph["groups"]));
    let mut cleaned = Vec::new();
    for step in steps.as_array().into_iter().flatten() {
        if !step.is_object() {
            return Err("each step must be an object".into());
        }
        let said = |name: &str| step.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
        let (title, body) = (said("title"), said("body"));
        let nodes: Vec<String> = step["node_ids"].as_array().into_iter().flatten().map(pystr).filter(|n| present.contains(n)).collect();
        let group = said("group_id");
        let target = &step["target"];
        let mut row = if !nodes.is_empty() {
            json!({"node_ids": nodes})
        } else if groups.contains(&group) {
            json!({"group_id": group})
        } else if (target.is_string() || target.is_object()) && truthy(target) {
            json!({"target": target})
        } else {
            return Err(format!("step {}: name node_ids or group_id from this workflow, or a target", cleaned.len() + 1));
        };
        let short: String = body.chars().take(48).collect();
        row["title"] = json!([title.clone(), short, "Step".into()].into_iter().find(|t| !t.is_empty()));
        row["body"] = json!(if body.is_empty() { title } else { body });
        cleaned.push(row);
    }
    Ok(cleaned)
}

// --------------------------------------------------------------------------- folders

async fn move_workflow_folder(args: &Value, _who: &Value) -> Answer {
    store::move_workflow_folder(app()?, fields(args)).await
}

async fn add_workflow_folder(args: &Value, _who: &Value) -> Answer {
    store::add_workflow_folder(app()?, fields(args)).await
}

async fn export_workflow_folder(args: &Value, _who: &Value) -> Answer {
    bundles::export_workflow_folder(app()?, fields(args)).await
}

async fn import_workflow_bundle(args: &Value, _who: &Value) -> Answer {
    let mut call = fields(args);
    if let Some(raw) = args["bundle"].as_str() {
        match serde_json::from_str::<Value>(raw) {
            Ok(bundle) => call.insert("bundle".into(), bundle),
            Err(why) => return Ok(json!({"ok": false, "error": why.to_string()})),
        };
    }
    bundles::import_workflow_bundle(app()?, call).await
}

/// `bundles.copy_folder`: a whole folder copied (new ids, Run workflow steps re-pointed) or
/// moved into `owner_to`/`parent_path`.
async fn copy_workflow_folder(args: &Value, _who: &Value) -> Answer {
    let api = app()?;
    let mut out = bundles::copy_folder(&api, &arg_str(args, "owner_from"), &arg_str(args, "path"), &arg_str(args, "owner_to"), &arg_str(args, "parent_path"), arg_bool(args, "move")).await?;
    out["ok"] = json!(true);
    Ok(out)
}

async fn clear_workflow_runs(args: &Value, _who: &Value) -> Answer {
    store::clear_workflow_runs(app()?, fields(args)).await
}

async fn list_workflow_versions(args: &Value, _who: &Value) -> Answer {
    store::list_workflow_versions(app()?, fields(args)).await
}

async fn set_workflow_folder(args: &Value, _who: &Value) -> Answer {
    store::set_workflow_folder(app()?, fields(args)).await
}

async fn copy_workflow(args: &Value, _who: &Value) -> Answer {
    let api = app()?;
    let out = store::copy_workflow(api.clone(), fields(args)).await?;
    if out["ok"] == true {
        reveal(&api, &text(out["workflow"].get("id")), "saved", &[], false, "");
    }
    Ok(out)
}

async fn delete_workflow(args: &Value, who: &Value) -> Answer {
    let api = app()?;
    let wid = arg_str(args, "workflow_id").trim().to_string();
    if !arg_bool(args, "confirmed") && !chat_allows(who).await {
        let Some(wf) = store::get_workflow(&api, &wid).await? else { return Ok(json!({"ok": false, "error": NOT_FOUND})) };
        let owner = &wf["owner"];
        let name = Some(arg_str(&wf, "name")).filter(|n| !n.is_empty()).unwrap_or_else(|| wid.clone());
        let shared = if owner["kind"] == "shared" {
            format!(" and everyone in {} loses it", Some(arg_str(owner, "label")).filter(|l| !l.is_empty()).unwrap_or_else(|| "the space".into()))
        } else {
            String::new()
        };
        return Ok(json!({
            "ok": false,
            "needs_confirmation": true,
            "error": format!("Deleting “{name}” can't be undone{shared}. Ask the user with ducky_ask_user (yes / no) first; only after they say yes, call again with confirmed=true."),
        }));
    }
    let out = store::delete_workflow(api.clone(), fields(&json!({"workflow_id": wid}))).await?;
    if out["ok"] != true {
        return Ok(out);
    }
    reveal(&api, &wid, "deleted", &[], false, "");
    Ok(json!({"ok": true, "id": wid}))
}

// --------------------------------------------------------------------------- find and templates

async fn find_workflows(args: &Value, _who: &Value) -> Answer {
    let api = app()?;
    let limit = Some(arg_int(args, "limit")?).filter(|n| *n != 0).unwrap_or(6).clamp(1, 20) as usize;
    let mut found = finder::find(&arg_str(args, "task"), &summaries(&api).await?, &templates::list_templates(&api).await?, limit);
    found["hint"] = json!(if truthy(&found["workflows"]) {
        "Run the best saved workflow with run_workflow, or show it with show_workflow if the user wants to check it first."
    } else {
        "No saved workflow fits. Do the work now and don't mention workflows. Use a template only when the person asked for a workflow."
    });
    let mut out = json!({"ok": true});
    for (key, value) in found.as_object().into_iter().flatten() {
        out[key.as_str()] = value.clone();
    }
    Ok(out)
}

fn node_ids(wf: &Value) -> Vec<String> {
    wf["graph"]["nodes"].as_array().into_iter().flatten().map(|n| pystr(&n["id"])).collect()
}

async fn create_workflow_from_template(args: &Value, who: &Value) -> Answer {
    let api = app()?;
    let folder = agents_folder(&api, Some(arg_str(args, "folder")), who).await.0.unwrap_or_default();
    let owner = args.get("owner").map_or_else(|| LOCAL.to_string(), pystr);
    let call = json!({"template_id": arg_str(args, "template_id"), "owner": owner, "parent_path": folder, "name": arg_str(args, "name")});
    let out = templates::use_workflow_template(api.clone(), fields(&call)).await?;
    if out["ok"] != true {
        // The panel says it short; the agent is told where to look (`use_template`'s LookupError).
        let error = if out["error"] == "template not found" { json!("template not found; list them with list_workflow_templates") } else { out["error"].clone() };
        return Ok(json!({"ok": false, "error": error}));
    }
    if out["shape"] == "bundle" {
        let bundle: Fields = ["folder", "owner", "workflows", "outside"].iter().map(|k| (k.to_string(), out[*k].clone())).collect();
        let main_id = text(out.get("main"));
        let main = if main_id.is_empty() { None } else { store::get_workflow(&api, &main_id).await? };
        if let Some(main) = &main {
            reveal(&api, &main_id, "saved", &node_ids(main), false, "");
        }
        return Ok(json!({"ok": true, "bundle": bundle, "workflow": main, "from_template": out["template"]}));
    }
    let saved = &out["workflow"];
    reveal(&api, &text(saved.get("id")), "saved", &node_ids(saved), false, "");
    Ok(json!({"ok": true, "workflow": saved, "from_template": out["template"]}))
}

async fn save_workflow_template(args: &Value, _who: &Value) -> Answer {
    let graph = args.get("graph").filter(|g| !g.is_null()).map(dumps).unwrap_or_default();
    let call = json!({
        "name": arg_str(args, "name"), "description": arg_str(args, "description"), "graph_json": graph,
        "template_id": arg_str(args, "template_id"), "icon": arg_str(args, "icon"), "category": arg_str(args, "category"),
        "owner": arg_str(args, "owner"), "folder": arg_str(args, "folder"),
    });
    templates::save_workflow_template(app()?, fields(&call)).await
}

async fn delete_workflow_template(args: &Value, _who: &Value) -> Answer {
    let mut out = templates::delete_workflow_template(app()?, fields(args)).await?;
    if out["ok"] == true {
        out["id"] = json!(arg_str(args, "template_id").trim());
    }
    Ok(out)
}

// --------------------------------------------------------------------------- runs

/// `release_plugin_of`: the plugin a release workflow publishes (its Find the plugin repo
/// step's `plugin`, a `{{field}}` read from the payload or the input's default), else ''.
async fn release_plugin_of(api: &Api, workflow_id: &str, payload: &Fields) -> String {
    let wf = store::get_workflow(api, workflow_id).await.ok().flatten().unwrap_or(json!({}));
    let nodes: Vec<&Value> = wf["graph"]["nodes"].as_array().into_iter().flatten().filter(|n| n.is_object()).collect();
    let Some(finder) = nodes.iter().find(|n| n["type"] == "tool.call" && REPO_FINDERS.iter().any(|f| n["config"]["name"] == *f)) else { return String::new() };
    let cfg = &finder["config"];
    let mut call = cfg["arguments"].as_object().cloned().unwrap_or_default();
    if call.is_empty() && truthy(&cfg["arguments_json"]) {
        call = serde_json::from_str::<Value>(&pystr(&cfg["arguments_json"])).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
    }
    let value = call.get("plugin").filter(|p| truthy(p)).map(pystr).unwrap_or_default().trim().to_string();
    let field = if value.starts_with("{{") && value.ends_with("}}") && value.len() >= 4 { value[2..value.len() - 2].trim().to_string() } else { String::new() };
    if field.is_empty() {
        return value;
    }
    if let Some(given) = payload.get(&field).filter(|v| truthy(v)) {
        return pystr(given).trim().to_string();
    }
    for node in nodes.iter().filter(|n| n["type"] == "flow.input") {
        for input in node["config"]["inputs"].as_array().into_iter().flatten() {
            if input["name"] == field.as_str() && truthy(&input["default"]) {
                return pystr(&input["default"]).trim().to_string();
            }
        }
    }
    String::new()
}

/// `_failed_step_lines`: the failed step's name and the end of its output.
fn failed_step_lines(steps: &Value) -> Vec<String> {
    let Some(step) = steps.as_array().into_iter().flatten().rfind(|s| s.is_object() && s["ok"] == false) else { return Vec::new() };
    let name = [&step["label"], &step["type"], &step["id"]].into_iter().find(|v| truthy(v)).map(pystr).unwrap_or_else(|| "None".into());
    let mut lines = vec![format!("Failed step: {name}")];
    let (mut todo, mut tail) = (VecDeque::from([step.clone()]), String::new());
    while tail.is_empty() {
        let Some(item) = todo.pop_front() else { break };
        match item {
            Value::Object(fields) => {
                tail = fields.get("output_tail").filter(|t| truthy(t)).map(pystr).unwrap_or_default();
                todo.extend(fields.into_iter().map(|(_, v)| v).filter(|v| v.is_object() || v.is_array()));
            }
            Value::Array(items) => todo.extend(items),
            _ => {}
        }
    }
    if !tail.trim().is_empty() {
        let kept = py_lines(tail.trim());
        let last = kept[kept.len().saturating_sub(20)..].join("\n");
        let chars: Vec<char> = last.chars().collect();
        lines.push(format!("Last output:\n{}", chars[chars.len().saturating_sub(2000)..].iter().collect::<String>()));
    }
    lines
}

/// `_tell_caller`: a background run ended, one notice to the chat that started it.
async fn tell_caller(api: &Api, chat: &str, workflow_id: &str, out: &Value) {
    if chat.is_empty() {
        return;
    }
    let wf = store::get_workflow(api, workflow_id).await.ok().flatten().unwrap_or(json!({}));
    let name = Some(arg_str(&wf, "name")).filter(|n| !n.is_empty()).unwrap_or_else(|| workflow_id.to_string());
    let ok = truthy(&out["ok"]);
    let state = if ok { "ok".to_string() } else { format!("failed: {}", Some(arg_str(out, "error")).filter(|e| !e.is_empty()).unwrap_or_else(|| "unknown error".into())) };
    let mut lines = vec![format!("[Workflow] {name} finished: {state} (run `{}`).", arg_str(out, "run"))];
    if !ok {
        lines.extend(failed_step_lines(&out["steps"]));
    }
    let said = arg_str(out, "text").trim().to_string();
    if !said.is_empty() {
        lines.push(said.chars().take(2000).collect());
    }
    if truthy(&out["outputs"]) {
        lines.push(format!("Outputs: {}", dumps_ascii(&out["outputs"]).chars().take(2000).collect::<String>()));
    }
    let text = lines.join("\n");
    // A run that went fine is news for the person, not work for the ducky: it lands in the
    // chat without a turn (a turn resends the whole chat), unless the ducky said it waits for it.
    if ok {
        let said = crate::agent::teams::tools::chat_with_messages(api, chat).await.ok().flatten();
        let messages = said.as_ref().and_then(|conv| conv["messages"].as_array()).map(Vec::as_slice).unwrap_or_default();
        if !waits_for(messages, &arg_str(out, "run")) {
            let note = json!({"role": "user", "content": text, "ts": crate::store::now()});
            if crate::agent::teams::tools::append_message(api, chat, note).await == Ok(true) {
                return;
            }
        }
    }
    if let Ok(mail) = crate::agent::teams::broker::shared(api).await {
        let _ = mail.notice(&format!("workflow:{workflow_id}"), chat, &text, crate::store::now()).await;
    }
}

/// The chat's last ducky reply ended its turn on `WAITING: <this run>`.
fn waits_for(messages: &[Value], run: &str) -> bool {
    let last = messages.iter().rev().find(|m| m["role"] == "assistant");
    let said = last.map(|m| m["content"].as_str().map(str::to_string).unwrap_or_else(|| m["content"].to_string())).unwrap_or_default();
    !run.is_empty() && said.contains("WAITING") && said.contains(run)
}

/// Plugin releases this app started and is still running, each with at most one request
/// queued behind it: the newest wins, and it builds from main as main is when it starts.
static RELEASES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Option<(Value, Value)>>>> = std::sync::LazyLock::new(Default::default);

fn releases() -> std::sync::MutexGuard<'static, HashMap<String, Option<(Value, Value)>>> {
    RELEASES.lock().unwrap_or_else(|e| e.into_inner())
}

/// The release of `plugin` ended: start the one queued behind it, if any.
fn start_queued(plugin: &str) {
    if plugin.is_empty() {
        return;
    }
    if let Some((args, who)) = releases().remove(plugin).flatten() {
        tokio::spawn(async move {
            let run: std::pin::Pin<Box<dyn std::future::Future<Output = Answer> + Send>> = Box::pin(async move { run_workflow(&args, &who).await });
            let _ = run.await;
        });
    }
}

/// A run whose process ended mid-run (Ducky closed or restarted) never reaches
/// `tell_caller`: the scheduler's tick finds it and tells the chat that started it, once.
pub(crate) async fn tell_orphans(api: &Api) {
    let ended = tokio::task::spawn_blocking(|| runner::live_runs::orphans(&crate::app_data_dir())).await.unwrap_or_default();
    for (wid, rid, chat) in ended {
        let why = format!("{} Ducky closed or restarted before it finished; nothing after the last finished step ran.", runner::live_runs::PROCESS_ENDED);
        tell_caller(api, &chat, &wid, &json!({"ok": false, "error": why, "id": wid, "run": rid})).await;
    }
}

/// `run_workflow`: starts the run on its own thread (it lives as long as the app, whatever
/// the tool call does) and answers at once; `wait` answers with the whole result.
async fn run_workflow(args: &Value, who: &Value) -> Answer {
    let api = app()?;
    let wid = arg_str(args, "workflow_id");
    let payload: Fields = args["payload"].as_object().into_iter().flatten().filter(|(k, _)| !matches!(k.as_str(), "_person_started" | "_spend_approved")).map(|(k, v)| (k.clone(), v.clone())).collect();
    let plugin = release_plugin_of(&api, &wid, &payload).await;
    let wait = arg_bool(args, "wait");
    let chat = conv(who);
    let caller = Some(arg_str(args, "caller_conv_id").trim().to_string()).filter(|c| !c.is_empty()).unwrap_or_else(|| chat.clone());
    let run_id = Some(arg_str(args, "_queued_run_id")).filter(|r| !r.is_empty()).unwrap_or_else(short_id);
    if !wait {
        reveal(&api, &wid, "saved", &[], false, "");
    }
    let start = Start {
        trigger_id: arg_str(args, "trigger_id"),
        payload,
        prompt: arg_str(args, "prompt"),
        files: args.get("files").filter(|f| !f.is_null()).cloned(),
        caller_conv_id: caller.clone(),
        run_id: run_id.clone(),
        run_chat: chat,
        ..Start::default()
    };
    let (worker, id) = (api.clone(), wid.clone());
    let rt = Handle::current();
    let begin = move || tokio::task::spawn_blocking(move || runner::run_workflow(worker, rt, &id, start));
    let running = if plugin.is_empty() {
        begin()
    } else {
        // Check, start and record as one: two calls can't both pass.
        let _held = crate::plugins::releases::RELEASE_START.lock().await;
        let busy = crate::plugins::releases::release_busy(api.clone(), &plugin, "").await?;
        if !busy.is_empty() {
            if let Some(slot) = releases().get_mut(&plugin) {
                // A fix pushed mid-release: one run after this one, not a refusal and a retry turn.
                let mut queued = args.clone();
                queued["_queued_run_id"] = json!(run_id);
                *slot = Some((queued, who.clone()));
                return Ok(json!({"ok": true, "run_id": run_id, "status": "queued", "workflow": wid, "note": format!("{plugin}: {busy}. This run starts from main when that one ends (a newer request replaces it); you hear when it finishes.")}));
            }
            return Ok(json!({"ok": false, "error": format!("{plugin}: {busy}. Wait for it or stop it first.")}));
        }
        let running = begin();
        releases().insert(plugin.clone(), None);
        if release_run_seen(&wid, &run_id, &running).await {
            let clone = plugin_repo(&plugin).await;
            crate::plugins::releases::start_release_run(api.clone(), &plugin, &wid, &run_id, &caller, &arg_str(args, "plan_step_id"), &clone).await?;
        }
        running
    };
    if !wait {
        let (api, wid2, rid) = (api.clone(), wid.clone(), run_id.clone());
        tokio::spawn(async move {
            let out = running.await.unwrap_or_else(|why| json!({"ok": false, "error": why.to_string(), "id": wid2, "run": rid}));
            tell_caller(&api, &caller, &wid2, &out).await;
            start_queued(&plugin);
        });
        return Ok(json!({"ok": true, "run_id": run_id, "status": "running", "workflow": wid}));
    }
    let out = running.await.unwrap_or_else(|why| json!({"ok": false, "error": why.to_string(), "id": wid, "run": run_id}));
    start_queued(&plugin);
    if truthy(&out["ok"]) {
        reveal(&api, &wid, "saved", &[], false, "");
    }
    Ok(review_hint(&api, out, &wid, &[]).await)
}

/// `start_background_run` (`workflow_start` on `/__panel_rpc`): a tool server outside this
/// process hands an agent's run here, so it lives as long as the app. The caller chat hears
/// when it ends; one run id starts once.
pub fn start_background_run(api: Arc<Api>, params: Fields) {
    static STARTED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::LazyLock::new(Default::default);
    let s = |name: &str| params.get(name).map(pystr).unwrap_or_default();
    let (wid, run_id, caller) = (s("workflow_id"), s("run_id"), s("caller"));
    if !run_id.is_empty() && !STARTED.lock().unwrap_or_else(|e| e.into_inner()).insert(run_id.clone()) {
        return;
    }
    let payload: Fields = params.get("payload").and_then(Value::as_object).into_iter().flatten().filter(|(k, _)| !matches!(k.as_str(), "_person_started" | "_spend_approved")).map(|(k, v)| (k.clone(), v.clone())).collect();
    let start = Start {
        trigger_id: s("trigger_id"),
        payload,
        prompt: s("prompt"),
        files: params.get("files").filter(|f| f.is_array()).cloned(),
        caller_conv_id: caller.clone(),
        run_id: run_id.clone(),
        // The chat whose ducky called run_workflow: the run's commands go under its say-so.
        run_chat: s("started_by"),
        ..Start::default()
    };
    let rt = Handle::current();
    tokio::spawn(async move {
        let (worker, id) = (api.clone(), wid.clone());
        let out = tokio::task::spawn_blocking(move || runner::run_workflow(worker, rt, &id, start)).await;
        let out = out.unwrap_or_else(|why| json!({"ok": false, "error": why.to_string(), "id": wid, "run": run_id}));
        tell_caller(&api, &caller, &wid, &out).await;
    });
}

/// `_record_release_run`'s wait: true once the run started just now is in the live runs
/// (`release_busy` reads them), false when it ended first or never showed up.
async fn release_run_seen<T>(workflow_id: &str, run_id: &str, running: &tokio::task::JoinHandle<T>) -> bool {
    let deadline = tokio::time::Instant::now() + RELEASE_SEEN_WAIT;
    while !running.is_finished() && tokio::time::Instant::now() < deadline {
        let (wid, rid) = (workflow_id.to_string(), run_id.to_string());
        let seen = tokio::task::spawn_blocking(move || runner::live_runs::runs(&crate::app_data_dir(), &wid).iter().any(|r| r["run"] == rid.as_str()));
        if seen.await.unwrap_or(false) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// `resolve_plugin_repo(plugin)["repo"]`: the plugin's clone, '' when not found.
async fn plugin_repo(plugin: &str) -> String {
    let Some(find) = crate::plugins::tools().remove("ducky_plugin_find_repo") else { return String::new() };
    let out = find(json!({"plugin": plugin}), json!({})).await;
    let found = out["content"][0]["text"].as_str().and_then(|t| serde_json::from_str::<Value>(t).ok()).unwrap_or_default();
    found.get("repo").filter(|r| truthy(r)).map(pystr).unwrap_or_default()
}

async fn run_workflow_node(args: &Value, who: &Value) -> Answer {
    let api = app()?;
    let (wid, nid, chat) = (arg_str(args, "workflow_id"), arg_str(args, "node_id"), conv(who));
    let (worker, w, n) = (api.clone(), wid.clone(), nid.clone());
    let out = runner::blocking(move |rt| runner::run_node(worker, rt, &w, &n, false, &[], &chat)).await?;
    if truthy(&out["ok"]) {
        reveal(&api, &wid, "saved", std::slice::from_ref(&nid), false, "");
    }
    Ok(review_hint(&api, out, &wid, &[nid]).await)
}

async fn stop_workflow(args: &Value, _who: &Value) -> Answer {
    runner::stop_workflow(app()?, fields(args)).await
}

async fn emit_workflow_trigger(args: &Value, who: &Value) -> Answer {
    let api = app()?;
    let (tid, chat) = (arg_str(args, "trigger_id"), conv(who));
    let payload = args["payload"].as_object().cloned().unwrap_or_default();
    runner::blocking(move |rt| runner::emit_trigger(api, rt, &tid, payload, &chat)).await
}

// --------------------------------------------------------------------------- custom code

async fn get_workflow_node_code(args: &Value, _who: &Value) -> Answer {
    let api = app()?;
    code_edit::node_code(&api, &arg_str(args, "workflow_id"), &arg_str(args, "node_id"), None, "").await
}

async fn edit_workflow_node_code(args: &Value, who: &Value) -> Answer {
    let api = app()?;
    let (wid, nid) = (arg_str(args, "workflow_id"), arg_str(args, "node_id"));
    let edit = Edit {
        code: args["code"].as_str().map(str::to_string),
        edits: args["edits"].as_array().cloned().unwrap_or_default(),
        revert: arg_bool(args, "revert"),
        expected_sha: args.get("expected_sha").filter(|s| !s.is_null()).map(pystr).unwrap_or_default(),
        allow_locked_changes: arg_bool(args, "allow_locked_changes"),
        person: false,
        chat_allows: chat_allows(who).await,
    };
    let mut out = code_edit::edit_node_code(&api, &wid, &nid, edit).await?;
    let saved = out.as_object_mut().and_then(|o| o.shift_remove("workflow"));
    if let Some(saved) = saved.filter(|s| truthy(s) && out["ok"] == true) {
        reveal(&api, &text(saved.get("id")), "saved", &[nid], false, "");
    }
    Ok(out)
}

async fn test_workflow_node(args: &Value, who: &Value) -> Answer {
    let api = app()?;
    let (wid, nid) = (arg_str(args, "workflow_id"), arg_str(args, "node_id"));
    let draft = DraftRun {
        code: args["code"].as_str().map(str::to_string),
        inputs: args["inputs"].as_object().cloned(),
        settings: args.get("settings").filter(|s| s.is_object()).cloned(),
        dry_run: args.get("dry_run").is_none_or(|_| arg_bool(args, "dry_run")),
        person: false,
        run_chat: conv(who),
    };
    let (worker, w, n) = (api.clone(), wid.clone(), nid.clone());
    let out = runner::blocking(move |rt| runner::run_code_draft(worker, rt, &w, &n, draft)).await?;
    Ok(review_hint(&api, out, &wid, &[nid]).await)
}

async fn workflow_code_api(args: &Value, _who: &Value) -> Answer {
    codegen::workflow_code_api(app()?, fields(args)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_is_in_the_contract() {
        for name in tools().into_keys() {
            assert!(crate::tools::listing(name).is_some(), "{name} is not in tool_contract.json");
        }
    }

    #[test]
    fn only_a_run_the_ducky_waits_for_wakes_it() {
        let said = |text: &str| vec![json!({"role": "assistant", "content": text}), json!({"role": "user", "content": "[Workflow] x finished"})];
        assert!(waits_for(&said("Started it.\n\nWAITING: release run `abc123`."), "abc123"));
        assert!(!waits_for(&said("WAITING: release run `abc123`."), "zzz999"));
        assert!(!waits_for(&said("Done, it is live."), "abc123"));
        assert!(!waits_for(&said("WAITING: run abc123"), ""));
        assert!(!waits_for(&[], "abc123"));
        let blocks = vec![json!({"role": "assistant", "content": [{"type": "text", "text": "WAITING: run abc123"}]})];
        assert!(waits_for(&blocks, "abc123"));
    }

    #[tokio::test]
    async fn a_release_asked_for_while_one_runs_is_queued_once() {
        releases().insert("queue-test".into(), None);
        for n in 0..2 {
            let args = json!({"workflow_id": "w", "prompt": format!("fix {n}")});
            *releases().get_mut("queue-test").unwrap() = Some((args, json!({})));
        }
        assert_eq!(releases()["queue-test"].as_ref().unwrap().0["prompt"], "fix 1");
        releases().insert("queue-test".into(), None);
        start_queued("queue-test");
        assert!(!releases().contains_key("queue-test"));
        start_queued("");
    }

    #[test]
    fn a_team_members_new_workflow_goes_under_its_team() {
        assert_eq!(filed(None, "Crew"), Some("Made by agents/Crew".into()));
        assert_eq!(filed(Some(" ".into()), "Crew"), Some("Made by agents/Crew".into()));
        assert_eq!(filed(Some("Mine".into()), "Crew"), Some("Mine".into()));
        assert_eq!(filed(None, ""), None);
    }

    #[test]
    fn tour_steps_keep_known_nodes_groups_and_targets() {
        let graph = json!({"nodes": [{"id": "a"}], "groups": [{"id": "g"}]});
        let steps = json!([{"node_ids": ["a", "zz"], "body": "Reads it"}, {"group_id": "g", "title": "Box"}, {"target": "workflows.toolbar.run"}]);
        assert_eq!(tour_steps(&graph, &steps).unwrap(), vec![
            json!({"node_ids": ["a"], "title": "Reads it", "body": "Reads it"}),
            json!({"group_id": "g", "title": "Box", "body": "Box"}),
            json!({"target": "workflows.toolbar.run", "title": "Step", "body": ""}),
        ]);
        assert_eq!(tour_steps(&graph, &json!([{"node_ids": ["zz"]}])), Err("step 1: name node_ids or group_id from this workflow, or a target".into()));
        assert_eq!(tour_steps(&graph, &json!([1])), Err("each step must be an object".into()));
        assert!(bad_step(&json!([{}, "x"])).is_some_and(|why| why.contains("steps.1\n") && why.ends_with("input_type=str]")));
        assert_eq!(bad_step(&json!([{}])), None);
    }

    #[test]
    fn code_is_left_out_of_reads_and_put_back_on_save() {
        let wf = json!({"id": "w", "graph": {"nodes": [{"id": "c", "type": CODE_TYPE, "config": {"code": "a\r\nb\rc\n", "code_sha": "s"}}, {"id": "t", "type": "text.template", "config": {"code": "x"}}]}});
        let read = without_code(&wf);
        assert_eq!(read["graph"]["nodes"][0]["config"], json!({"code_sha": "s", "code_lines": 3}));
        assert_eq!(read["graph"]["nodes"][1]["config"]["code"], "x");
        let back = with_saved_code(&read["graph"], &wf["graph"]);
        assert_eq!(back["nodes"][0]["config"], json!({"code_sha": "s", "code": "a\r\nb\rc\n"}));
        let stale = with_saved_code(&json!({"nodes": [{"id": "c", "type": CODE_TYPE, "config": {"code_sha": "other"}}]}), &wf["graph"]);
        assert_eq!(stale["nodes"][0]["config"], json!({"code_sha": "other"}));
    }

    #[test]
    fn rows_are_flat_and_short() {
        let long = "x".repeat(130);
        let row = row(&json!({"id": "a", "name": "A", "folder": null, "enabled": 1, "trigger": {"label": "Chat"}, "owner": {"id": "local"}, "last_run": 12.9,
            "node_count": 3, "description": long, "signature": {"inputs": [{"name": "p"}, {"name": "q"}], "outputs": ["r"]}}));
        assert_eq!(row["folder"], "");
        assert_eq!(row["last_run"], 12);
        assert_eq!(row["trigger"], "Chat");
        assert_eq!(row["signature"], "p,q -> r");
        assert_eq!(row["description"].as_str().map(|d| d.chars().count()), Some(120));
    }

    #[test]
    fn a_failed_step_shows_the_end_of_its_output() {
        let tail: String = (1..=25).map(|n| format!("line {n}\n")).collect();
        let steps = json!([{"ok": true, "label": "Fine"}, {"ok": false, "label": "Build", "result": {"inner": [{"output_tail": tail}]}}]);
        let lines = failed_step_lines(&steps);
        assert_eq!(lines[0], "Failed step: Build");
        assert!(lines[1].starts_with("Last output:\nline 6\n") && lines[1].ends_with("line 25"));
        assert!(failed_step_lines(&json!([{"ok": true}])).is_empty());
    }

    #[test]
    fn splitlines_like_python() {
        assert_eq!(py_lines("a\r\nb\n\nc"), ["a", "b", "", "c"]);
        assert_eq!(py_lines("a\n"), ["a"]);
        assert!(py_lines("").is_empty());
    }
}

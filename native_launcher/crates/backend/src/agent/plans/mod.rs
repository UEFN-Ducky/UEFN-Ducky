//! Plans: a chat's tree of steps, its team's one plan, and templates. The panel's plan
//! methods (`panel_api_settings.py` plan section, `panel_api_plan_progress.py`).
//!
//! `plan_launch` and `plan_set_planned_assignee` seat agents, so they are team methods
//! (`agent::teams::swarm_create`).

pub mod after;
pub mod hooks;
pub mod review;
pub mod rules;
pub mod store;
pub mod team;
pub mod ticks;
pub mod tree;

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::Path;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use rules::{Actor, NodeEdit, PlanEdit};
use store::Res;
use tree::{outline, progress, s, Doc};

type Fields = Map<String, Value>;

/// Every plan method, by its name in `api_contract.json`.
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::Anyone }),)*])
        };
    }
    table! {
        get_plan, list_plans, delete_plan, create_plan, update_plan, copy_plan,
        plan_add_node, plan_update_node, plan_delete_node, plan_progress,
        list_plan_templates, get_plan_template, create_plan_template, update_plan_template,
        delete_plan_template, instantiate_plan_template, save_plan_as_template,
    }
}

/// For the parity tests: the pure plan rules on a plan the test makes up.
/// `POST /__rs/plans/{review|prompt|next_tick|reports|assignment_events}`.
pub fn routes(api: Arc<Api>) -> Router {
    let handler = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&what, &body)) };
    Router::new().route("/__rs/plans/{what}", post(handler)).with_state(api)
}

fn probe(what: &str, body: &Value) -> Value {
    let plan = &body["plan"];
    match what {
        "review" => Value::Array(review::plan_review(plan, &review::NoAdvice)),
        "prompt" => json!(ticks::prompt_block(plan, body["max_nodes"].as_u64().unwrap_or(40) as usize)),
        "next_tick" => ticks::next_tick(plan).unwrap_or(Value::Null),
        "reports" => {
            let caller = hooks::Caller { conv_id: s(&body["conv_id"]), ducky_name: s(&body["ducky_name"]) };
            Value::Array(hooks::completion_reports(&body["before"], &body["after"], &caller))
        }
        "assignment_events" => Value::Array(hooks::assignment_events(&body["before"], &body["after"], body["chats"].as_array().map(Vec::as_slice).unwrap_or_default())),
        _ => json!({"ok": false, "error": format!("no plan probe {what}")}),
    }
}

// --------------------------------------------------------------------------- arguments

fn text(args: &Fields, name: &str) -> String {
    s(args.get(name).unwrap_or(&Value::Null))
}

/// A string argument that was sent (null = not sent).
fn sent(args: &Fields, name: &str) -> Option<String> {
    args.get(name).filter(|v| !v.is_null()).map(s)
}

/// `x if x else None`: an empty string is not sent.
fn given(args: &Fields, name: &str) -> Option<String> {
    Some(text(args, name)).filter(|v| !v.is_empty())
}

fn list(args: &Fields, name: &str) -> Option<Value> {
    args.get(name).filter(|v| !v.is_null()).cloned()
}

/// `project_root if project_root is not None else PanelSettings.load().uefn_project_root`.
async fn root(api: &Api, args: &Fields, name: &str) -> Res<String> {
    match sent(args, name) {
        Some(root) => Ok(root.trim().to_string()),
        None => Ok(s(crate::api::settings::load(api).await?.get("uefn_project_root")).trim().to_string()),
    }
}

fn refused(err: String) -> Value {
    json!({"ok": false, "error": err})
}

fn answer(reply: Res<Value>) -> Result<Value, String> {
    Ok(reply.unwrap_or_else(refused))
}

/// A template has no progress.
fn plan_reply(plan: &Doc) -> Value {
    let doc = Value::Object(plan.clone());
    json!({
        "ok": true,
        "progress": if doc["kind"] == "template" { Value::Null } else { progress(&doc) },
        "outline": outline(tree::nodes_of(&doc), true),
        "plan": doc,
    })
}

fn template_reply(doc: &Doc) -> Value {
    let doc = Value::Object(doc.clone());
    json!({"ok": true, "outline": outline(tree::nodes_of(&doc), false), "template": doc})
}

/// Push the new plan to the windows (not a template) and answer with it.
fn pushed(api: &Api, plan: Doc) -> Value {
    if plan.get("kind").is_none_or(|kind| kind != "template") {
        store::push_plan_updated(api, &plan);
    }
    plan_reply(&plan)
}

// --------------------------------------------------------------------------- chat plans

/// The chat's open steps in its team's plan, else its own plan.
pub async fn get_plan(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let chat_id = text(&args, "chat_id");
    let root = match root(&api, &args, "project_root").await {
        Ok(root) => root,
        Err(err) => return Ok(json!({"ok": false, "plan": null, "error": err})),
    };
    let plan = match team::load_plan_view(&api, &chat_id, &root).await {
        Ok(plan) => plan,
        Err(err) => return Ok(json!({"ok": false, "plan": null, "error": err})),
    };
    let plan = match plan {
        Some(plan) if !store_truthy(&plan["assigned_from"]) => Some(team::with_team_links(&api, plan, &chat_id, &root).await),
        other => other,
    };
    let plan = plan.unwrap_or(Value::Null);
    Ok(json!({"ok": true, "progress": progress(&plan), "outline": outline(tree::nodes_of(&plan), true), "plan": plan}))
}

fn store_truthy(value: &Value) -> bool {
    crate::store::pyjson::truthy(value)
}

pub async fn list_plans(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    let root = root(&api, &Fields::new(), "project_root").await?;
    answer(store::list_plans(&api, &root).await.map(|plans| json!({"ok": true, "plans": plans})))
}

pub async fn delete_plan(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let root = root(&api, &args, "project_root").await?;
    answer(store::delete_plan(&api, &text(&args, "chat_id"), &root).await.map(|deleted| json!({"ok": true, "deleted": deleted})))
}

pub async fn create_plan(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let root = root(&api, &args, "project_root").await?;
    let new = store::NewPlan {
        title: text(&args, "title"),
        overview: text(&args, "overview"),
        body_markdown: text(&args, "body_markdown"),
        nodes: list(&args, "nodes"),
        todos: list(&args, "todos"),
        template_id: None,
    };
    // The person decides; only agents keep to their team's plan.
    answer(store::create_plan(&api, &text(&args, "chat_id"), new, &root, false).await.map(|plan| pushed(&api, plan)))
}

pub async fn update_plan(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let root = root(&api, &args, "project_root").await?;
    let edit = PlanEdit {
        title: given(&args, "title"),
        overview: given(&args, "overview"),
        body_markdown: given(&args, "body_markdown"),
        nodes: list(&args, "nodes"),
        todos: list(&args, "todos"),
        merge: args.get("merge").is_none_or(store_truthy),
        status: given(&args, "status"),
        reason: String::new(),
    };
    answer(store::update_plan(&api, &text(&args, "chat_id"), edit, &root).await.map(|plan| pushed(&api, plan)))
}

pub async fn copy_plan(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let source_root = root(&api, &args, "source_project_root").await?;
    let dest_root = root(&api, &args, "dest_project_root").await?;
    let copied = store::copy_plan(&api, &text(&args, "source_chat_id"), &text(&args, "dest_chat_id"), &source_root, &dest_root).await;
    answer(copied.map(|plan| {
        store::push_plan_updated(&api, &plan);
        let doc = Value::Object(plan);
        json!({"ok": true, "progress": progress(&doc), "plan": doc})
    }))
}

/// A template edit has no project; a plan edit takes the project root.
async fn edit_root(api: &Api, args: &Fields) -> Res<(String, String)> {
    let template_id = text(args, "template_id").trim().to_string();
    let root = if template_id.is_empty() { root(api, args, "project_root").await? } else { String::new() };
    Ok((template_id, root))
}

pub async fn plan_add_node(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (template_id, root) = edit_root(&api, &args).await?;
    let raw = json!({"id": tree::new_id(10), "content": text(&args, "content"), "status": "pending", "kind": text(&args, "kind"), "body_markdown": text(&args, "body_markdown"), "children": [], "assignee": ""});
    let Some(node) = tree::normalize_node(&raw, None) else { return Ok(refused("content required".into())) };
    let parent = text(&args, "parent_id");
    let index = args.get("index").filter(|v| !v.is_null()).map(crate::store::pyjson::int);
    let api2 = Arc::clone(&api);
    let root2 = root.clone();
    let parent2 = parent.clone();
    let chat_id = text(&args, "chat_id");
    let added = store::edit_step(&api, &chat_id, &parent, &template_id, &root, move |mut doc: Doc, actor: Actor| async move {
        let mut node = node;
        node["body_markdown"] = json!(store::cap_notes(&api2, &doc, &tree::id(&node), &s(&node["body_markdown"]), &root2).await?);
        rules::add_node(&mut doc, node, &parent2, index, None, &actor, crate::store::now())?;
        Ok(doc)
    });
    answer(added.await.map(|plan| pushed(&api, plan)))
}

pub async fn plan_update_node(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (template_id, root) = edit_root(&api, &args).await?;
    let node_id = text(&args, "node_id");
    let edit = NodeEdit {
        content: given(&args, "content"),
        status: given(&args, "status"),
        kind: given(&args, "kind"),
        body_markdown: sent(&args, "body_markdown"),
        assignee: sent(&args, "assignee"),
        after: None,
        planned_assignee: None,
    };
    let (api2, root2, id2) = (Arc::clone(&api), root.clone(), node_id.clone());
    let chat_id = text(&args, "chat_id");
    let updated = store::edit_step(&api, &chat_id, &node_id, &template_id, &root, move |mut doc: Doc, actor: Actor| async move {
        let mut edit = edit;
        // Found before the notes are written, as Python looks it up first.
        if tree::index_path(tree::nodes_of(&Value::Object(doc.clone())), &id2).is_none() {
            return Err("node not found".to_string());
        }
        if let Some(body) = edit.body_markdown.take() {
            edit.body_markdown = Some(store::cap_notes(&api2, &doc, &id2, &body, &root2).await?);
        }
        // The plan view: the person's own tick needs no check-tool run.
        let actor = Actor { by_user: true, ..actor };
        rules::update_node(&mut doc, &id2, &edit, &actor, false, crate::store::now())?;
        Ok(doc)
    });
    answer(updated.await.map(|plan| pushed(&api, plan)))
}

pub async fn plan_delete_node(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (template_id, root) = edit_root(&api, &args).await?;
    let node_id = text(&args, "node_id");
    let id2 = node_id.clone();
    let chat_id = text(&args, "chat_id");
    let deleted = store::edit_step(&api, &chat_id, &node_id, &template_id, &root, move |mut doc: Doc, actor: Actor| async move {
        rules::delete_node(&mut doc, &id2, &actor)?;
        Ok(doc)
    });
    answer(deleted.await.map(|plan| pushed(&api, plan)))
}

/// The pending steps that wait for an unfinished `after`, their own or one of a title above.
fn waiting_steps(nodes: &[Value], finished: &[String], held: bool) -> usize {
    nodes
        .iter()
        .map(|n| {
            let pending = s(&n["status"]) == "pending";
            let held = held || pending && n["after"].as_array().into_iter().flatten().any(|a| !finished.contains(&s(a)));
            if tree::is_leaf(n) { usize::from(held && pending) } else { waiting_steps(tree::children(n), finished, held) }
        })
        .sum()
}

/// `plan_counts`: the team bar's step counts of one plan view.
fn plan_counts(plan: &Value) -> Value {
    let counts = progress(plan);
    let nodes = tree::nodes_of(plan);
    let finished: Vec<String> = tree::flatten(nodes).into_iter().filter(|n| tree::is_done(&s(&n["status"]))).map(tree::id).collect();
    let blocked = waiting_steps(nodes, &finished, false);
    let updated = if store_truthy(&plan["updated_at"]) { crate::store::pyjson::pystr(&plan["updated_at"]) } else { String::new() };
    json!({
        "done": counts["completed"],
        "total": counts["total"],
        "cancelled": counts["cancelled"],
        "in_progress": counts["in_progress"],
        "blocked": blocked,
        "updated_at": updated,
        "created_at": tree::stamp(plan, "created_at", "created_at"),
    })
}

/// `plan_progress`: `{chat_id: counts}` for each chat's plan view.
/// ponytail: Python caches each chat's counts for 30 s until a plan event; a view read
/// here costs a few rows, so nothing is cached.
pub async fn plan_progress(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let mut ids: Vec<String> = Vec::new();
    for cid in args.get("chat_ids").and_then(Value::as_array).into_iter().flatten().map(|c| s(c).trim().to_string()) {
        if !cid.is_empty() && !ids.contains(&cid) {
            ids.push(cid);
        }
    }
    let root = root(&api, &args, "project_root").await?;
    let mut out = Map::new();
    for cid in ids {
        let counts = match team::load_plan_view(&api, &cid, &root).await {
            Ok(plan) => plan_counts(&plan.unwrap_or(Value::Null)),
            Err(err) => {
                let mut counts = plan_counts(&Value::Null);
                counts["error"] = json!(err);
                counts
            }
        };
        out.insert(cid, counts);
    }
    Ok(json!({"ok": true, "progress": out}))
}

// --------------------------------------------------------------------------- templates

pub async fn list_plan_templates(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    answer(store::list_templates(&api).await.map(|templates| json!({"ok": true, "templates": templates})))
}

pub async fn get_plan_template(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    answer(store::load_template(&api, &text(&args, "template_id")).await.map(|doc| match doc {
        Some(doc) => template_reply(&doc),
        None => refused("template not found".into()),
    }))
}

pub async fn create_plan_template(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let nodes = list(&args, "nodes");
    let made = store::create_template(&api, &text(&args, "title"), &text(&args, "overview"), &text(&args, "body_markdown"), nodes.as_ref(), None).await;
    answer(made.map(|doc| template_reply(&doc)))
}

pub async fn update_plan_template(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let nodes = list(&args, "nodes");
    let tid = text(&args, "template_id");
    let changed = store::update_template(&api, &tid, given(&args, "title"), given(&args, "overview"), given(&args, "body_markdown"), nodes.as_ref()).await;
    answer(changed.map(|doc| template_reply(&doc)))
}

pub async fn delete_plan_template(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    answer(store::delete_template(&api, &text(&args, "template_id")).await.map(|deleted| json!({"ok": true, "deleted": deleted})))
}

pub async fn instantiate_plan_template(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let root = root(&api, &args, "project_root").await?;
    let made = store::instantiate_template(&api, &text(&args, "template_id"), &text(&args, "chat_id"), &root).await;
    answer(made.map(|plan| pushed(&api, plan)))
}

pub async fn save_plan_as_template(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let root = root(&api, &args, "project_root").await?;
    answer(store::save_plan_as_template(&api, &text(&args, "chat_id"), &root).await.map(|doc| json!({"ok": true, "template": Value::Object(doc)})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_team_bar_counts_steps_not_titles() {
        let plan = json!({"nodes": [
            {"id": "t1", "status": "in_progress", "children": [{"id": "a", "status": "in_progress"}, {"id": "b", "status": "cancelled"}]},
            {"id": "t2", "status": "pending", "after": ["t1"], "children": [{"id": "c", "status": "pending"}, {"id": "d", "status": "pending"}]},
            {"id": "e", "status": "pending", "after": ["b"]},
        ]});
        let counts = plan_counts(&plan);
        let got: Vec<i64> = ["done", "total", "cancelled", "in_progress", "blocked"].iter().map(|k| counts[*k].as_i64().unwrap()).collect();
        // The two steps under the waiting title are blocked, the title itself is not one more.
        assert_eq!(got, [0, 4, 1, 1, 2]);
    }
}

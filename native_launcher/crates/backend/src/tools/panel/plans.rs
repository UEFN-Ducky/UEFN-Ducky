//! The plan tools an agent calls (`ducky_panel_plans.py`, the plan and template tools of
//! `ducky_panel.py`): read, create, update, delete or move its plan, add, update, delete or
//! move steps, and the plan templates (found by id or title), on `agent::plans` (its
//! `save_plan` runs `after_save`).
//!
//! ponytail: the review's advice on files near their size cap is off: it only knows Ducky's
//! own repo (`review::SizeCaps`). A member's tick passes the tick gate
//! (`files::tick_gate`) first; a new plan may carry a swarm suggestion
//! (`agent::teams::swarm_create::suggest_swarm`). The window's active chat (`get_active_conv_id`) is not a caller here: a call names its
//! chat or carries its identity.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::agent::plans::review::{with_plan_review, MemoryAdvice};
use crate::agent::plans::rules::{self, Actor, NodeEdit};
use crate::agent::plans::tree::{self, s, Doc};
use crate::agent::plans::{store, team, ticks};
use crate::api::Api;
use crate::store::pyjson::{repr, truthy};
use crate::tools::core::{arg_bool, arg_int, arg_str, text, tool_json};
use crate::tools::Run;

const NOTES_IN_REPLY: usize = 240;
/// Plans per `ducky_list_plans` page: whole plans were 7.8 million characters for one
/// project (Dec 23 2026), more than any agent can read.
const PLANS_PER_PAGE: usize = 50;

/// The tools here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("ducky_get_plan", (|args, who| Box::pin(ducky_get_plan(args, who))) as Run),
        ("ducky_plan_add_node", |args, who| Box::pin(ducky_plan_add_node(args, who))),
        ("ducky_plan_update_node", |args, who| Box::pin(ducky_plan_update_node(args, who))),
        ("ducky_plan_delete_node", |args, who| Box::pin(ducky_plan_delete_node(args, who))),
        ("ducky_plan_move_node", |args, who| Box::pin(ducky_plan_move_node(args, who))),
        ("ducky_create_plan", |args, who| Box::pin(ducky_create_plan(args, who))),
        ("ducky_update_plan", |args, who| Box::pin(ducky_update_plan(args, who))),
        ("ducky_list_plans", |args, _| Box::pin(ducky_list_plans(args))),
        ("ducky_list_plan_templates", |args, _| Box::pin(ducky_list_plan_templates(args))),
        ("ducky_get_plan_template", |args, _| Box::pin(ducky_get_plan_template(args))),
        ("ducky_create_plan_template", |args, _| Box::pin(ducky_create_plan_template(args))),
        ("ducky_update_plan_template", |args, _| Box::pin(ducky_update_plan_template(args))),
        ("ducky_instantiate_plan_template", |args, who| Box::pin(ducky_instantiate_plan_template(args, who))),
        ("ducky_delete_plan", |args, who| Box::pin(ducky_delete_plan(args, who))),
        ("ducky_move_plan", |args, who| Box::pin(ducky_move_plan(args, who))),
        ("ducky_delete_plan_template", |args, who| Box::pin(ducky_delete_plan_template(args, who))),
    ])
}

/// `before_complete`: a leaf newly ticked completed passes the caller's tick gate (the
/// member calling, else the plan's chat); a refusal is the edit's error.
async fn tick_gate(plan: &Value, node_id: &str, who: &Value, caller: &str) -> Result<(), String> {
    let Some(node) = find(plan, node_id) else { return Ok(()) };
    if truthy(&node["children"]) || node["status"] == "completed" {
        return Ok(());
    }
    let Some((env, lane)) = crate::tools::core::edit::tick_lane(who, caller).await else { return Ok(()) };
    match crate::files::tick_gate::check_tick(&env, Some(&lane)).await {
        crate::files::tick_gate::Tick::Pass => Ok(()),
        crate::files::tick_gate::Tick::Refuse(why) => Err(why),
    }
}

fn reply(args: &Value, out: &Value) -> Value {
    text(tool_json(out, arg_bool(args, "pretty")))
}

fn app() -> Result<&'static std::sync::Arc<Api>, Value> {
    crate::bridge::island_host::app().ok_or_else(|| json!({"ok": false, "error": "plans unavailable: this is not the app process"}))
}

/// `_resolve_plan_chat_id`: the chat named, else the calling chat, else `DUCKY_CONV_ID`.
fn plan_chat(args: &Value, who: &Value) -> String {
    let named = arg_str(args, "chat_id").trim().to_string();
    if !named.is_empty() {
        return named;
    }
    let bound = s(&who["conv_id"]).trim().to_string();
    if !bound.is_empty() {
        return bound;
    }
    std::env::var("DUCKY_CONV_ID").map(|v| v.trim().to_string()).unwrap_or_default()
}

/// The chat whose turn runs the call (`resolve_context().conv_id`).
fn context(who: &Value) -> String {
    s(&who["conv_id"]).trim().to_string()
}

/// The whole-plan tools change only the calling chat's own plan: another chat's plan changes
/// step by step (`ducky_plan_*_node`), where its section, evidence and `after` rules hold. The
/// person (no calling chat) may. A member once could finish its lead's whole plan in one call.
fn other_chats_plan(cid: &str, caller: &str) -> Option<String> {
    (!caller.is_empty() && caller != cid).then(|| format!(
        "This chat ({caller}) can't rewrite chat {cid}'s plan with this tool. Change its steps with \
         ducky_plan_add_node / ducky_plan_update_node (your own steps' rules apply there), or ask that chat."
    ))
}

/// `ducky_create_plan` over a plan that is still open: it would throw away every status and
/// note. The person may; a chat updates its plan instead (or closes it first).
fn create_refusal(existing: Option<&Doc>, cid: &str, caller: &str) -> Option<String> {
    let status = existing?.get("status").map(s).unwrap_or_default();
    if matches!(status.as_str(), "archived" | "finished" | "completed") || caller.is_empty() {
        return None;
    }
    other_chats_plan(cid, caller).or_else(|| Some(format!(
        "Chat {cid} already has an open plan. Change it with ducky_update_plan (nodes=… replaces its steps) \
         or the ducky_plan_*_node tools; close it first (ducky_update_plan status=\"finished\") to start a new one."
    )))
}

/// `_project_root`: the selected project in Settings.
pub(super) async fn project_root(api: &Api) -> String {
    match crate::api::settings::load(api).await {
        Ok(settings) => s(settings.get("uefn_project_root")).trim().to_string(),
        Err(_) => String::new(),
    }
}

/// The project's memory index, for the review's `Read first:` advice; empty when it can't
/// be read.
async fn memory_index(api: &Api, root: &str) -> Vec<Value> {
    let Ok(store) = api.repos.store().await else { return Vec::new() };
    crate::skills::memory::list_entries(store, root).await.unwrap_or_default()
}

/// A string argument that was sent (None when missing or null).
fn sent(args: &Value, name: &str) -> Option<String> {
    args.get(name).filter(|v| !v.is_null()).map(s)
}

/// `x if x else None`.
fn given(args: &Value, name: &str) -> Option<String> {
    Some(arg_str(args, name)).filter(|v| !v.is_empty())
}

fn template_id(args: &Value) -> String {
    arg_str(args, "template_id").trim().to_string()
}

fn is_template(plan: &Value) -> bool {
    plan["kind"] == "template"
}

/// `_other_root_with_plan`: another known project where `cid` has a plan ('' when none).
async fn other_root_with_plan(api: &Api, cid: &str, root: &str) -> String {
    let here = norm(root);
    for other in crate::bridge::deploy::known_roots(api).await {
        if other.is_empty() || norm(&other) == here {
            continue;
        }
        if matches!(team::load_plan_view(api, cid, &other).await, Ok(Some(_))) {
            return other;
        }
    }
    String::new()
}

fn norm(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let full = std::path::absolute(Path::new(path)).unwrap_or_else(|_| path.into()).display().to_string();
    if cfg!(windows) { full.replace('/', "\\").to_lowercase() } else { full }
}

/// The caller's own next step on a plan reply (`attach_next_tick`).
async fn with_tick(api: &Api, payload: Value, plan: &Value, caller: &str) -> Value {
    let ids = team::chat_and_group_ids(api, caller).await;
    ticks::attach_next_tick(payload, plan, caller, &ids)
}

fn head(plan: &Value, keys: &[&str], only_set: bool) -> Value {
    let mut out = Map::new();
    for key in keys {
        let value = plan.get(*key).cloned().unwrap_or(Value::Null);
        if !only_set || truthy(&value) {
            out.insert((*key).into(), value);
        }
    }
    Value::Object(out)
}

/// `_outline_rows`: `{n, id, content, status, owner?}` in tree order.
fn outline_rows(plan: &Value) -> Value {
    let rows = tree::outline_numbers(tree::nodes_of(plan)).into_iter().map(|(n, node)| {
        let mut row = json!({"n": n, "id": node["id"], "content": node["content"], "status": node["status"]});
        if truthy(&node["assignee"]) {
            row["owner"] = node["assignee"].clone();
        }
        row
    });
    Value::Array(rows.collect())
}

/// `_find_section`: by id, outline number, exact title, or the start of exactly one title.
fn find_section<'a>(pairs: &[(String, &'a Value)], want: &str) -> Option<(String, &'a Value)> {
    if let Some((label, node)) = pairs.iter().find(|(_, n)| n.get("id").is_some_and(|i| i == want)) {
        return Some((label.clone(), *node));
    }
    let numbered = want.trim_end_matches('.');
    if let Some((label, node)) = pairs.iter().find(|(label, _)| label == numbered) {
        return Some((label.clone(), *node));
    }
    let low = want.to_lowercase();
    let title = |n: &Value| s(&n["content"]).trim().to_lowercase();
    let titled: Vec<_> = pairs.iter().filter(|(_, n)| title(n) == low).collect();
    if titled.len() == 1 {
        return Some((titled[0].0.clone(), titled[0].1));
    }
    let starts: Vec<_> = pairs.iter().filter(|(_, n)| title(n).starts_with(&low)).collect();
    (starts.len() == 1 && titled.is_empty()).then(|| (starts[0].0.clone(), starts[0].1))
}

/// `_plan_edit_result`: the changed step (notes cut) and the progress, never the whole plan.
fn edit_result(plan: &Value, node: Option<&Value>) -> Value {
    let mut slim = node.and_then(Value::as_object).cloned().unwrap_or_default();
    slim.shift_remove("children");
    let notes = slim.get("body_markdown").map(s).unwrap_or_default();
    if notes.chars().count() > NOTES_IN_REPLY {
        slim.insert("body_markdown".into(), json!(format!("{}… (ducky_get_plan(section=…) has the rest)", tree::cut(&notes, NOTES_IN_REPLY))));
    }
    json!({
        "ok": true,
        "plan": head(plan, &["id", "chat_id", "title", "status", "kind"], false),
        "node": slim,
        "progress": if is_template(plan) { Value::Null } else { tree::progress(plan) },
    })
}

fn find<'a>(plan: &'a Value, node_id: &str) -> Option<&'a Value> {
    tree::flatten(tree::nodes_of(plan)).into_iter().find(|n| n.get("id").is_some_and(|i| i == node_id))
}

/// `_sections_closed_by`: the finished sections above `node_id`, innermost first.
fn sections_closed_by<'a>(plan: &'a Value, node_id: &str) -> Vec<&'a Value> {
    let trail = tree::path_to(tree::nodes_of(plan), node_id);
    let above = &trail[..trail.len().saturating_sub(1)];
    above.iter().rev().copied().filter(|n| n["status"] == "completed").collect()
}

/// The saved plan pushed to the windows (not a template), its reply ticked for the caller.
async fn finish(api: &Api, plan: Doc, payload: impl FnOnce(&Value) -> Value, caller: &str) -> Value {
    let doc = Value::Object(plan);
    if !is_template(&doc) {
        store::push_plan_updated(api, doc.as_object().expect("a plan is an object"));
    }
    let out = payload(&doc);
    with_tick(api, out, if is_template(&doc) { &Value::Null } else { &doc }, caller).await
}

/// A check passed this turn (`has_evidence`).
async fn ran_a_check(who: &Value) -> bool {
    use crate::agent::turn::evidence;
    let scope = (context(who), s(&who["run_id"]).trim().to_string());
    !scope.0.is_empty() && evidence::has_evidence(&crate::app_data_dir(), &scope, evidence::verse_build_available()).await
}

async fn ducky_get_plan(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let cid = plan_chat(&args, &who);
    if cid.is_empty() {
        return reply(&args, &json!({"ok": false, "error": "chat_id required (no active conversation)"}));
    }
    let root = project_root(api).await;
    let mut plan = match team::load_plan_view(api, &cid, &root).await {
        Ok(plan) => plan,
        Err(err) => return reply(&args, &json!({"ok": false, "plan": null, "error": err})),
    };
    if plan.is_none() {
        let other = other_root_with_plan(api, &cid, &root).await;
        if !other.is_empty() {
            plan = team::load_plan_view(api, &cid, &other).await.ok().flatten();
        }
    }
    let Some(plan) = plan.filter(truthy) else {
        return reply(&args, &json!({"ok": true, "plan": null, "progress": tree::progress(&Value::Null), "outline": []}));
    };
    let top = head(&plan, &["id", "chat_id", "title", "status", "kind", "assigned_from"], true);
    let want = arg_str(&args, "section").trim().to_string();
    if !want.is_empty() {
        let pairs = tree::outline_numbers(tree::nodes_of(&plan));
        let Some((label, found)) = find_section(&pairs, &want) else {
            let error = format!("no step {} in this plan: pass a step's id or its n from outline", repr(&json!(want)));
            return reply(&args, &json!({"ok": false, "plan": top, "error": error, "outline": outline_rows(&plan)}));
        };
        let payload = json!({"ok": true, "plan": top, "n": label, "section": found, "progress": tree::progress(&json!({"nodes": [found]}))});
        return reply(&args, &with_tick(api, payload, &plan, &cid).await);
    }
    let payload = if arg_bool(&args, "outline") {
        json!({"ok": true, "plan": top, "progress": tree::progress(&plan), "outline": outline_rows(&plan)})
    } else {
        json!({"ok": true, "plan": plan, "progress": tree::progress(&plan), "outline": tree::outline(tree::nodes_of(&plan), true)})
    };
    reply(&args, &with_tick(api, payload, &plan, &cid).await)
}

async fn ducky_plan_add_node(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let tid = template_id(&args);
    let cid = if tid.is_empty() { plan_chat(&args, &who) } else { String::new() };
    let root = if tid.is_empty() { project_root(api).await } else { String::new() };
    let content = arg_str(&args, "content");
    let raw = json!({"id": tree::new_id(10), "content": content, "status": "pending", "kind": arg_str(&args, "kind"), "body_markdown": arg_str(&args, "body_markdown"), "children": [], "assignee": arg_str(&args, "assignee")});
    let Some(node) = tree::normalize_node(&raw, None) else { return reply(&args, &json!({"ok": false, "error": "content required"})) };
    let index = arg_int(&args, "index").unwrap_or(-1);
    let index = (index >= 0 && args.get("index").is_some_and(|v| !v.is_null())).then_some(index);
    let after = args.get("after").filter(|v| !v.is_null()).cloned();
    let parent = arg_str(&args, "parent_id");
    let (ctx, root2, parent2) = (context(&who), root.clone(), parent.clone());
    let added = store::edit_step(api, &cid, &parent, &tid, &root, move |mut doc: Doc, actor: Actor| async move {
        let mut node = node;
        node["body_markdown"] = json!(store::cap_notes(api, &doc, &tree::id(&node), &s(&node["body_markdown"]), &root2).await?);
        let actor = Actor { context: ctx, ..actor };
        rules::add_node(&mut doc, node, &parent2, index, after.as_ref(), &actor, crate::store::now())?;
        Ok(doc)
    })
    .await;
    let plan = match added {
        Ok(plan) => plan,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    let memory = memory_index(api, &root).await;
    let out = finish(api, plan, |plan| {
        let added = tree::flatten(tree::nodes_of(plan)).into_iter().rev().find(|n| n["content"] == json!(content));
        with_plan_review(edit_result(plan, added), plan, &MemoryAdvice(&memory))
    }, &cid)
    .await;
    reply(&args, &out)
}

/// One `update_node` on the plan under `root`.
async fn update_in(api: &'static Api, args: &Value, who: &Value, cid: &str, tid: &str, root: &str) -> Result<Doc, String> {
    let node_id = arg_str(args, "node_id");
    let edit = NodeEdit {
        content: given(args, "content"),
        status: given(args, "status"),
        kind: given(args, "kind"),
        body_markdown: given(args, "body_markdown"),
        assignee: sent(args, "assignee"),
        after: args.get("after").filter(|v| !v.is_null()).cloned(),
        planned_assignee: sent(args, "planned_assignee"),
    };
    let ctx = context(who);
    let checked = edit.status.as_deref() == Some("completed") && ran_a_check(who).await;
    let ctx_ids = if ctx.is_empty() { Vec::new() } else { team::chat_and_group_ids(api, &ctx).await };
    let (root2, id2, cid2) = (root.to_string(), node_id.clone(), cid.to_string());
    let (gate_who, gate_chat) = (who.clone(), if ctx.is_empty() { cid.to_string() } else { ctx.clone() });
    store::edit_step(api, cid, &node_id, tid, root, move |mut doc: Doc, actor: Actor| async move {
        let mut edit = edit;
        let plan = Value::Object(doc.clone());
        if tree::index_path(tree::nodes_of(&plan), &id2).is_none() {
            return Err("node not found".to_string());
        }
        if edit.status.as_deref() == Some("completed") {
            tick_gate(&plan, &id2, &gate_who, &gate_chat).await?;
        }
        if let Some(body) = edit.body_markdown.take() {
            edit.body_markdown = Some(store::cap_notes(api, &doc, &id2, &body, &root2).await?);
        }
        // `has_evidence(chat_id)` holds for the calling chat only; an owner ticks with its own.
        let owners = tree::owners_of(tree::nodes_of(&plan), &id2);
        let owner_evidence = checked && owners.iter().any(|o| ctx_ids.contains(o));
        let actor = Actor { evidence: checked && cid2 == ctx, context: ctx, ..actor };
        rules::update_node(&mut doc, &id2, &edit, &actor, owner_evidence, crate::store::now())?;
        Ok(doc)
    })
    .await
}

async fn ducky_plan_update_node(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let tid = template_id(&args);
    let cid = if tid.is_empty() { plan_chat(&args, &who) } else { String::new() };
    let root = if tid.is_empty() { project_root(api).await } else { String::new() };
    let mut updated = update_in(api, &args, &who, &cid, &tid, &root).await;
    if let Err(err) = &updated {
        // The team's plan may live under another project root.
        if tid.is_empty() && err.contains("not found") {
            let other = other_root_with_plan(api, &cid, &root).await;
            if !other.is_empty() {
                updated = update_in(api, &args, &who, &cid, &tid, &other).await;
            }
        }
    }
    let plan = match updated {
        Ok(plan) => plan,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    let node_id = arg_str(&args, "node_id");
    let status = arg_str(&args, "status");
    let reviewed = given(&args, "content").is_some() || given(&args, "kind").is_some() || sent(&args, "after").is_some() || sent(&args, "assignee").is_some();
    let memory = if reviewed { memory_index(api, &root).await } else { Vec::new() };
    let out = finish(api, plan, |plan| {
        let mut result = edit_result(plan, find(plan, &node_id));
        if reviewed {
            result = with_plan_review(result, plan, &MemoryAdvice(&memory));
        }
        let closed = if status == "completed" || status == "cancelled" { sections_closed_by(plan, &node_id) } else { Vec::new() };
        if !closed.is_empty() {
            // Members then tried to tick or annotate their finished section and were refused.
            let names: Vec<String> = closed.iter().map(|n| format!("{} ({})", crate::store::pyjson::pystr(&n["content"]), crate::store::pyjson::pystr(&n["id"]))).collect();
            result["sections_completed"] = Value::Array(closed.iter().map(|n| n["id"].clone()).collect());
            result["note"] = json!(format!("{} completed itself with this step. The note on this step is its record: do not tick or annotate the section.", names.join(", ")));
        }
        result
    }, &cid)
    .await;
    reply(&args, &out)
}

async fn ducky_plan_delete_node(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let tid = template_id(&args);
    let cid = if tid.is_empty() { plan_chat(&args, &who) } else { String::new() };
    let root = if tid.is_empty() { project_root(api).await } else { String::new() };
    let node_id = arg_str(&args, "node_id");
    let id2 = node_id.clone();
    let deleted = store::edit_step(api, &cid, &node_id, &tid, &root, move |mut doc: Doc, actor: Actor| async move {
        rules::delete_node(&mut doc, &id2, &actor)?;
        Ok(doc)
    })
    .await;
    let out = match deleted {
        Ok(plan) => finish(api, plan, |plan| edit_result(plan, Some(&json!({"id": node_id, "deleted": true}))), &cid).await,
        Err(err) => json!({"ok": false, "error": err}),
    };
    reply(&args, &out)
}

async fn ducky_plan_move_node(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let tid = template_id(&args);
    let cid = if tid.is_empty() { plan_chat(&args, &who) } else { String::new() };
    let root = if tid.is_empty() { project_root(api).await } else { String::new() };
    let node_id = arg_str(&args, "node_id");
    let index = match arg_int(&args, "index") {
        Ok(index) => index,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    let (id2, parent) = (node_id.clone(), arg_str(&args, "parent_id"));
    let moved = store::edit_step(api, &cid, &node_id, &tid, &root, move |mut doc: Doc, actor: Actor| async move {
        rules::move_node(&mut doc, &id2, &parent, index, &actor)?;
        Ok(doc)
    })
    .await;
    let out = match moved {
        Ok(plan) => finish(api, plan, |plan| edit_result(plan, find(plan, &node_id)), &cid).await,
        Err(err) => json!({"ok": false, "error": err}),
    };
    reply(&args, &out)
}

// --------------------------------------------------------------------------- whole plans

/// `_plan_head`: the whole plan only on `full` (a 50-step plan echoed 78k chars back).
fn plan_head(plan: &Value, full: bool) -> Value {
    if full { plan.clone() } else { head(plan, &["id", "chat_id", "title", "status"], false) }
}

/// `{n, id, content[, status]}` per step, in tree order.
fn numbered(plan: &Value, with_status: bool) -> Value {
    let rows = tree::outline_numbers(tree::nodes_of(plan)).into_iter().map(|(n, node)| {
        let mut row = json!({"n": n, "id": node["id"], "content": node["content"]});
        if with_status {
            row["status"] = node["status"].clone();
        }
        row
    });
    Value::Array(rows.collect())
}

fn list_arg(args: &Value, name: &str) -> Option<Value> {
    args.get(name).filter(|v| !v.is_null()).cloned()
}

fn whole_plan_reply(plan: &Value, full: bool) -> Value {
    json!({"ok": true, "plan": plan_head(plan, full), "progress": tree::progress(plan), "outline": numbered(plan, true)})
}

/// The plan has no step at all; one whose steps are all cancelled has some.
fn has_no_steps(progress: &Value) -> bool {
    ["total", "cancelled"].iter().all(|key| progress[key].as_i64().unwrap_or(0) == 0)
}

const NO_CHAT: &str = "chat_id required (no active conversation)";

async fn ducky_create_plan(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let cid = plan_chat(&args, &who);
    if cid.is_empty() {
        return reply(&args, &json!({"ok": false, "error": NO_CHAT}));
    }
    let overview = arg_str(&args, "overview");
    // A lead sent overview without title twice and got a validation error each time.
    let mut title = arg_str(&args, "title").trim().to_string();
    if title.is_empty() {
        let words: String = overview.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect();
        title = words.trim_end_matches([' ', '.', ',', ';', ':']).to_string();
    }
    if title.is_empty() {
        title = "Plan".into();
    }
    let root = project_root(api).await;
    let existing = store::load_plan(api, &cid, &root).await.ok().flatten();
    if let Some(err) = create_refusal(existing.as_ref(), &cid, &context(&who)) {
        return reply(&args, &json!({"ok": false, "error": err}));
    }
    let new = store::NewPlan {
        title,
        overview,
        body_markdown: arg_str(&args, "body_markdown"),
        nodes: list_arg(&args, "nodes"),
        todos: list_arg(&args, "todos"),
        template_id: None,
    };
    let plan = match store::create_plan(api, &cid, new, &root, true).await {
        Ok(plan) => plan,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    store::push_plan_updated(api, &plan);
    let plan = Value::Object(plan);
    let mut out = whole_plan_reply(&plan, arg_bool(&args, "full"));
    if has_no_steps(&out["progress"]) {
        out["warning"] = json!("plan has 0 steps, so nothing keeps this job going when your turn ends. Add them now: ducky_update_plan(nodes=[{id, content, children}]), a JSON array argument (not inside overview).");
    }
    if let Some(suggestion) = crate::agent::teams::swarm_create::suggest_swarm(&plan) {
        out["swarm_suggestion"] = suggestion;
    }
    let out = with_tick(api, out, &plan, &cid).await;
    reply(&args, &with_plan_review(out, &plan, &MemoryAdvice(&memory_index(api, &root).await)))
}

async fn ducky_update_plan(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let cid = plan_chat(&args, &who);
    if cid.is_empty() {
        return reply(&args, &json!({"ok": false, "error": NO_CHAT}));
    }
    if let Some(err) = other_chats_plan(&cid, &context(&who)) {
        return reply(&args, &json!({"ok": false, "error": err}));
    }
    let nodes = list_arg(&args, "nodes");
    let edit = rules::PlanEdit {
        title: given(&args, "title"),
        overview: given(&args, "overview"),
        body_markdown: given(&args, "body_markdown"),
        nodes: nodes.clone(),
        todos: list_arg(&args, "todos"),
        merge: args.get("merge").is_none_or(truthy),
        status: given(&args, "status"),
        reason: arg_str(&args, "reason").trim().to_string(),
    };
    let root = project_root(api).await;
    let plan = match store::update_plan(api, &cid, edit, &root).await {
        Ok(plan) => plan,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    store::push_plan_updated(api, &plan);
    let plan = Value::Object(plan);
    let mut out = whole_plan_reply(&plan, arg_bool(&args, "full"));
    if has_no_steps(&out["progress"]) && (nodes.is_some() || !arg_str(&args, "overview").is_empty()) {
        out["warning"] = json!("plan still has 0 steps — pass nodes as a JSON array argument, not pasted into overview text.");
    }
    let mut out = with_tick(api, out, &plan, &cid).await;
    if nodes.is_some() {
        out = with_plan_review(out, &plan, &MemoryAdvice(&memory_index(api, &root).await));
    }
    reply(&args, &out)
}

async fn ducky_list_plans(args: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let root = project_root(api).await;
    let offset = list_offset(&args);
    let out = match store::list_plans(api, &root).await {
        Ok(plans) => plan_list_page(&plans, offset),
        Err(err) => json!({"ok": false, "error": err}),
    };
    reply(&args, &out)
}

/// The plans to skip: `offset` as the tool list shows it, a bad or negative one as none.
fn list_offset(args: &Value) -> usize {
    arg_int(args, "offset").unwrap_or(0).max(0) as usize
}

/// The agent's plan list: one line per plan, newest first (`store::list_plans`' order),
/// a page at a time. The Plans tab reads `store::list_plans` itself, whole.
fn plan_list_page(plans: &[Value], offset: usize) -> Value {
    let lines: Vec<String> = plans.iter().skip(offset).take(PLANS_PER_PAGE).map(plan_line).collect();
    let after = offset + lines.len();
    let mut out = json!({"ok": true, "total": plans.len(), "offset": offset, "plans": lines});
    if after < plans.len() {
        out["more"] = json!(format!("{} older: ducky_list_plans(offset={after})", plans.len() - after));
    }
    out["open"] = json!("open one with ducky_get_plan(chat_id=…), or ducky_get_plan(chat_id=…, outline=true) for a big one");
    out
}

/// `<plan id> · <title> · <status> · <done>/<steps> done · chat <id> (<chat title>) · changed <UTC time>`.
fn plan_line(plan: &Value) -> String {
    let count = |key: &str| plan["progress"][key].as_i64().unwrap_or(0);
    let chat_title = tree::cut(s(&plan["chat_title"]).trim(), 40);
    let chat = if chat_title.is_empty() { s(&plan["chat_id"]) } else { format!("{} ({chat_title})", s(&plan["chat_id"])) };
    let changed = plan["updated_at"].as_f64().filter(|t| *t > 0.0).map_or_else(|| "?".to_string(), utc_minute);
    format!("{} · {} · {} · {}/{} done · chat {chat} · changed {changed}", s(&plan["plan_id"]), tree::cut(s(&plan["title"]).trim(), 80), s(&plan["status"]), count("completed"), count("total"))
}

/// `2026-12-23 14:05`, UTC.
pub(crate) fn utc_minute(seconds: f64) -> String {
    let minute = (seconds as i64).rem_euclid(86_400) / 60;
    format!("{} {:02}:{:02}", crate::api::update::network::utc_day(seconds), minute / 60, minute % 60)
}

async fn ducky_list_plan_templates(args: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let out = match store::list_templates(api).await {
        Ok(templates) => json!({"ok": true, "templates": templates}),
        Err(err) => json!({"ok": false, "error": err}),
    };
    reply(&args, &out)
}

fn template_reply(saved: Result<Doc, String>) -> Value {
    match saved {
        Ok(doc) => {
            let doc = Value::Object(doc);
            let outline = numbered(&doc, false);
            json!({"ok": true, "template": doc, "outline": outline})
        }
        Err(err) => json!({"ok": false, "error": err}),
    }
}

async fn ducky_get_plan_template(args: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let tid = match template_key(api, &arg_str(&args, "template_id")).await {
        Ok(tid) => tid,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    let out = match store::load_template(api, &tid).await {
        Ok(Some(doc)) => template_reply(Ok(doc)),
        Ok(None) => json!({"ok": false, "error": "template not found"}),
        Err(err) => json!({"ok": false, "error": err}),
    };
    reply(&args, &out)
}

async fn ducky_create_plan_template(args: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let nodes = list_arg(&args, "nodes");
    let saved = store::create_template(api, &arg_str(&args, "title"), &arg_str(&args, "overview"), &arg_str(&args, "body_markdown"), nodes.as_ref(), None).await;
    reply(&args, &template_reply(saved))
}

async fn ducky_update_plan_template(args: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let nodes = list_arg(&args, "nodes");
    let tid = match template_key(api, &arg_str(&args, "template_id")).await {
        Ok(tid) => tid,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    let saved = store::update_template(api, &tid, given(&args, "title"), given(&args, "overview"), given(&args, "body_markdown"), nodes.as_ref()).await;
    reply(&args, &template_reply(saved))
}

async fn ducky_instantiate_plan_template(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let cid = plan_chat(&args, &who);
    if cid.is_empty() {
        return reply(&args, &json!({"ok": false, "error": NO_CHAT}));
    }
    let root = project_root(api).await;
    let tid = match template_key(api, &arg_str(&args, "template_id")).await {
        Ok(tid) => tid,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    let out = match store::instantiate_template(api, &tid, &cid, &root).await {
        Ok(plan) => {
            store::push_plan_updated(api, &plan);
            whole_plan_reply(&Value::Object(plan), true)
        }
        Err(err) => json!({"ok": false, "error": err}),
    };
    reply(&args, &out)
}

/// The template a caller named: its id, else the one template with that title (any case).
/// Several with the title are refused; none answers the name as given, for the store to
/// say it is not found.
async fn template_key(api: &Api, given: &str) -> Result<String, String> {
    let given = given.trim();
    if given.is_empty() || store::load_template(api, given).await?.is_some() {
        return Ok(given.to_string());
    }
    Ok(pick_template(&store::list_templates(api).await?, given)?.unwrap_or_else(|| given.to_string()))
}

fn pick_template(rows: &[Value], title: &str) -> Result<Option<String>, String> {
    let wanted = title.trim().to_lowercase();
    let hits: Vec<String> = rows.iter().filter(|row| s(&row["title"]).trim().to_lowercase() == wanted).map(|row| s(&row["id"])).collect();
    match hits.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        many => Err(format!("Several templates are titled {}: {}. Pass one id.", repr(&json!(title.trim())), many.join(", "))),
    }
}

/// A change to a chat's plan made from another chat asks the person first; the plan's own
/// chat and the person don't.
fn needs_card(owner: &str, caller: &str) -> bool {
    !caller.is_empty() && caller != owner
}

async fn person_says_yes(api: &Api, caller: &str, owner: &str, prompt: &str, title: &str) -> bool {
    !needs_card(owner, caller) || crate::api::chats::tools::confirm(api, caller, prompt, title).await
}

async fn ducky_delete_plan(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let cid = plan_chat(&args, &who);
    if cid.is_empty() {
        return reply(&args, &json!({"ok": false, "error": NO_CHAT}));
    }
    let root = project_root(api).await;
    let title = match store::load_plan(api, &cid, &root).await {
        Ok(Some(plan)) => s(plan.get("title").unwrap_or(&Value::Null)),
        Ok(None) => return reply(&args, &json!({"ok": false, "error": format!("Chat {cid} has no plan.")})),
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    let prompt = format!("Delete chat {cid}'s plan “{title}”? This can't be undone.");
    if !person_says_yes(api, &context(&who), &cid, &prompt, "Delete plan").await {
        return reply(&args, &json!({"ok": false, "error": "The person said no: the plan was kept."}));
    }
    let out = match store::delete_plan(api, &cid, &root).await {
        Ok(deleted) => {
            // No plan in the event: the windows read the chat's plan again and find none.
            api.publish(vec![json!({"type": "plan_updated", "conv_id": cid})]);
            json!({"ok": true, "deleted": deleted, "chat_id": cid})
        }
        Err(err) => json!({"ok": false, "error": err}),
    };
    reply(&args, &out)
}

/// The plan as it is (statuses, notes, owners) on another chat; the source loses it unless
/// `keep_source`.
async fn ducky_move_plan(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let named = arg_str(&args, "from_chat_id").trim().to_string();
    let from = if named.is_empty() { context(&who) } else { named };
    let to = arg_str(&args, "to_chat_id").trim().to_string();
    if from.is_empty() || to.is_empty() {
        return reply(&args, &json!({"ok": false, "error": "from_chat_id and to_chat_id required"}));
    }
    if from == to {
        return reply(&args, &json!({"ok": false, "error": "The plan is already on that chat."}));
    }
    let root = project_root(api).await;
    let Some(mut plan) = (match store::load_plan(api, &from, &root).await {
        Ok(plan) => plan,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    }) else {
        return reply(&args, &json!({"ok": false, "error": format!("Chat {from} has no plan.")}));
    };
    let existing = store::load_plan(api, &to, &root).await.ok().flatten();
    if let Some(err) = move_refusal(existing.as_ref(), &to) {
        return reply(&args, &json!({"ok": false, "error": err}));
    }
    if let Err(err) = team::refuse_if_on_team_plan(api, &to, &root).await {
        return reply(&args, &json!({"ok": false, "error": err}));
    }
    let caller = context(&who);
    let keep = arg_bool(&args, "keep_source");
    let title = s(plan.get("title").unwrap_or(&Value::Null));
    let prompt = format!("{} the plan “{title}” from chat {from} to chat {to}?", if keep { "Copy" } else { "Move" });
    let owns_a_side = caller.is_empty() || caller == from || caller == to;
    if !owns_a_side && !crate::api::chats::tools::confirm(api, &caller, &prompt, "Move plan").await {
        return reply(&args, &json!({"ok": false, "error": "The person said no: nothing was moved."}));
    }
    plan.insert("chat_id".into(), json!(to));
    let saved = match store::save_plan(api, plan, &root, &crate::agent::plans::hooks::Caller { conv_id: caller, ..Default::default() }).await {
        Ok(saved) => saved,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    store::push_plan_updated(api, &saved);
    if !keep {
        if let Err(err) = store::delete_plan(api, &from, &root).await {
            return reply(&args, &json!({"ok": false, "error": format!("Copied to {to}, but the source plan stayed: {err}")}));
        }
        api.publish(vec![json!({"type": "plan_updated", "conv_id": from})]);
    }
    let saved = Value::Object(saved);
    let steps = tree::progress(&saved)["total"].clone();
    reply(&args, &json!({"ok": true, "moved_to": to, "from": from, "kept_source": keep, "steps": steps}))
}

/// A plan only lands on a chat with no open plan of its own.
fn move_refusal(existing: Option<&Doc>, to: &str) -> Option<String> {
    let status = existing?.get("status").map(s).unwrap_or_default();
    (!matches!(status.as_str(), "archived" | "finished" | "completed")).then(|| {
        format!("Chat {to} already has an open plan. Close it (ducky_update_plan status=\"finished\") or delete it (ducky_delete_plan) first.")
    })
}

async fn ducky_delete_plan_template(args: Value, who: Value) -> Value {
    let api = match app() {
        Ok(api) => api,
        Err(out) => return reply(&args, &out),
    };
    let tid = match template_key(api, &arg_str(&args, "template_id")).await {
        Ok(tid) => tid,
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    let title = match store::load_template(api, &tid).await {
        Ok(Some(doc)) => s(doc.get("title").unwrap_or(&Value::Null)),
        Ok(None) => return reply(&args, &json!({"ok": false, "error": "template not found"})),
        Err(err) => return reply(&args, &json!({"ok": false, "error": err})),
    };
    let caller = context(&who);
    let asked = format!("Delete the plan template “{title}”? This can't be undone.");
    if !caller.is_empty() && !crate::api::chats::tools::confirm(api, &caller, &asked, "Delete template").await {
        return reply(&args, &json!({"ok": false, "error": "The person said no: the template was kept."}));
    }
    let out = match store::delete_template(api, &tid).await {
        Ok(deleted) => json!({"ok": true, "deleted": deleted, "template_id": tid}),
        Err(err) => json!({"ok": false, "error": err}),
    };
    reply(&args, &out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn a_template_is_found_by_one_title_in_any_case() {
        let rows = [json!({"id": "t1", "title": "Ducky OS"}), json!({"id": "t2", "title": "Rattle OS"}), json!({"id": "t3", "title": "rattle os"})];
        assert_eq!(super::pick_template(&rows, " ducky os "), Ok(Some("t1".to_string())));
        assert_eq!(super::pick_template(&rows, "Godsim"), Ok(None));
        assert!(super::pick_template(&rows, "Rattle OS").unwrap_err().contains("t2, t3"));
    }

    #[test]
    fn the_plan_list_is_one_short_line_per_plan_fifty_at_a_time() {
        let step = json!({"id": "x", "content": "A step", "status": "completed", "body_markdown": "n".repeat(2_000), "children": []});
        let plans: Vec<serde_json::Value> = (0..500)
            .map(|i| json!({
                "chat_id": format!("chat-{i:04}-0000-0000-0000-000000000000"), "plan_id": format!("p{i:011}"), "title": "T".repeat(200),
                "overview": "o".repeat(240), "status": "open", "progress": {"total": 12, "completed": 5}, "updated_at": 1_798_000_000.0 - i as f64,
                "chat_title": "C".repeat(120), "nodes": vec![step.clone(); 12],
            }))
            .collect();
        let first = super::plan_list_page(&plans, 0);
        let text = first.to_string();
        assert!(text.len() < 20_000, "{} characters", text.len());
        assert_eq!(first["total"], 500);
        let lines = first["plans"].as_array().unwrap();
        assert_eq!(lines.len(), 50);
        let line = lines[0].as_str().unwrap();
        assert!(line.starts_with("p00000000000 · "), "{line}");
        assert!(line.contains(" · open · 5/12 done · chat chat-0000-0000-0000-0000-000000000000 ("), "{line}");
        assert!(line.ends_with(" · changed 2026-12-23 04:26"), "{line}");
        assert!(!text.contains("nnnn"), "no step notes");
        assert_eq!(first["more"], "450 older: ducky_list_plans(offset=50)");
        assert!(first["open"].as_str().unwrap().starts_with("open one with ducky_get_plan"));
        let last = super::plan_list_page(&plans, 450);
        assert_eq!(last["plans"].as_array().unwrap().len(), 50);
        assert!(last.get("more").is_none());
        assert!(last["plans"][0].as_str().unwrap().starts_with("p00000000450 · "));
    }

    #[test]
    fn the_plan_list_shows_its_offset_and_reads_it() {
        let input = &crate::tools::CONTRACT["ducky_list_plans"]["input"];
        assert_eq!(input["properties"]["offset"], json!({"default": 0, "title": "Offset", "type": "integer"}));
        assert!(crate::tools::CONTRACT["ducky_list_plans"]["description"].as_str().unwrap().contains("offset=50 for the next page"));
        assert_eq!(super::list_offset(&json!({"offset": 50})), 50);
        assert_eq!(super::list_offset(&json!({"offset": "100"})), 100);
        assert_eq!(super::list_offset(&json!({"offset": -3})), 0);
        assert_eq!(super::list_offset(&json!({})), 0);
    }

    #[test]
    fn only_another_chat_asks_the_person() {
        assert!(!super::needs_card("c", "c"), "its own plan");
        assert!(!super::needs_card("c", ""), "the person");
        assert!(super::needs_card("c", "other"));
    }

    #[test]
    fn a_plan_moves_only_onto_a_chat_without_an_open_one() {
        let open = json!({"status": "open"}).as_object().cloned().unwrap();
        let done = json!({"status": "finished"}).as_object().cloned().unwrap();
        assert!(super::move_refusal(None, "t").is_none());
        assert!(super::move_refusal(Some(&done), "t").is_none());
        assert!(super::move_refusal(Some(&open), "t").unwrap().contains("already has an open plan"));
    }

    #[test]
    fn a_section_or_a_done_step_never_asks_the_tick_gate() {
        let plan = json!({"nodes": [{"id": "sec", "status": "pending", "children": [{"id": "a", "status": "completed", "children": []}]}]});
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        // A section, an already completed step and a missing one never reach the lane lookup.
        for id in ["sec", "a", "gone"] {
            assert_eq!(rt.block_on(super::tick_gate(&plan, id, &json!({}), "")), Ok(()));
        }
    }

    #[test]
    fn only_a_plans_own_chat_or_the_person_rewrites_it() {
        assert!(super::other_chats_plan("lead", "member").is_some(), "a member can't rewrite its lead's plan");
        assert!(super::other_chats_plan("lead", "lead").is_none(), "the plan's own chat may");
        assert!(super::other_chats_plan("lead", "").is_none(), "the person may");
    }

    #[test]
    fn create_never_replaces_an_open_plan() {
        let open = json!({"status": "open"}).as_object().cloned().unwrap();
        let done = json!({"status": "finished"}).as_object().cloned().unwrap();
        assert!(super::create_refusal(None, "c", "other").is_none(), "no plan yet: a swarm may make its lead's");
        assert!(super::create_refusal(Some(&open), "c", "c").unwrap().contains("already has an open plan"));
        assert!(super::create_refusal(Some(&open), "c", "other").unwrap().contains("can't rewrite"));
        assert!(super::create_refusal(Some(&done), "c", "c").is_none(), "a finished plan may be replaced");
        assert!(super::create_refusal(Some(&open), "c", "").is_none(), "the person may");
    }

    #[test]
    fn a_section_is_found_by_id_number_or_one_title() {
        let plan = json!({"nodes": [
            {"id": "a1", "content": "Build the thing", "children": [{"id": "b1", "content": "Build tests", "children": []}]},
            {"id": "c1", "content": "Ship", "children": []},
        ]});
        let pairs = super::tree::outline_numbers(super::tree::nodes_of(&plan));
        assert_eq!(super::find_section(&pairs, "b1").map(|(n, _)| n), Some("1.1".into()));
        assert_eq!(super::find_section(&pairs, "2.").map(|(n, _)| n), Some("2".into()));
        assert_eq!(super::find_section(&pairs, "ship").map(|(n, _)| n), Some("2".into()));
        assert!(super::find_section(&pairs, "build").is_none()); // two titles start so
        assert!(super::find_section(&pairs, "build t").is_none()); // "build the thing" starts so too
        assert_eq!(super::find_section(&pairs, "build te").map(|(n, _)| n), Some("1.1".into()));
    }

    #[test]
    fn an_edit_reply_cuts_long_notes_and_names_closed_sections() {
        let plan = json!({"id": "p", "chat_id": "c", "title": "T", "status": "open", "kind": "project", "nodes": [
            {"id": "s1", "content": "Sec", "status": "completed", "children": [{"id": "x", "content": "X", "status": "completed", "body_markdown": "n".repeat(300), "children": []}]},
        ]});
        let out = super::edit_result(&plan, super::find(&plan, "x"));
        assert!(out["node"]["body_markdown"].as_str().unwrap().ends_with("… (ducky_get_plan(section=…) has the rest)"));
        assert!(out["node"].get("children").is_none());
        assert_eq!(super::sections_closed_by(&plan, "x").len(), 1);
    }
}

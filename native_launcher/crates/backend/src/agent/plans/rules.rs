//! Plan edits and their rules (`plans.py` add/update/delete/move, `plan_edit_rules.py`):
//! who may change which step, the status gate, `after` ordering, reopening and closing.
//!
//! Every edit here changes a loaded document in memory and returns an error the way
//! Python raises one, in the same order; the caller saves it ([`super::store`]).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use super::tree::{
    at, at_mut, children, cut, flatten, id, index_path, is_done, normalize_after, normalize_kind, normalize_status, nodes_of, outline_numbers,
    path_to, s, siblings_mut, status, todos_to_nodes, Doc,
};
use crate::store::pyjson::repr;

pub const NO_CHECK_NOTE: &str = "(no check tool ran this turn)";
static VERIFY_STEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[\W\d_]*(?:verify|verification)\b").expect("the verify pattern"));

/// Who makes an edit. The panel (the person) has no actor; an agent's tool call names the
/// chat that called it and the groups above it (`_chat_and_group_ids`).
#[derive(Clone, Debug, Default)]
pub struct Actor {
    pub chat: String,
    pub ids: Vec<String>,
    /// The person ticked it in the plan view: their word is the evidence.
    pub by_user: bool,
    /// A check tool ran this turn (`verify_evidence.has_evidence`).
    pub evidence: bool,
    /// The chat whose turn runs the call (`resolve_context().conv_id`); empty for the panel.
    /// A nudge reads this, not `chat`: a panel edit names a member's chat yet stamps.
    pub context: String,
}

fn template(doc: &Doc) -> bool {
    doc.get("kind").is_some_and(|kind| kind == "template")
}

fn nodes_mut(doc: &mut Doc) -> &mut Vec<Value> {
    if !doc.get("nodes").is_some_and(Value::is_array) {
        doc.insert("nodes".into(), json!([]));
    }
    doc.get_mut("nodes").and_then(Value::as_array_mut).expect("nodes is a list")
}

fn plan_chat(doc: &Doc) -> String {
    s(doc.get("chat_id").unwrap_or(&Value::Null))
}

pub fn plan_is_paused(plan: &Value) -> bool {
    s(&plan["status"]).trim().to_lowercase() == "paused"
}

/// `plan_structure_locked`: the plan plays or is finished. A flag the panel shows; it
/// never refuses an edit.
pub fn plan_structure_locked(plan: &Value) -> bool {
    match s(&plan["status"]).trim().to_lowercase().as_str() {
        "finished" => true,
        "paused" => false,
        _ => flatten(nodes_of(plan)).iter().any(|n| matches!(status(n).as_str(), "in_progress" | "completed" | "cancelled")),
    }
}

/// `is_verify_leaf`.
pub fn is_verify_leaf(node: &Value) -> bool {
    if !node.is_object() || !children(node).is_empty() {
        return false;
    }
    s(&node["id"]).to_lowercase().contains("verify") || VERIFY_STEP.is_match(&s(&node["content"]))
}

/// `_refuse_outside_own_section`: the lead and the person edit anything; a member edits
/// the steps inside its own sub plan, and the sub plan itself takes notes and status only.
pub fn refuse_outside_own_section(doc: &Doc, node_id: &str, actor: &Actor, notes_only: bool) -> Result<(), String> {
    if actor.by_user || actor.chat.is_empty() || template(doc) || actor.chat == plan_chat(doc) {
        return Ok(());
    }
    let roots = doc.get("nodes").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let trail = path_to(roots, node_id);
    let owned: Vec<&Value> = trail.iter().copied().filter(|n| !s(&n["assignee"]).is_empty()).collect();
    let Some(last_owned) = owned.last() else { return Ok(()) };
    let mine: Vec<String> = if actor.ids.is_empty() { vec![actor.chat.clone()] } else { actor.ids.clone() };
    let ours: Vec<&Value> = owned.iter().copied().filter(|n| mine.contains(&s(&n["assignee"]))).collect();
    let Some(first_ours) = ours.first() else {
        let target = trail.last().copied();
        let label = outline_numbers(roots).into_iter().find(|(_, n)| target.is_some_and(|t| std::ptr::eq(*n, t))).map_or_else(|| node_id.to_string(), |(l, _)| l);
        return Err(format!("Step {label} belongs to {}'s sub plan: ask your lead", s(&last_owned["assignee"])));
    };
    let last = trail.last().copied();
    if !notes_only && last.is_some_and(|l| std::ptr::eq(l, *first_ours)) && !children(first_ours).is_empty() {
        return Err("Your sub plan itself takes notes and status only: edit, move or delete the steps inside it, or ask your lead to change the section".into());
    }
    Ok(())
}

/// `_apply_status_gate`: a section completes only when its steps are done; a Verify step
/// ticked with no check this turn is ticked anyway, its notes saying so. `owner_evidence`:
/// the ticking chat owns the step (itself or through a group) and ran a check.
pub fn status_gate(node: &mut Value, wanted: &str, actor: &Actor, owner_evidence: bool) -> Result<String, String> {
    let st = normalize_status(&json!(wanted));
    if st == "completed" && !super::tree::descendants_done(node) {
        return Err("cannot complete a subplan while nested subplans are unfinished".into());
    }
    if st == "completed" && !actor.by_user && is_verify_leaf(node) && status(node) != "completed" && !actor.evidence && !owner_evidence {
        let body = s(&node["body_markdown"]).trim_end().to_string();
        if !body.contains(NO_CHECK_NOTE) {
            node["body_markdown"] = json!(format!("{body}\n{NO_CHECK_NOTE}").trim());
        }
    }
    Ok(st)
}

/// The checking half of [`status_gate`], for a node not yet borrowed for writing.
fn gate_refuses(node: &Value, wanted: &str) -> bool {
    normalize_status(&json!(wanted)) == "completed" && !super::tree::descendants_done(node)
}

/// `_reopen_above`: a step open again reopens the finished sections above it.
fn reopen_above(roots: &mut [Value], node_id: &str) {
    let Some(path) = index_path(roots, node_id) else { return };
    for depth in 1..path.len() {
        if let Some(up) = at_mut(roots, &path[..depth]) {
            if status(up) == "completed" {
                up["status"] = json!("in_progress");
            }
        }
    }
}

/// `_close_open_steps`: X every unfinished step, its notes saying why.
pub fn close_open_steps(nodes: &mut [Value], reason: &str) {
    let why = reason.trim();
    let line = if why.is_empty() { "Cancelled: plan closed".to_string() } else { format!("Cancelled: plan closed — {why}") };
    for node in nodes.iter_mut() {
        if let Some(kids) = node.get_mut("children").and_then(Value::as_array_mut).filter(|kids| !kids.is_empty()) {
            close_open_steps(kids, reason);
            continue;
        }
        let st = if node["status"].is_null() || s(&node["status"]).is_empty() { "pending".to_string() } else { status(node) };
        if is_done(&st) || !node.is_object() {
            continue;
        }
        node["status"] = json!("cancelled");
        let body = s(&node["body_markdown"]).trim_end().to_string();
        node["body_markdown"] = json!(format!("{body}\n\n{line}").trim());
    }
}

/// `_nudge`: the lead or the person added, re-assigned or rewrote this open step: stamp it,
/// so the team keeper starts its member again. A member's own edits are no nudge.
pub fn nudge(doc: &Doc, node: &mut Value, actor: &Actor, now: f64) {
    if template(doc) || is_done(&status(node)) {
        return;
    }
    if !actor.by_user && !actor.context.is_empty() && actor.context != plan_chat(doc) {
        return;
    }
    node["nudged_at"] = json!(now);
}

/// `_set_after`'s check: `node`'s new prerequisites, every one a step of this plan and
/// none inside it.
fn checked_after(roots: &[Value], node: &Value, after: &Value) -> Result<Vec<String>, String> {
    let wanted = normalize_after(after, &id(node));
    let known: Vec<String> = flatten(roots).into_iter().map(id).collect();
    let inside: Vec<String> = flatten(children(node)).into_iter().map(id).collect();
    let unknown: Vec<&str> = wanted.iter().filter(|sid| !known.contains(sid)).map(String::as_str).collect();
    if !unknown.is_empty() {
        return Err(format!("after: no step {} in this plan (use step ids from its outline)", unknown.join(", ")));
    }
    if wanted.iter().any(|sid| inside.contains(sid)) {
        return Err("after: a step can't wait for one of its own sub-steps".into());
    }
    Ok(wanted)
}

fn set_after(node: &mut Value, after: Vec<String>) {
    match node.as_object_mut() {
        Some(fields) if after.is_empty() => drop(fields.shift_remove("after")),
        Some(fields) => drop(fields.insert("after".into(), json!(after))),
        None => {}
    }
}

/// `_refuse_if_waiting`, with `after` as the step will have it.
fn refuse_if_waiting(doc: &Doc, node: &Value, after: &[String]) -> Result<(), String> {
    let mut probe = node.clone();
    probe["after"] = json!(after);
    let plan = Value::Object(doc.clone());
    let pending = super::tree::waiting_on(&plan, &probe);
    if pending.is_empty() {
        return Ok(());
    }
    let rows: Vec<String> = pending.iter().map(|p| format!("`{}` {} ({})", s(&p["id"]), s(&p["content"]), s(&p["status"]))).collect();
    Err(format!(
        "step `{}` waits for {}. Nothing to do or report until they finish: the plan wakes you then. Its coordinator can change the order with ducky_plan_update_node(node_id=..., after=[...]).",
        s(&node["id"]),
        rows.join("; ")
    ))
}

fn clamp(index: Option<i64>, len: usize) -> usize {
    index.map_or(len, |i| i.clamp(0, len as i64) as usize)
}

/// `add_node`: `node` (normalised, its notes capped) under `parent_id`, or at the top.
/// A fix for a finished section reopens it, so its owner is woken again.
pub fn add_node(doc: &mut Doc, mut node: Value, parent_id: &str, index: Option<i64>, after: Option<&Value>, actor: &Actor, now: f64) -> Result<(), String> {
    nudge(doc, &mut node, actor, now);
    let parent = parent_id.trim().to_string();
    if !parent.is_empty() {
        refuse_outside_own_section(doc, &parent, actor, true)?;
    }
    if let Some(after) = after {
        let wanted = checked_after(nodes_mut(doc), &node, after)?;
        set_after(&mut node, wanted);
    }
    let roots = nodes_mut(doc);
    if parent.is_empty() {
        let at_index = clamp(index, roots.len());
        roots.insert(at_index, node);
        return Ok(());
    }
    let path = match index_path(roots, &parent) {
        Some(path) => path,
        None => {
            // A section's title instead of its id: taken when exactly one matches.
            let wanted = parent.to_lowercase();
            let named: Vec<String> = flatten(roots).into_iter().filter(|n| s(&n["content"]).trim().to_lowercase() == wanted).map(id).collect();
            if named.len() != 1 {
                let list = |sections: bool| {
                    let ids: Vec<String> = roots.iter().filter(|n| children(n).is_empty() != sections).map(id).collect();
                    if ids.is_empty() { "none".to_string() } else { ids.join(", ") }
                };
                return Err(format!(
                    "parent node not found: {} (sections: {}; top-level steps: {}). Pass a node id from the plan outline, or leave parent_id empty for a top-level step",
                    repr(&json!(parent)),
                    list(true),
                    list(false)
                ));
            }
            index_path(roots, &named[0]).ok_or("parent node not found")?
        }
    };
    let parent_node = at(roots, &path).ok_or("parent node not found")?;
    let reopen = status(parent_node) == "completed" && !children(parent_node).is_empty();
    let parent_node = at_mut(roots, &path).ok_or("parent node not found")?;
    if !parent_node["children"].is_array() {
        parent_node["children"] = json!([]);
    }
    let kids = parent_node["children"].as_array_mut().expect("children is a list");
    let at_index = clamp(index, kids.len());
    kids.insert(at_index, node);
    if reopen {
        for depth in 1..=path.len() {
            if let Some(up) = at_mut(roots, &path[..depth]) {
                if status(up) == "completed" {
                    up["status"] = json!("in_progress");
                }
            }
        }
    } else if let Some(up) = at_mut(roots, &path).filter(|up| status(up) == "completed") {
        up["status"] = json!("pending");
    }
    if let Some(up) = at_mut(roots, &path).filter(|up| s(&up["kind"]) == "step") {
        up["kind"] = json!("subplan");
    }
    Ok(())
}

/// What an `update_node` call sends; None = not sent.
#[derive(Clone, Debug, Default)]
pub struct NodeEdit {
    pub content: Option<String>,
    pub status: Option<String>,
    pub kind: Option<String>,
    pub body_markdown: Option<String>,
    pub assignee: Option<String>,
    pub after: Option<Value>,
    pub planned_assignee: Option<String>,
}

impl NodeEdit {
    /// `_changes_done_node`: any sent field differs from what `node` holds.
    fn changes(&self, node: &Value) -> bool {
        let differs = |key: &str, value: &Option<String>| value.as_ref().is_some_and(|v| v.trim() != s(&node[key]).trim());
        let after_differs = self.after.as_ref().is_some_and(|after| {
            let held: Vec<String> = node["after"].as_array().into_iter().flatten().map(s).collect();
            normalize_after(after, &s(&node["id"])) != held
        });
        differs("content", &self.content)
            || differs("kind", &self.kind)
            || differs("body_markdown", &self.body_markdown)
            || differs("assignee", &self.assignee)
            || after_differs
            || differs("planned_assignee", &self.planned_assignee)
            || differs("status", &self.status)
    }
}

/// `update_node`. Ok(false): a resend of what a done step already holds, nothing changed
/// (Python still saves it). `owner_evidence`: see [`status_gate`].
pub fn update_node(doc: &mut Doc, node_id: &str, edit: &NodeEdit, actor: &Actor, owner_evidence: bool, now: f64) -> Result<bool, String> {
    let roots = nodes_mut(doc).clone();
    let path = index_path(&roots, node_id).ok_or("node not found")?;
    let node = at(&roots, &path).ok_or("node not found")?;
    if !template(doc) && is_done(&status(node)) && !edit.changes(node) {
        return Ok(false);
    }
    let notes_only = edit.content.is_none() && edit.kind.is_none() && edit.assignee.is_none() && edit.after.is_none() && edit.planned_assignee.is_none();
    refuse_outside_own_section(doc, node_id, actor, notes_only)?;
    // Checked in Python's order, before anything is written.
    let after = edit.after.as_ref().map(|after| checked_after(&roots, node, after)).transpose()?;
    if edit.content.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err("content required".into());
    }
    let held_after: Vec<String> = node["after"].as_array().into_iter().flatten().map(s).collect();
    if let Some(wanted) = &edit.status {
        if wanted == "in_progress" && status(node) != "in_progress" && !actor.by_user {
            refuse_if_waiting(doc, node, after.as_deref().unwrap_or(&held_after))?;
        }
        if gate_refuses(node, wanted) {
            return Err("cannot complete a subplan while nested subplans are unfinished".into());
        }
    }
    let plan_doc = doc.clone();
    let roots = nodes_mut(doc);
    let node = at_mut(roots, &path).ok_or("node not found")?;
    if let Some(owner) = &edit.assignee {
        match owner.trim() {
            "" => drop(node.as_object_mut().map(|n| n.shift_remove("assignee"))),
            owner => node["assignee"] = json!(owner),
        }
    }
    if let Some(after) = after {
        set_after(node, after);
    }
    if let Some(planned) = &edit.planned_assignee {
        match planned.trim() {
            "" => drop(node.as_object_mut().map(|n| n.shift_remove("planned_assignee"))),
            planned => node["planned_assignee"] = json!(planned),
        }
    }
    if let Some(text) = &edit.content {
        node["content"] = json!(cut(text.trim(), 500));
    }
    if let Some(kind) = &edit.kind {
        let has_children = !children(node).is_empty();
        node["kind"] = json!(normalize_kind(&json!(kind), has_children));
    }
    if let Some(body) = &edit.body_markdown {
        node["body_markdown"] = json!(body);
    }
    if let Some(wanted) = &edit.status {
        // ponytail: P2's tick gate (`tick_gate.check_tick`, a member's lane with uncommitted
        // files) runs for agent ticks; it moves with the agent turn, the panel has no lane.
        let st = status_gate(node, wanted, actor, owner_evidence)?;
        node["status"] = json!(st);
        if !is_done(&st) {
            reopen_above(roots, node_id);
        }
    }
    if edit.assignee.is_some() || edit.body_markdown.is_some() || edit.content.is_some() || edit.after.is_some() {
        if let Some(node) = at_mut(nodes_mut(doc), &path) {
            nudge(&plan_doc, node, actor, now);
        }
    }
    Ok(true)
}

/// `delete_node`.
pub fn delete_node(doc: &mut Doc, node_id: &str, actor: &Actor) -> Result<(), String> {
    let path = index_path(nodes_mut(doc), node_id).ok_or("node not found")?;
    refuse_outside_own_section(doc, node_id, actor, false)?;
    let index = *path.last().ok_or("node not found")?;
    siblings_mut(nodes_mut(doc), &path).ok_or("node not found")?.remove(index);
    Ok(())
}

/// `move_node`: under `parent_id` (empty: the top) at `index`; never under itself.
pub fn move_node(doc: &mut Doc, node_id: &str, parent_id: &str, index: i64, actor: &Actor) -> Result<(), String> {
    let path = index_path(nodes_mut(doc), node_id).ok_or("node not found")?;
    let new_parent = parent_id.trim().to_string();
    refuse_outside_own_section(doc, node_id, actor, false)?;
    let roots = doc.get("nodes").and_then(Value::as_array).cloned().unwrap_or_default();
    if !new_parent.is_empty() {
        refuse_outside_own_section(doc, &new_parent, actor, true)?;
    } else if !actor.chat.is_empty() && actor.chat != plan_chat(doc) {
        // A member moves its steps within its own sub plan, never out to the top.
        let trail = path_to(&roots, node_id);
        if trail[..trail.len().saturating_sub(1)].iter().any(|n| !s(&n["assignee"]).is_empty()) {
            return Err("Move your step within your own sub plan (pass parent_id): ask your lead to move it out".into());
        }
    }
    // Checked before the step comes out, so a refused move leaves the plan as it was.
    if !new_parent.is_empty() {
        let node = at(&roots, &path).ok_or("node not found")?;
        if new_parent == id(node) || index_path(children(node), &new_parent).is_some() {
            return Err("cannot move a subplan under itself or a descendant".into());
        }
        index_path(&roots, &new_parent).ok_or("parent node not found")?;
    }
    let index_in = *path.last().ok_or("node not found")?;
    let moved = siblings_mut(nodes_mut(doc), &path).ok_or("node not found")?.remove(index_in);
    let roots = nodes_mut(doc);
    if new_parent.is_empty() {
        let at_index = clamp(Some(index), roots.len());
        roots.insert(at_index, moved);
        return Ok(());
    }
    let parent_path = index_path(roots, &new_parent).ok_or("parent node not found")?;
    let parent = at_mut(roots, &parent_path).ok_or("parent node not found")?;
    if !parent["children"].is_array() {
        parent["children"] = json!([]);
    }
    let kids = parent["children"].as_array_mut().expect("children is a list");
    let at_index = clamp(Some(index), kids.len());
    kids.insert(at_index, moved);
    parent["kind"] = json!("subplan");
    Ok(())
}

/// What an `update_plan` call sends; None = not sent.
#[derive(Clone, Debug, Default)]
pub struct PlanEdit {
    pub title: Option<String>,
    pub overview: Option<String>,
    pub body_markdown: Option<String>,
    pub nodes: Option<Value>,
    pub todos: Option<Value>,
    pub merge: bool,
    pub status: Option<String>,
    pub reason: String,
}

/// `update_plan`: the plan's own chat edits it at any time, playing or finished.
/// `status="finished"` closes it: every open step is X'd with the reason.
pub fn update_plan(doc: &mut Doc, edit: PlanEdit, actor: &Actor) -> Result<(), String> {
    let (mut overview, mut nodes) = (edit.overview, edit.nodes);
    if overview.is_some() || nodes.is_some() {
        let base = overview.clone().unwrap_or_else(|| s(doc.get("overview").unwrap_or(&Value::Null)));
        let (clean, recovered_nodes, recovered) = super::tree::scrub_overview(&base, nodes.as_ref().unwrap_or(&Value::Null));
        if overview.is_some() || recovered {
            overview = Some(clean);
        }
        if nodes.is_some() || recovered {
            nodes = Some(recovered_nodes);
        }
    }
    if let Some(title) = edit.title {
        let title = if title.is_empty() { "Plan".to_string() } else { title };
        doc.insert("title".into(), json!(cut(title.trim(), 200)));
    }
    if let Some(overview) = overview {
        doc.insert("overview".into(), json!(overview.trim()));
    }
    if let Some(body) = edit.body_markdown {
        doc.insert("body_markdown".into(), json!(body.trim()));
    }
    if let Some(st) = &edit.status {
        let st = if st.is_empty() { "open" } else { st.as_str() };
        doc.insert("status".into(), json!(cut(st.trim(), 40)));
        doc.insert("_status_set".into(), json!(true));
    }
    if let Some(nodes) = nodes {
        doc.insert("nodes".into(), Value::Array(super::tree::normalize_nodes(&nodes)));
    } else if let Some(todos) = edit.todos {
        let incoming = todos_to_nodes(&todos);
        if !edit.merge {
            doc.insert("nodes".into(), Value::Array(incoming));
        } else {
            // By id across the tree as it was: matching nodes change, new ones go at the top.
            let original: Vec<String> = flatten(nodes_mut(doc)).into_iter().map(id).collect();
            for mut item in incoming {
                let tid = id(&item);
                let roots = nodes_mut(doc).clone();
                match index_path(&roots, &tid).filter(|_| original.contains(&tid)) {
                    Some(path) => {
                        let owners = super::tree::owners_of(&roots, &tid);
                        let owner_evidence = actor.evidence && owners.iter().any(|o| actor.ids.contains(o));
                        let node = at_mut(nodes_mut(doc), &path).expect("the node just found");
                        let mut probe = node.clone();
                        let st = status_gate(&mut probe, &status(&item), &Actor { by_user: false, ..actor.clone() }, owner_evidence)
                            .unwrap_or_else(|_| if status(node).is_empty() { "pending".to_string() } else { status(node) });
                        // The gate's note lands on the step it ticked.
                        node["body_markdown"] = probe["body_markdown"].clone();
                        item["status"] = json!(st);
                        node["content"] = item["content"].clone();
                        node["status"] = item["status"].clone();
                    }
                    None => nodes_mut(doc).push(item),
                }
            }
        }
    }
    let finished = s(doc.get("status").unwrap_or(&Value::Null)).trim().to_lowercase() == "finished";
    if finished && edit.status.is_some() {
        close_open_steps(nodes_mut(doc), &edit.reason);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(nodes: Value) -> Doc {
        json!({"id": "p", "chat_id": "lead", "kind": "project", "nodes": nodes}).as_object().unwrap().clone()
    }

    fn step(id: &str, st: &str) -> Value {
        json!({"id": id, "content": id, "status": st, "kind": "step", "body_markdown": "", "children": []})
    }

    #[test]
    fn a_member_edits_only_its_own_sub_plan() {
        let plan = doc(json!([
            {"id": "a", "content": "A", "status": "pending", "assignee": "m1", "children": [step("a1", "pending")]},
            {"id": "b", "content": "B", "status": "pending", "assignee": "m2", "children": [step("b1", "pending")]},
        ]));
        let member = Actor { chat: "m1".into(), ..Actor::default() };
        assert_eq!(refuse_outside_own_section(&plan, "a1", &member, false), Ok(()));
        assert_eq!(refuse_outside_own_section(&plan, "b1", &member, false), Err("Step 2.1 belongs to m2's sub plan: ask your lead".into()));
        assert!(refuse_outside_own_section(&plan, "a", &member, false).unwrap_err().starts_with("Your sub plan itself takes notes"));
        assert_eq!(refuse_outside_own_section(&plan, "a", &member, true), Ok(()));
        for anyone in [Actor::default(), Actor { chat: "lead".into(), ..Actor::default() }, Actor { chat: "m1".into(), by_user: true, ..Actor::default() }] {
            assert_eq!(refuse_outside_own_section(&plan, "b1", &anyone, false), Ok(()));
        }
    }

    #[test]
    fn steps_are_added_by_id_or_title_and_reopen_a_finished_section() {
        let mut plan = doc(json!([{"id": "s", "content": "Build", "status": "completed", "kind": "subplan", "children": [step("s1", "completed")]}, step("t", "pending")]));
        add_node(&mut plan, step("new", "pending"), "build", None, None, &Actor::default(), 5.0).unwrap();
        let s = &plan["nodes"][0];
        assert_eq!((s["status"].clone(), s["children"][1]["id"].clone(), s["children"][1]["nudged_at"].clone()), (json!("in_progress"), json!("new"), json!(5.0)));
        add_node(&mut plan, step("first", "pending"), "", Some(-3), Some(&json!(["t"])), &Actor::default(), 5.0).unwrap();
        assert_eq!((plan["nodes"][0]["id"].clone(), plan["nodes"][0]["after"].clone()), (json!("first"), json!(["t"])));
        let err = add_node(&mut plan, step("x", "pending"), "nope", None, None, &Actor::default(), 5.0).unwrap_err();
        assert_eq!(err, "parent node not found: 'nope' (sections: s; top-level steps: first, t). Pass a node id from the plan outline, or leave parent_id empty for a top-level step");
        let err = add_node(&mut plan, step("x", "pending"), "", None, Some(&json!("zz")), &Actor::default(), 5.0).unwrap_err();
        assert_eq!(err, "after: no step zz in this plan (use step ids from its outline)");
        add_node(&mut plan, step("under", "pending"), "t", Some(0), None, &Actor::default(), 5.0).unwrap();
        assert_eq!(plan["nodes"][2]["kind"], "subplan");
    }

    #[test]
    fn updates_keep_pythons_rules() {
        let mut plan = doc(json!([
            {"id": "s", "content": "S", "status": "pending", "kind": "subplan", "children": [step("s1", "pending"), step("s2", "completed")]},
            step("w", "pending"),
        ]));
        let edit = |status: &str| NodeEdit { status: Some(status.into()), ..NodeEdit::default() };
        let agent = Actor { chat: "lead".into(), ..Actor::default() };
        assert_eq!(update_node(&mut plan, "s", &edit("completed"), &agent, false, 1.0), Err("cannot complete a subplan while nested subplans are unfinished".into()));
        let wait = NodeEdit { after: Some(json!(["s1"])), status: Some("in_progress".into()), ..NodeEdit::default() };
        assert!(update_node(&mut plan, "w", &wait, &agent, false, 1.0).unwrap_err().starts_with("step `w` waits for `s1` s1 (pending)"));
        assert_eq!(plan["nodes"][1].get("after"), None, "a refused edit writes nothing");
        assert_eq!(update_node(&mut plan, "s2", &edit("completed"), &agent, false, 1.0), Ok(false));
        assert_eq!(update_node(&mut plan, "s2", &edit("pending"), &agent, false, 1.0), Ok(true));
        assert_eq!(update_node(&mut plan, "s1", &NodeEdit { content: Some(" ".into()), ..NodeEdit::default() }, &agent, false, 1.0), Err("content required".into()));
        let clear = NodeEdit { assignee: Some("m".into()), body_markdown: Some("notes".into()), ..NodeEdit::default() };
        assert_eq!(update_node(&mut plan, "s1", &clear, &agent, false, 9.0), Ok(true));
        assert_eq!((plan["nodes"][0]["children"][0]["assignee"].clone(), plan["nodes"][0]["children"][0]["nudged_at"].clone()), (json!("m"), json!(9.0)));
        let unassign = NodeEdit { assignee: Some(String::new()), ..NodeEdit::default() };
        update_node(&mut plan, "s1", &unassign, &agent, false, 9.0).unwrap();
        assert_eq!(plan["nodes"][0]["children"][0].get("assignee"), None);
        let mut verify = doc(json!([step("verify-build", "pending")]));
        update_node(&mut verify, "verify-build", &edit("completed"), &agent, false, 1.0).unwrap();
        assert_eq!(verify["nodes"][0]["body_markdown"], NO_CHECK_NOTE);
        assert_eq!(update_node(&mut plan, "nope", &edit("completed"), &agent, false, 1.0), Err("node not found".into()));
    }

    #[test]
    fn a_reopened_step_reopens_its_section_and_moves_refuse_cycles() {
        let mut plan = doc(json!([{"id": "s", "content": "S", "status": "completed", "kind": "subplan", "children": [step("s1", "completed")]}, step("t", "pending")]));
        update_node(&mut plan, "s1", &NodeEdit { status: Some("pending".into()), ..NodeEdit::default() }, &Actor { by_user: true, ..Actor::default() }, false, 1.0).unwrap();
        assert_eq!(plan["nodes"][0]["status"], "in_progress");
        assert_eq!(move_node(&mut plan, "s", "s1", 0, &Actor::default()), Err("cannot move a subplan under itself or a descendant".into()));
        move_node(&mut plan, "t", "s", 0, &Actor::default()).unwrap();
        assert_eq!(plan["nodes"][0]["children"][0]["id"], "t");
        delete_node(&mut plan, "s1", &Actor::default()).unwrap();
        assert_eq!(plan["nodes"][0]["children"].as_array().unwrap().len(), 1);
        assert_eq!(delete_node(&mut plan, "s1", &Actor::default()), Err("node not found".into()));
    }

    #[test]
    fn finishing_a_plan_crosses_out_what_is_open() {
        let mut plan = doc(json!([step("a", "completed"), step("b", "pending"), {"id": "s", "content": "S", "status": "pending", "children": [step("c", "in_progress")]}]));
        update_plan(&mut plan, PlanEdit { status: Some("finished".into()), reason: "done early".into(), ..PlanEdit::default() }, &Actor::default()).unwrap();
        assert_eq!(plan["nodes"][1]["status"], "cancelled");
        assert_eq!(plan["nodes"][1]["body_markdown"], "Cancelled: plan closed — done early");
        assert_eq!(plan["nodes"][2]["children"][0]["status"], "cancelled");
        assert_eq!((plan["nodes"][0]["status"].clone(), plan["_status_set"].clone()), (json!("completed"), json!(true)));
        let mut merged = doc(json!([step("a", "pending")]));
        let todos = json!([{"id": "a", "content": "A2", "status": "completed"}, {"id": "n", "content": "New"}]);
        update_plan(&mut merged, PlanEdit { todos: Some(todos), merge: true, ..PlanEdit::default() }, &Actor::default()).unwrap();
        assert_eq!((merged["nodes"][0]["content"].clone(), merged["nodes"][0]["status"].clone(), merged["nodes"][1]["id"].clone()), (json!("A2"), json!("completed"), json!("n")));
    }
}

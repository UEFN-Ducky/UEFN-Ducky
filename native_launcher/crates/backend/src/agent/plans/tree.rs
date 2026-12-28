//! The plan tree (`coding_agents/plans.py`): a plan document's nodes normalised as Python
//! normalises them, walked, numbered and counted.
//!
//! A node is a JSON object `{id, content, status, kind, body_markdown, children}`, plus
//! `assignee`, `planned_assignee`, `after` and `nudged_at` when set: the very document the
//! Python backend stores, so a plan saved by either backend loads in the other.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::store::pyjson::{float, pystr, truthy};

pub type Doc = Map<String, Value>;

const STATUSES: [&str; 4] = ["pending", "in_progress", "completed", "cancelled"];

/// `_DONE`.
pub fn is_done(status: &str) -> bool {
    status == "completed" || status == "cancelled"
}

/// `str(value or "")`.
pub fn s(value: &Value) -> String {
    if truthy(value) {
        pystr(value)
    } else {
        String::new()
    }
}

/// `text[:n]`, by characters as Python slices.
pub fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `uuid.uuid4().hex[:n]`.
pub fn new_id(n: usize) -> String {
    crate::api::uuid4().replace('-', "")[..n].to_string()
}

/// `_safe_id`: letters, digits, `-` and `_` (anything else `_`), at most 80.
pub fn safe_id(raw: &str, fallback: &str) -> String {
    let safe: String = raw.trim().chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(80).collect();
    if safe.is_empty() {
        fallback.to_string()
    } else {
        safe
    }
}

pub fn status(node: &Value) -> String {
    s(&node["status"])
}

pub fn id(node: &Value) -> String {
    pystr(&node["id"])
}

/// A node's children (none when it has no list).
pub fn children(node: &Value) -> &[Value] {
    node["children"].as_array().map(Vec::as_slice).unwrap_or_default()
}

/// `_is_leaf_node`.
pub fn is_leaf(node: &Value) -> bool {
    children(node).is_empty()
}

pub fn normalize_status(raw: &Value) -> String {
    let status = if truthy(raw) { pystr(raw) } else { "pending".to_string() }.trim().to_lowercase();
    if STATUSES.contains(&status.as_str()) {
        status
    } else {
        "pending".to_string()
    }
}

pub fn normalize_kind(raw: &Value, has_children: bool) -> String {
    let kind = s(raw).trim().to_lowercase();
    match kind.as_str() {
        "step" | "subplan" => kind,
        _ if has_children => "subplan".to_string(),
        _ => "step".to_string(),
    }
}

/// A step's `after` holds this many ids at most. It was 20, cut without a word: a final check
/// behind 30 build steps lost ten of them (Dec 13 2026). A section id stands for all its steps.
pub const AFTER_MAX: usize = 200;

/// `_normalize_after`: the step ids a step waits for (a list, or one id / a comma list),
/// once each, never itself, at most [`AFTER_MAX`].
pub fn normalize_after(raw: &Value, own_id: &str) -> Vec<String> {
    let items: Vec<Value> = match raw {
        Value::String(text) => text.split(',').map(|part| Value::String(part.to_string())).collect(),
        Value::Array(items) => items.clone(),
        _ => Vec::new(),
    };
    let mut out: Vec<String> = Vec::new();
    for item in &items {
        let sid = s(item).trim().to_string();
        if !sid.is_empty() && sid != own_id && !out.contains(&sid) {
            out.push(sid);
        }
    }
    out.truncate(AFTER_MAX);
    out
}

/// `_normalize_node`: None for what is not a node (no object, no content).
pub fn normalize_node(raw: &Value, fallback_id: Option<&str>) -> Option<Value> {
    raw.as_object()?;
    let content = s(&raw["content"]).trim().to_string();
    if content.is_empty() {
        return None;
    }
    let given = if truthy(&raw["id"]) { pystr(&raw["id"]) } else { fallback_id.filter(|f| !f.is_empty()).map_or_else(|| new_id(10), str::to_string) };
    let nid = given.trim().to_string();
    let kids: Vec<Value> = raw["children"].as_array().into_iter().flatten().filter_map(|child| normalize_node(child, None)).collect();
    let mut node = Map::new();
    node.insert("id".into(), json!(nid));
    node.insert("content".into(), json!(cut(&content, 500)));
    node.insert("status".into(), json!(normalize_status(&raw["status"])));
    node.insert("kind".into(), json!(normalize_kind(&raw["kind"], !kids.is_empty())));
    node.insert("body_markdown".into(), json!(s(&raw["body_markdown"]).trim()));
    node.insert("children".into(), Value::Array(kids));
    let assignee = s(&raw["assignee"]).trim().to_string();
    if !assignee.is_empty() {
        node.insert("assignee".into(), json!(assignee));
    }
    let planned = s(&raw["planned_assignee"]).trim().to_string();
    if !planned.is_empty() {
        node.insert("planned_assignee".into(), json!(planned));
    }
    let after = normalize_after(&raw["after"], &nid);
    if !after.is_empty() {
        node.insert("after".into(), json!(after));
    }
    // Python's bool is a number too: `True` stamps 1.0.
    let nudged = match &raw["nudged_at"] {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::Bool(true) => 1.0,
        _ => 0.0,
    };
    if nudged > 0.0 {
        node.insert("nudged_at".into(), json!(nudged));
    }
    Some(Value::Object(node))
}

/// `_parse_nodes_json`: a list, or a JSON text holding one.
pub fn parse_nodes_json(raw: &Value) -> Option<Vec<Value>> {
    match raw {
        Value::Array(items) => Some(items.clone()),
        Value::String(text) if !text.trim().is_empty() => match serde_json::from_str(text.trim()) {
            Ok(Value::Array(items)) => Some(items),
            _ => None,
        },
        _ => None,
    }
}

pub fn normalize_nodes(raw: &Value) -> Vec<Value> {
    parse_nodes_json(raw).unwrap_or_default().iter().filter_map(|item| normalize_node(item, None)).collect()
}

static TOOL_XML: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)(?:</overview>\s*)?(?:<parameter\s+name=["']merge["']>.*?</parameter>\s*)?<parameter\s+name=["']nodes["']>\s*(.*)\s*(?:</parameter>\s*)?\s*$"#)
        .expect("the overview pattern")
});
static STRAY_CLOSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)</overview>\s*$").expect("the stray close pattern"));

/// `scrub_overview_and_recover_nodes`: tool XML an agent wrote into `overview` cut out,
/// and the `nodes` in it recovered when no nodes were sent. `(overview, nodes, recovered)`;
/// nodes Null = None.
pub fn scrub_overview(overview: &str, nodes: &Value) -> (String, Value, bool) {
    let coerced = parse_nodes_json(nodes);
    let has_nodes = coerced.as_ref().is_some_and(|list| !list.is_empty());
    if let Some(found) = TOOL_XML.captures(overview) {
        let start = found.get(0).map_or(0, |whole| whole.start());
        let clean = STRAY_CLOSE.replace(overview[..start].trim_end(), "").trim_end().to_string();
        if has_nodes {
            return (clean, Value::Array(coerced.unwrap_or_default()), false);
        }
        let dumped = Value::String(found.get(1).map_or("", |m| m.as_str()).to_string());
        if let Some(recovered) = parse_nodes_json(&dumped) {
            return (clean, Value::Array(recovered), true);
        }
        return (clean, nodes.clone(), false);
    }
    let mut text = overview.to_string();
    if STRAY_CLOSE.is_match(&text) {
        text = STRAY_CLOSE.replace(&text, "").trim_end().to_string();
    }
    match coerced {
        Some(list) => (text, Value::Array(list), false),
        None => (text, nodes.clone(), false),
    }
}

/// `_todos_to_nodes`: legacy flat todos as top-level steps.
pub fn todos_to_nodes(todos: &Value) -> Vec<Value> {
    let rows = todos.as_array().into_iter().flatten().filter(|item| item.is_object());
    rows.filter_map(|item| {
        let content = s(&item["content"]).trim().to_string();
        if content.is_empty() {
            return None;
        }
        let nid = if truthy(&item["id"]) { pystr(&item["id"]) } else { new_id(10) };
        Some(json!({
            "id": nid.trim(), "content": cut(&content, 500), "status": normalize_status(&item["status"]),
            "kind": "step", "body_markdown": "", "children": [],
        }))
    })
    .collect()
}

/// `_reset_node_statuses`: a copy with every step pending and no owners (templates, copies).
pub fn reset_statuses(nodes: &[Value]) -> Vec<Value> {
    nodes
        .iter()
        .map(|n| {
            let kids = reset_statuses(children(n));
            let nid = if truthy(&n["id"]) { pystr(&n["id"]) } else { new_id(10) };
            json!({
                "id": nid, "content": cut(&s(&n["content"]), 500), "status": "pending",
                "kind": normalize_kind(&n["kind"], !kids.is_empty()), "body_markdown": s(&n["body_markdown"]).trim(), "children": kids,
            })
        })
        .collect()
}

/// Where `node_id` is: the index in each list from the top down (`_walk_find`, first in
/// depth-first order).
pub fn index_path(roots: &[Value], node_id: &str) -> Option<Vec<usize>> {
    let wanted = node_id.trim();
    for (i, node) in roots.iter().enumerate() {
        if !node.is_object() {
            continue;
        }
        if id(node) == wanted {
            return Some(vec![i]);
        }
        if let Some(mut below) = index_path(children(node), wanted) {
            below.insert(0, i);
            return Some(below);
        }
    }
    None
}

/// The node at `path`.
pub fn at<'a>(roots: &'a [Value], path: &[usize]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    let mut node = roots.get(*first)?;
    for i in rest {
        node = children(node).get(*i)?;
    }
    Some(node)
}

pub fn at_mut<'a>(roots: &'a mut [Value], path: &[usize]) -> Option<&'a mut Value> {
    let (first, rest) = path.split_first()?;
    let mut node = roots.get_mut(*first)?;
    for i in rest {
        node = node.get_mut("children")?.as_array_mut()?.get_mut(*i)?;
    }
    Some(node)
}

/// The list `path`'s node sits in.
pub fn siblings_mut<'a>(roots: &'a mut Vec<Value>, path: &[usize]) -> Option<&'a mut Vec<Value>> {
    match path.split_last() {
        Some((_, [])) => Some(roots),
        Some((_, above)) => at_mut(roots, above)?.get_mut("children")?.as_array_mut(),
        None => None,
    }
}

/// `_path_to`: `node_id` and every section above it, outermost first.
pub fn path_to<'a>(roots: &'a [Value], node_id: &str) -> Vec<&'a Value> {
    let Some(path) = index_path(roots, node_id) else { return Vec::new() };
    (1..=path.len()).filter_map(|depth| at(roots, &path[..depth])).collect()
}

/// `_owners_of`: the assignees on `node_id` and every section above it.
pub fn owners_of(roots: &[Value], node_id: &str) -> Vec<String> {
    let mut out: Vec<String> = path_to(roots, node_id).into_iter().map(|n| s(&n["assignee"])).filter(|a| !a.is_empty()).collect();
    out.dedup();
    out
}

/// `_flatten_nodes`: depth first.
pub fn flatten(nodes: &[Value]) -> Vec<&Value> {
    let mut out = Vec::new();
    for node in nodes {
        out.push(node);
        out.extend(flatten(children(node)));
    }
    out
}

/// `doc["nodes"]` as a list (none when it is not one).
pub fn nodes_of(doc: &Value) -> &[Value] {
    doc["nodes"].as_array().map(Vec::as_slice).unwrap_or_default()
}

pub fn has_step(plan: &Value, step_id: &str) -> bool {
    flatten(nodes_of(plan)).iter().any(|n| id(n) == step_id)
}

/// `outline_numbers`: `(1, 1.1, 1.1.1, 2 …, node)` in tree order.
pub fn outline_numbers(nodes: &[Value]) -> Vec<(String, &Value)> {
    fn walk<'a>(items: &'a [Value], prefix: &str, out: &mut Vec<(String, &'a Value)>) {
        for (i, node) in items.iter().enumerate() {
            let label = if prefix.is_empty() { (i + 1).to_string() } else { format!("{prefix}.{}", i + 1) };
            out.push((label.clone(), node));
            walk(children(node), &label, out);
        }
    }
    let mut out = Vec::new();
    walk(nodes, "", &mut out);
    out
}

/// The `outline` rows a plan call answers with.
pub fn outline(nodes: &[Value], with_status: bool) -> Value {
    let rows = outline_numbers(nodes).into_iter().map(|(n, node)| {
        let mut row = json!({"n": n, "id": node["id"], "content": node["content"]});
        if with_status {
            row["status"] = node["status"].clone();
        }
        row
    });
    Value::Array(rows.collect())
}

/// `_descendants_done`.
pub fn descendants_done(node: &Value) -> bool {
    children(node).iter().filter(|c| c.is_object()).all(|c| is_done(&status(c)) && descendants_done(c))
}

/// `_rollup_completed_parents`: a section whose every step is done is completed. Empty
/// sections stay as they are, and so do done ones.
pub fn rollup(nodes: &mut [Value]) {
    fn one(node: &mut Value) {
        let Some(kids) = node.get_mut("children").and_then(Value::as_array_mut) else { return };
        for kid in kids.iter_mut().filter(|kid| kid.is_object()) {
            one(kid);
        }
        let kids: Vec<&Value> = children(node).iter().filter(|kid| kid.is_object()).collect();
        let all_done = !kids.is_empty() && kids.iter().all(|kid| is_done(&status(kid)) && descendants_done(kid));
        if all_done && !is_done(&status(node)) {
            node["status"] = json!("completed");
        }
    }
    for node in nodes.iter_mut().filter(|node| node.is_object()) {
        one(node);
    }
}

/// `_normalize_plan_doc`: legacy todos and overview dumps healed into the tree.
pub fn normalize_doc(data: &Value, kind: &str) -> Doc {
    let mut doc = data.as_object().cloned().unwrap_or_default();
    doc.shift_remove("parent_chat_id");
    let (overview, nodes_raw, recovered) = scrub_overview(&s(doc.get("overview").unwrap_or(&Value::Null)), doc.get("nodes").unwrap_or(&Value::Null));
    doc.insert("overview".into(), json!(overview));
    let existing = doc.get("nodes").cloned().unwrap_or(Value::Null);
    let has_tree = existing.as_array().is_some_and(|list| !list.is_empty());
    let todos = doc.get("todos").cloned().unwrap_or(Value::Null);
    let mut nodes = if recovered || (!has_tree && !nodes_raw.is_null()) {
        normalize_nodes(&nodes_raw)
    } else if !has_tree && truthy(&todos) {
        todos_to_nodes(&todos)
    } else {
        normalize_nodes(if existing.is_array() { &existing } else { &nodes_raw })
    };
    rollup(&mut nodes);
    let flat: Vec<Value> = flatten(&nodes).into_iter().map(|n| json!({"id": n["id"], "content": n["content"], "status": n["status"]})).collect();
    doc.insert("nodes".into(), Value::Array(nodes));
    doc.insert("todos".into(), Value::Array(flat));
    doc.insert("kind".into(), json!(kind));
    let template = s(doc.get("template_id").unwrap_or(&Value::Null)).trim().to_string();
    doc.insert("template_id".into(), if template.is_empty() { Value::Null } else { json!(template) });
    let field = |doc: &Doc, name: &str, default: &str, max: usize| {
        let given = doc.get(name).filter(|v| truthy(v)).map_or_else(|| default.to_string(), pystr);
        let kept = cut(given.trim(), max);
        if kept.is_empty() { default.to_string() } else { kept }
    };
    let title = field(&doc, "title", "Plan", 200);
    let status = field(&doc, "status", "open", 40);
    doc.insert("title".into(), json!(title));
    doc.insert("body_markdown".into(), json!(s(doc.get("body_markdown").unwrap_or(&Value::Null)).trim()));
    doc.insert("status".into(), json!(status));
    doc
}

/// `_roll_plan_status`: every top step done finishes the plan; one open again reopens it.
pub fn roll_status(plan: &mut Doc) {
    let nodes = plan.get("nodes").and_then(Value::as_array).cloned().unwrap_or_default();
    if nodes.is_empty() {
        return;
    }
    if nodes.iter().all(|n| is_done(&status(n)) && descendants_done(n)) {
        plan.insert("status".into(), json!("finished"));
    } else if plan.get("status").is_some_and(|st| s(st) == "finished") {
        plan.insert("status".into(), json!("open"));
    }
}

/// The real steps under `nodes`, in tree order: a node with children is a title, not a step.
pub fn steps(nodes: &[Value]) -> Vec<&Value> {
    flatten(nodes).into_iter().filter(|n| n.is_object() && is_leaf(n)).collect()
}

/// `todo_progress`: [`count_steps`] of a plan; an old plan without a tree counts its todos.
pub fn progress(plan: &Value) -> Value {
    let nodes = nodes_of(plan);
    count_steps(if nodes.is_empty() { plan["todos"].as_array().map(Vec::as_slice).unwrap_or_default() } else { nodes })
}

/// The one count of a plan's steps: titles count nowhere, and a cancelled step is neither
/// done nor in the total.
pub fn count_steps(nodes: &[Value]) -> Value {
    let statuses: Vec<String> = steps(nodes).into_iter().map(|n| pystr(&n["status"])).collect();
    let count = |wanted: &str| statuses.iter().filter(|st| st.as_str() == wanted).count();
    json!({
        "total": statuses.iter().filter(|st| st.as_str() != "cancelled").count(),
        "completed": count("completed"),
        "cancelled": count("cancelled"),
        "in_progress": count("in_progress"),
        "pending": count("pending"),
    })
}

/// `next_open_leaf`: the step in progress, else the first pending one.
pub fn next_open_leaf(plan: &Value) -> Option<(String, &Value)> {
    if !plan.is_object() {
        return None;
    }
    let mut pending = None;
    for (label, node) in outline_numbers(nodes_of(plan)) {
        if !is_leaf(node) {
            continue;
        }
        let st = if truthy(&node["status"]) { pystr(&node["status"]) } else { "pending".to_string() };
        if st == "in_progress" {
            return Some((label, node));
        }
        if st == "pending" && pending.is_none() {
            pending = Some((label, node));
        }
    }
    pending
}

/// An open step that can start now, with the sections above it, outermost first.
pub struct Startable<'a> {
    pub step: &'a Value,
    pub above: Vec<&'a Value>,
}

/// The steps and sections still to do. Whatever sits under a cancelled section is off with it,
/// whatever its own status says: cancelling a section leaves its steps as they were.
pub fn open_ids(plan: &Value) -> HashSet<String> {
    fn walk(nodes: &[Value], off: bool, out: &mut HashMap<String, bool>) {
        for node in nodes.iter().filter(|n| n.is_object()) {
            let st = status(node);
            let off = off || st == "cancelled";
            // The last node with an id wins, as a dict built from the flat list keeps it.
            out.insert(id(node), !off && !is_done(&st));
            walk(children(node), off, out);
        }
    }
    let mut by_id = HashMap::new();
    walk(nodes_of(plan), false, &mut by_id);
    by_id.into_iter().filter(|(_, open)| *open).map(|(sid, _)| sid).collect()
}

/// `section_id` has a step that is still to do.
pub fn has_open_steps(plan: &Value, section_id: &str) -> bool {
    let open = open_ids(plan);
    path_to(nodes_of(plan), section_id).last().is_some_and(|section| steps(std::slice::from_ref(*section)).into_iter().any(|n| open.contains(&id(n))))
}

/// The open steps that can start now, in plan order: neither the step nor a section above it
/// still waits by `after` or is cancelled. The one rule for the keeper, a solo chat and a new team's seats.
pub fn can_start(plan: &Value) -> Vec<Startable<'_>> {
    fn walk<'a>(nodes: &'a [Value], above: &mut Vec<&'a Value>, open: &HashSet<String>, out: &mut Vec<Startable<'a>>) {
        for node in nodes.iter().filter(|n| n.is_object()) {
            if status(node) == "cancelled" || node["after"].as_array().into_iter().flatten().any(|sid| open.contains(&pystr(sid))) {
                continue;
            }
            if !is_leaf(node) {
                above.push(node);
                walk(children(node), above, open, out);
                above.pop();
            } else if matches!(node["status"].as_str(), Some("pending" | "in_progress")) {
                out.push(Startable { step: node, above: above.clone() });
            }
        }
    }
    let mut out = Vec::new();
    walk(nodes_of(plan), &mut Vec::new(), &open_ids(plan), &mut out);
    out
}

/// What keeps `section_id` from starting: the unfinished `after` steps of the sections above
/// it, its own and its open steps', once each. Empty when one of its steps can start, or none
/// is open.
pub fn held_by(plan: &Value, section_id: &str) -> Vec<String> {
    let path = path_to(nodes_of(plan), section_id);
    let Some(section) = path.last().copied() else { return Vec::new() };
    let open: Vec<&Value> = steps(std::slice::from_ref(section)).into_iter().filter(|n| !is_done(&status(n))).collect();
    if open.is_empty() || can_start(plan).iter().any(|o| id(o.step) == section_id || o.above.iter().any(|n| id(n) == section_id)) {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for node in path.into_iter().chain(flatten(children(section)).into_iter().filter(|n| !is_done(&status(n)))) {
        for wait in waiting_on(plan, node) {
            let sid = s(&wait["id"]);
            if !out.contains(&sid) {
                out.push(sid);
            }
        }
    }
    out
}

/// `waiting_on`: the unfinished steps `node` waits for, with their owners.
pub fn waiting_on(plan: &Value, node: &Value) -> Vec<Value> {
    let after: Vec<String> = node["after"].as_array().into_iter().flatten().map(pystr).collect();
    if after.is_empty() {
        return Vec::new();
    }
    let (flat, open) = (flatten(nodes_of(plan)), open_ids(plan));
    let mut out = Vec::new();
    for sid in after.into_iter().filter(|sid| open.contains(sid)) {
        let Some(pre) = flat.iter().rev().find(|n| id(n) == sid) else { continue };
        out.push(json!({"id": sid, "content": s(&pre["content"]), "status": status(pre), "assignee": s(&pre["assignee"])}));
    }
    out
}

/// `float(doc.get(a) or doc.get(b) or 0)`.
pub fn stamp(doc: &Value, first: &str, second: &str) -> f64 {
    let value = if truthy(&doc[first]) { &doc[first] } else { &doc[second] };
    float(value).unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_section_hands_out_no_step_and_holds_nobody() {
        let step = |id: &str, after: Value| json!({"id": id, "content": id, "status": "pending", "after": after, "children": []});
        let mut plan = json!({"nodes": [
            {"id": "art", "content": "Art", "status": "pending", "assignee": "m1", "children": [step("rock", json!([]))]},
            {"id": "docs", "content": "Docs", "status": "pending", "assignee": "m2", "children": [step("text", json!(["rock"]))]},
        ]});
        let starts = |plan: &Value| can_start(plan).iter().map(|o| id(o.step)).collect::<Vec<_>>();
        assert_eq!((starts(&plan), held_by(&plan, "docs")), (vec!["rock".to_string()], vec!["rock".to_string()]));
        assert!(has_open_steps(&plan, "art"));
        // Cancelled as a whole: its step still says "pending".
        plan["nodes"][0]["status"] = json!("cancelled");
        assert_eq!((starts(&plan), held_by(&plan, "docs")), (vec!["text".to_string()], vec![]));
        assert!(!has_open_steps(&plan, "art") && has_open_steps(&plan, "docs") && !has_open_steps(&plan, "nobody"));
    }

    #[test]
    fn a_node_is_normalised_as_python_does() {
        let raw = json!({"id": " a ", "content": "  Do it ", "status": "DONE", "after": "b, a,b,,c", "nudged_at": true,
                          "children": [{"content": ""}, {"id": "k", "content": "kid", "status": "Completed"}], "assignee": " x "});
        let node = normalize_node(&raw, None).unwrap();
        assert_eq!(node, json!({"id": "a", "content": "Do it", "status": "pending", "kind": "subplan", "body_markdown": "",
            "children": [{"id": "k", "content": "kid", "status": "completed", "kind": "step", "body_markdown": "", "children": []}],
            "assignee": "x", "after": ["b", "c"], "nudged_at": 1.0}));
        assert_eq!(normalize_node(&json!({"content": " "}), None), None);
        assert_eq!(normalize_node(&json!("text"), None), None);
        assert_eq!(normalize_node(&json!({"content": "x"}), Some("f")).unwrap()["id"], "f");
        assert_eq!(new_id(10).len(), 10);
        assert_eq!(normalize_after(&json!(["a", null, "a", 3]), "x"), ["a", "3"]);
        // 30 prerequisites stay 30 (they came back as 20); the cap is said, not silent.
        let many: Vec<String> = (0..250).map(|i| format!("s{i}")).collect();
        assert_eq!(normalize_after(&json!(&many[..30]), "x"), many[..30]);
        assert_eq!(normalize_after(&json!(many), "x").len(), AFTER_MAX);
        assert_eq!(safe_id(" a/b:c ", ""), "a_b_c");
        assert_eq!(safe_id("", "plan"), "plan");
    }

    #[test]
    fn overview_dumps_give_their_nodes_back() {
        let dumped = r#"Fix it</overview><parameter name="nodes">[{"id":"s","content":"Step"}]</parameter>"#;
        let (clean, nodes, recovered) = scrub_overview(dumped, &Value::Null);
        assert_eq!((clean.as_str(), recovered), ("Fix it", false), "the greedy group keeps </parameter>, as Python's does");
        assert_eq!(nodes, Value::Null);
        let (clean, nodes, recovered) = scrub_overview(r#"Fix <parameter name="nodes">[{"id":"s","content":"Step"}]"#, &Value::Null);
        assert_eq!((clean.as_str(), recovered, nodes[0]["id"].clone()), ("Fix", true, json!("s")));
        assert_eq!(scrub_overview("Plain</overview>  ", &json!("[]")), ("Plain".to_string(), json!([]), false));
    }

    #[test]
    fn a_legacy_doc_gets_its_tree_and_rolls_up() {
        let doc = normalize_doc(&json!({"todos": [{"id": "t", "content": "T", "status": "completed"}], "parent_chat_id": "p", "title": "  "}), "project");
        assert_eq!((doc.get("parent_chat_id"), &doc["title"], &doc["status"], &doc["template_id"]), (None, &json!("Plan"), &json!("open"), &Value::Null));
        assert_eq!(doc["todos"], json!([{"id": "t", "content": "T", "status": "completed"}]));
        let mut nodes = vec![json!({"id": "s", "status": "pending", "children": [{"id": "a", "status": "completed", "children": []}, {"id": "b", "status": "cancelled"}]})];
        rollup(&mut nodes);
        assert_eq!(nodes[0]["status"], "completed");
        let mut plan = Doc::new();
        plan.insert("nodes".into(), Value::Array(nodes));
        roll_status(&mut plan);
        assert_eq!(plan["status"], "finished");
    }

    #[test]
    fn walks_numbers_and_counts() {
        let plan = json!({"nodes": [
            {"id": "1", "status": "completed", "children": [{"id": "1a", "status": "completed", "children": []}]},
            {"id": "2", "status": "pending", "after": ["3", "1a"], "children": []},
            {"id": "3", "status": "in_progress", "content": "c", "assignee": "m", "children": [{"id": "3a", "status": "pending", "children": []}]},
        ]});
        let labels: Vec<String> = outline_numbers(nodes_of(&plan)).into_iter().map(|(n, _)| n).collect();
        assert_eq!(labels, ["1", "1.1", "2", "3", "3.1"]);
        assert_eq!(progress(&plan), json!({"total": 3, "completed": 1, "cancelled": 0, "in_progress": 0, "pending": 2}), "titles count nowhere");
        assert_eq!(next_open_leaf(&plan).map(|(n, node)| (n, id(node))), Some(("2".to_string(), "2".to_string())));
        assert_eq!(waiting_on(&plan, &plan["nodes"][1]), [json!({"id": "3", "content": "c", "status": "in_progress", "assignee": "m"})]);
        let path = index_path(nodes_of(&plan), "3a").unwrap();
        assert_eq!(path, [2, 0]);
        assert_eq!(path_to(nodes_of(&plan), "3a").iter().map(|n| id(n)).collect::<Vec<_>>(), ["3", "3a"]);
        assert_eq!(owners_of(nodes_of(&plan), "3a"), ["m"]);
        assert_eq!(progress(&json!({"todos": [{"status": "completed"}, {"status": "cancelled"}]}))["total"], 1);
    }

    #[test]
    fn a_step_can_start_when_neither_it_nor_a_section_above_it_waits() {
        let step = |id: &str, status: &str, after: &[&str]| json!({"id": id, "content": id, "status": status, "after": after, "children": []});
        let mut plan = json!({"nodes": [
            {"id": "build", "status": "pending", "children": [step("b1", "in_progress", &[]), step("b2", "pending", &["b1"])]},
            {"id": "test", "status": "pending", "after": ["build"], "children": [
                {"id": "deep", "status": "pending", "children": [step("t1", "pending", &[]), step("t2", "pending", &["t1", "gone"])]}]},
            {"id": "docs", "status": "pending", "children": [step("d1", "pending", &["b2"]), step("d2", "completed", &[])]},
            {"id": "over", "status": "completed", "children": [step("o1", "cancelled", &["b1"])]},
        ]});
        let can = |plan: &Value| can_start(plan).iter().map(|o| format!("{}<{}", id(o.step), o.above.iter().map(|n| id(n)).collect::<Vec<_>>().join("."))).collect::<Vec<_>>();
        assert_eq!(can(&plan), ["b1<build"]);
        assert_eq!(held_by(&plan, "build"), Vec::<String>::new(), "one of its steps can start");
        assert_eq!(held_by(&plan, "test"), ["build", "t1"]);
        assert_eq!(held_by(&plan, "deep"), ["build", "t1"], "a section above it holds it too");
        assert_eq!(held_by(&plan, "docs"), ["b2"]);
        assert_eq!((held_by(&plan, "over"), held_by(&plan, "nobody")), (vec![], vec![]), "nothing open waits for nothing");
        // A cancelled step frees what waited for it, like a finished one.
        plan["nodes"][0]["children"][1]["status"] = json!("cancelled");
        assert_eq!(can(&plan), ["b1<build", "d1<docs"]);
        plan["nodes"][0]["status"] = json!("completed");
        assert_eq!(can(&plan), ["b1<build", "t1<test.deep", "d1<docs"]);
    }

    #[test]
    fn only_real_steps_count() {
        // The same plan is counted in test_plan_progress.py and planOutlineNav.test.ts.
        let plan = json!({"nodes": [
            {"id": "t1", "status": "completed", "children": [{"id": "a", "status": "completed", "children": []}, {"id": "b", "status": "cancelled", "children": []}]},
            {"id": "t2", "status": "in_progress", "children": [{"id": "c", "status": "completed"}, {"id": "d", "status": "in_progress"}, {"id": "e", "status": "pending"}]},
        ]});
        assert_eq!(progress(&plan), json!({"total": 4, "completed": 2, "cancelled": 1, "in_progress": 1, "pending": 1}));
        // One step alone answers 1 of 1.
        let one = progress(&json!({"nodes": [plan["nodes"][0]["children"][0]]}));
        assert_eq!((one["completed"].clone(), one["total"].clone()), (json!(1), json!(1)));
        assert_eq!(progress(&Value::Null), json!({"total": 0, "completed": 0, "cancelled": 0, "in_progress": 0, "pending": 0}));
    }
}

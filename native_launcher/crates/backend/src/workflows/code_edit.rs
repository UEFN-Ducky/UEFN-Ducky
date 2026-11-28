//! A node's code in the Code tab: read it (`node_code`), write or revert it
//! (`edit_node_code`), with the wire checks (`pins.check_wires`, `_drop_wires`) and the
//! locked-node rule (`locks.locked_changes`) a save of the graph keeps.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::catalog::{node_specs, plugins};
use super::code_check::{check, code_sha};
use super::codegen::generate;
use super::graph::{clean_type, normalize_graph, signature_of, text};
use super::nodes::node_pins;
use super::store::{self, approve_code, get_workflow, CODE_TYPE, LOCAL};
use crate::api::Api;
use crate::store::pyjson::{py_eq, pystr, repr, truthy};

type Fields = Map<String, Value>;
type Signatures = HashMap<String, Value>;

const DATA_KIND: &str = "data";
const NODE_FIELDS: [&str; 8] = ["type", "config", "label", "description", "color", "icon", "locked", "width"];
const GROUP_FIELDS: [&str; 6] = ["name", "node_ids", "parent_id", "color", "icon", "locked"];
const FILE_TYPES: [&str; 7] = ["image", "audio", "video", "mesh", "svg", "pdf", "file"];

/// `accepts`: whether an output of type `source` may feed an input of type `target`.
pub fn accepts(target: &str, source: &str) -> bool {
    let (t, s) = (clean_type(Some(&json!(target))), clean_type(Some(&json!(source))));
    if t == s || t == "any" || t == "json" || s == "any" {
        return true;
    }
    match t.as_str() {
        "text" => s == "number" || s == "boolean",
        "images" => s == "image",
        "file" => FILE_TYPES.contains(&s.as_str()),
        _ => false,
    }
}

fn cfg_of(node: &Value) -> Fields {
    node.get("config").and_then(Value::as_object).cloned().unwrap_or_default()
}

fn pins_with(node: &Value, spec: Option<&Value>, sigs: &Signatures) -> Value {
    node_pins(node, spec, &mut |wid| sigs.get(wid).cloned())
}

/// `_pins_of`: a node's pins as the runner sees them; None for a node whose plugin is off.
fn pins_of(node: &Value, specs: &Fields, sigs: &Signatures) -> Option<Value> {
    if node["type"] == CODE_TYPE {
        let pins = cfg_of(node).get("pins").and_then(Value::as_object).cloned().unwrap_or_default();
        let list = |k: &str| pins.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
        return Some(json!({"exec": pins.get("exec") != Some(&Value::Bool(false)), "inputs": list("inputs"), "outputs": list("outputs")}));
    }
    specs.get(&text(node.get("type"))).map(|spec| pins_with(node, Some(spec), sigs))
}

fn pin<'a>(pins: &'a Value, side: &str, id: &Value) -> Option<&'a Value> {
    pins[side].as_array()?.iter().find(|p| &p["id"] == id)
}

/// `check_wires`: what is wrong with the data wires of a graph.
pub fn check_wires(graph: &Value, specs: &Fields, sigs: &Signatures) -> Vec<String> {
    let nodes: HashMap<String, &Value> = graph["nodes"].as_array().into_iter().flatten().filter(|n| n.is_object()).map(|n| (pystr(&n["id"]), n)).collect();
    let label = |n: &Value| {
        [n.get("label"), specs.get(&pystr(&n["type"])).and_then(|s| s.get("label")), n.get("type"), n.get("id")].into_iter().flatten().find(|v| truthy(v)).map(pystr).unwrap_or_else(|| "None".into())
    };
    let mut problems = Vec::new();
    for edge in graph["edges"].as_array().into_iter().flatten().filter(|e| e["kind"] == DATA_KIND) {
        let (Some(source), Some(target)) = (nodes.get(&pystr(&edge["source"])), nodes.get(&pystr(&edge["target"]))) else { continue };
        let (Some(s_spec), Some(t_spec)) = (specs.get(&pystr(&source["type"])), specs.get(&pystr(&target["type"]))) else { continue };
        let (s_pins, t_pins) = (pins_with(source, Some(s_spec), sigs), pins_with(target, Some(t_spec), sigs));
        let (src_pin, dst_pin) = (edge.get("source_pin").unwrap_or(&Value::Null), edge.get("target_pin").unwrap_or(&Value::Null));
        match (pin(&s_pins, "outputs", src_pin), pin(&t_pins, "inputs", dst_pin)) {
            (None, _) => problems.push(format!("{} has no output {}", label(source), repr(src_pin))),
            (_, None) => problems.push(format!("{} has no input {}", label(target), repr(dst_pin))),
            (Some(out), Some(into)) if !accepts(&text(into.get("type")), &text(out.get("type"))) => problems.push(format!(
                "{}.{} ({}) can't feed {}.{} ({})",
                label(source),
                pystr(&out["id"]),
                text(out.get("type")),
                label(target),
                pystr(&into["id"]),
                text(into.get("type"))
            )),
            _ => {}
        }
    }
    problems
}

/// `_drop_wires`: take out the wires that no longer fit the node's pins; returns them.
fn drop_wires(graph: &mut Value, node_id: &str, pins: &Value, specs: &Fields, sigs: &Signatures) -> Vec<Value> {
    let nodes: HashMap<String, Value> = graph["nodes"].as_array().into_iter().flatten().filter(|n| n.is_object()).map(|n| (pystr(&n["id"]), n.clone())).collect();
    let (mut kept, mut dropped) = (Vec::new(), Vec::new());
    for edge in graph["edges"].as_array().cloned().unwrap_or_default() {
        let (source, target) = (pystr(&edge["source"]), pystr(&edge["target"]));
        let mine_too = source == node_id || target == node_id;
        let mut reason = String::new();
        if edge["kind"] == DATA_KIND && mine_too {
            let feeds_me = target == node_id;
            let pin_id = edge.get(if feeds_me { "target_pin" } else { "source_pin" }).unwrap_or(&Value::Null);
            let mine = pins[if feeds_me { "inputs" } else { "outputs" }].as_array().into_iter().flatten().find(|p| p["id"] == pystr(pin_id));
            let other = nodes.get(if feeds_me { &source } else { &target });
            let other_pins = other.and_then(|o| pins_of(o, specs, sigs));
            match (mine, other_pins) {
                (None, _) => reason = format!("no {} {} any more", if feeds_me { "input" } else { "output" }, repr(&json!(pystr(pin_id)))),
                (Some(mine), Some(theirs_all)) => {
                    let their_id = edge.get(if feeds_me { "source_pin" } else { "target_pin" }).unwrap_or(&Value::Null);
                    if let Some(theirs) = pin(&theirs_all, if feeds_me { "outputs" } else { "inputs" }, their_id) {
                        let (into, out) = if feeds_me { (mine, theirs) } else { (theirs, mine) };
                        if !accepts(&text(into.get("type")), &text(out.get("type"))) {
                            reason = format!("{} can't feed {} any more", text(out.get("type")), text(into.get("type")));
                        }
                    }
                }
                _ => {}
            }
        } else if edge["kind"] != DATA_KIND && mine_too && pins.get("exec") == Some(&Value::Bool(false)) {
            reason = "a value node has no white pins".into();
        }
        if reason.is_empty() {
            kept.push(edge);
        } else {
            let mut row: Fields = ["source", "target", "kind", "source_pin", "target_pin"].iter().filter_map(|k| Some((k.to_string(), edge.get(*k)?.clone()))).collect();
            row.insert("reason".into(), json!(reason));
            dropped.push(Value::Object(row));
        }
    }
    graph["edges"] = Value::Array(kept);
    dropped
}

// --------------------------------------------------------------------------- locks

fn locked_ids(graph: &Value) -> (BTreeSet<String>, BTreeSet<String>) {
    let groups: HashMap<String, &Value> = graph["groups"].as_array().into_iter().flatten().map(|g| (text(g.get("id")), g)).collect();
    let mut locked_groups = BTreeSet::new();
    for gid in groups.keys() {
        let (mut at, mut seen) = (gid.clone(), BTreeSet::new());
        while !at.is_empty() && groups.contains_key(&at) && seen.insert(at.clone()) {
            if groups[&at].get("locked").is_some_and(truthy) {
                locked_groups.insert(gid.clone());
                break;
            }
            at = groups[&at].get("parent_id").filter(|p| truthy(p)).map(pystr).unwrap_or_default();
        }
    }
    let mut nodes: BTreeSet<String> = graph["nodes"].as_array().into_iter().flatten().filter(|n| n.get("locked").is_some_and(truthy)).map(|n| text(n.get("id"))).collect();
    for gid in &locked_groups {
        nodes.extend(groups[gid]["node_ids"].as_array().into_iter().flatten().map(pystr));
    }
    (nodes, locked_groups)
}

fn wires(graph: &Value, nid: &str) -> BTreeSet<[String; 5]> {
    graph["edges"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["source"] == nid || e["target"] == nid)
        .map(|e| ["source", "target", "kind", "source_pin", "target_pin"].map(|k| text(e.get(k))))
        .collect()
}

fn home(graph: &Value, nid: &str) -> String {
    graph["groups"].as_array().into_iter().flatten().find(|g| g["node_ids"].as_array().is_some_and(|ids| ids.iter().any(|i| i == nid))).map(|g| text(g.get("id"))).unwrap_or_default()
}

fn same(a: &Value, b: &Value, k: &str) -> bool {
    py_eq(a.get(k).unwrap_or(&Value::Null), b.get(k).unwrap_or(&Value::Null))
}

/// `locked_changes`: the locked nodes and groups of `old` that `new` moves, edits, rewires,
/// regroups or removes.
pub fn locked_changes(old: &Value, new: &Value) -> Vec<String> {
    let (before, after) = (normalize_graph(old), normalize_graph(new));
    let by_id = |g: &Value, k: &str| -> HashMap<String, Value> { g[k].as_array().into_iter().flatten().map(|n| (text(n.get("id")), n.clone())).collect() };
    let nodes_after = by_id(&after, "nodes");
    let (groups_before, groups_after) = (by_id(&before, "groups"), by_id(&after, "groups"));
    let (locked_nodes, locked_groups) = locked_ids(&before);
    let mut changed = Vec::new();
    for node in before["nodes"].as_array().into_iter().flatten() {
        let nid = text(node.get("id"));
        if !locked_nodes.contains(&nid) {
            continue;
        }
        let moved = |now: &Value| ["x", "y"].iter().any(|k| (node[*k].as_f64().unwrap_or(0.0) - now[*k].as_f64().unwrap_or(0.0)).abs() > 1e-6);
        let differs = match nodes_after.get(&nid) {
            None => true,
            Some(now) => moved(now) || NODE_FIELDS.iter().any(|k| !same(node, now, k)) || wires(&before, &nid) != wires(&after, &nid) || home(&before, &nid) != home(&after, &nid),
        };
        if differs {
            changed.push(if truthy(&node["label"]) { pystr(&node["label"]) } else { pystr(&node["type"]) });
        }
    }
    for gid in locked_groups {
        let group = &groups_before[&gid];
        if !groups_after.get(&gid).is_some_and(|now| GROUP_FIELDS.iter().all(|k| same(group, now, k))) {
            changed.push(format!("group {}", pystr(&group["name"])));
        }
    }
    changed
}

/// `changed_nodes`: ids of the nodes `new` adds or changes (moved, edited, rewired).
pub fn changed_nodes(old: &Value, new: &Value) -> Vec<String> {
    let (before, after) = (normalize_graph(old), normalize_graph(new));
    let was: HashMap<String, &Value> = before["nodes"].as_array().into_iter().flatten().map(|n| (text(n.get("id")), n)).collect();
    let mut out = Vec::new();
    for node in after["nodes"].as_array().into_iter().flatten() {
        let nid = text(node.get("id"));
        let differs = match was.get(&nid) {
            None => true,
            Some(was) => {
                ["x", "y"].iter().any(|k| (was[*k].as_f64().unwrap_or(0.0) - node[*k].as_f64().unwrap_or(0.0)).abs() > 1e-6)
                    || NODE_FIELDS.iter().any(|k| !same(was, node, k))
                    || wires(&before, &nid) != wires(&after, &nid)
            }
        };
        if differs {
            out.push(nid);
        }
    }
    out
}

/// `group_members`: every node in a group, nested groups included (outer nodes first).
pub fn group_members(groups: &[Value], group_id: &str) -> Vec<String> {
    let (mut out, mut todo, mut seen) = (Vec::new(), std::collections::VecDeque::from([group_id.to_string()]), BTreeSet::new());
    while let Some(gid) = todo.pop_front() {
        if !seen.insert(gid.clone()) {
            continue;
        }
        let Some(group) = groups.iter().find(|g| g["id"] == gid.as_str()) else { continue };
        out.extend(group["node_ids"].as_array().into_iter().flatten().map(pystr));
        todo.extend(groups.iter().filter(|g| g["parent_id"] == gid.as_str()).map(|g| pystr(&g["id"])));
    }
    out
}

// --------------------------------------------------------------------------- read and write

/// The signatures of the workflows a graph's Run workflow nodes call.
pub(super) async fn signatures(api: &Api, graph: &Value) -> Signatures {
    let mut out = Signatures::new();
    for node in graph["nodes"].as_array().into_iter().flatten().filter(|n| n["type"] == "workflow.call") {
        let wid = text(node["config"].get("workflow_id"));
        if wid.is_empty() || out.contains_key(&wid) {
            continue;
        }
        if let Ok(Some(wf)) = get_workflow(api, &wid).await {
            out.insert(wid, signature_of(wf["graph"]["nodes"].as_array().map(Vec::as_slice).unwrap_or_default()));
        }
    }
    out
}

fn node_of<'a>(graph: &'a Value, nid: &str) -> Option<&'a Value> {
    graph["nodes"].as_array()?.iter().find(|n| n.is_object() && pystr(&n["id"]) == nid)
}

fn is_local(wf: &Value) -> bool {
    Some(text(wf["owner"].get("kind"))).filter(|k| !k.is_empty()).unwrap_or_else(|| LOCAL.into()) == LOCAL
}

/// `node_code`: the JavaScript one node runs (a built-in's as generated code), its pins,
/// problems, what it was made from and whether it may run on its own here. `draft`: the
/// editor's unsaved node. `missing`: the error for a node the saved workflow doesn't have.
pub async fn node_code(api: &Api, workflow_id: &str, node_id: &str, draft: Option<&Value>, missing: &str) -> Result<Value, String> {
    let Some(wf) = get_workflow(api, workflow_id).await? else { return Ok(json!({"ok": false, "error": store::NOT_FOUND})) };
    let mut node = node_of(&wf["graph"], node_id).cloned();
    if let Some(d) = draft.filter(|d| !matches!(text(d.get("type")).as_str(), "" | CODE_TYPE)) {
        let mut made = d.clone();
        made["id"] = json!(node_id);
        made["config"] = Value::Object(cfg_of(d));
        node = Some(made);
    }
    let Some(node) = node else {
        return Ok(json!({"ok": false, "error": if missing.is_empty() { format!("node not found: {node_id}") } else { missing.to_string() }}));
    };
    let (wid, nid) = (text(wf.get("id")), pystr(&node["id"]));
    let cfg = cfg_of(&node);
    let specs = node_specs(&plugins(api).await);
    let sigs = signatures(api, &wf["graph"]).await;
    let mut out = if node["type"] == CODE_TYPE {
        let code = cfg.get("code").and_then(Value::as_str).unwrap_or_default().to_string();
        let checked = tokio::task::spawn_blocking({
            let code = code.clone();
            move || check(&code)
        })
        .await
        .map_err(|e| e.to_string())?;
        let based = cfg.get("based_on").filter(|b| b.is_object() && b.get("type").is_some_and(truthy)).cloned();
        let based_code = based.as_ref().map(|b| {
            let was = json!({"id": nid, "type": b["type"], "label": if truthy(&node["label"]) { node["label"].clone() } else { json!("") }, "config": b.get("config").filter(|c| c.is_object()).cloned().unwrap_or(json!({}))});
            generate(&was, &specs)["code"].clone()
        });
        let sha = text(checked.get("code_sha"));
        let approved = store::code_approved(api, &wid, &nid, &sha).await;
        json!({
            "kind": "custom", "code": code, "code_sha": sha, "based_on": based, "based_on_code": based_code,
            "pins": pins_of(&node, &specs, &sigs), "settings_spec": cfg.get("settings_spec").and_then(Value::as_array).cloned().unwrap_or_default(),
            "uses": cfg.get("uses").filter(|u| u.is_object()).cloned().unwrap_or_else(|| checked["uses"].clone()),
            "problems": checked["problems"], "convertible": true, "reason": "", "approved": approved,
        })
    } else {
        let made = generate(&node, &specs);
        let code = text(made.get("code"));
        let flow = made["kind"] == "flow";
        let checked = if flow {
            None
        } else {
            let code = code.clone();
            Some(tokio::task::spawn_blocking(move || check(&code)).await.map_err(|e| e.to_string())?)
        };
        json!({
            "kind": if flow { "flow" } else { "builtin" }, "code": code, "code_sha": code_sha(&code), "based_on": null, "based_on_code": null,
            "pins": pins_of(&node, &specs, &sigs).unwrap_or_else(|| json!({"exec": true, "inputs": [], "outputs": []})), "settings_spec": [],
            "uses": checked.as_ref().map_or(json!({"tools": [], "builtins": []}), |c| c["uses"].clone()),
            "problems": checked.as_ref().map_or(json!([]), |c| c["problems"].clone()),
            "convertible": truthy(&made["convertible"]), "reason": made["reason"], "approved": true,
        })
    };
    out["ok"] = json!(true);
    out["last_inputs"] = Value::Object(super::runner::last_inputs(&wf, &nid));
    Ok(out)
}

/// `_apply_edits`: each `{old, new}` in turn; every `old` must match exactly once.
fn apply_edits(mut code: String, edits: &[Value]) -> Result<String, String> {
    for (n, edit) in edits.iter().enumerate().map(|(i, e)| (i + 1, e)) {
        let (old, new) = (edit.get("old").and_then(Value::as_str), edit.get("new").and_then(Value::as_str));
        let (Some(old), Some(new)) = (old.filter(|o| !o.is_empty()), new) else {
            return Err(format!("Edit {n}: give old (text in the code now) and new (what replaces it)."));
        };
        let found = code.matches(old).count();
        if found != 1 {
            let place = if found == 0 { "isn't in the code".to_string() } else { format!("is in the code {found} times") };
            return Err(format!("Edit {n}: its old text {place}; it must match exactly once (take in more of the lines around it)."));
        }
        code = code.replacen(old, new, 1);
    }
    Ok(code)
}

/// What one edit asks for.
#[derive(Default)]
pub struct Edit {
    pub code: Option<String>,
    pub edits: Vec<Value>,
    pub revert: bool,
    pub expected_sha: String,
    pub allow_locked_changes: bool,
    /// A person saved it in the editor, which approves this node's code.
    pub person: bool,
    /// An agent saved it from a chat that allows everything: its yes approves the code too.
    pub chat_allows: bool,
}

fn refused(why: impl Into<String>) -> Result<Value, String> {
    Ok(json!({"ok": false, "error": why.into()}))
}

/// `edit_node_code`: write a node's code (a built-in becomes Custom code in this workflow
/// only), or revert it to the built-in it was made from, through the normal save.
pub async fn edit_node_code(api: &Arc<Api>, workflow_id: &str, node_id: &str, edit: Edit) -> Result<Value, String> {
    let Some(wf) = get_workflow(api, workflow_id).await? else { return refused(store::NOT_FOUND) };
    let mut graph = if wf["graph"].is_object() { wf["graph"].clone() } else { json!({"nodes": [], "edges": []}) };
    let Some(node) = node_of(&graph, node_id).cloned() else { return refused(format!("node not found: {node_id}")) };
    let (nid, ntype) = (pystr(&node["id"]), text(node.get("type")));
    let cfg = cfg_of(&node);
    let specs = node_specs(&plugins(api).await);
    let sigs = signatures(api, &graph).await;
    let mut node = node;
    let pins = if edit.revert {
        let based = cfg.get("based_on").filter(|b| b.is_object());
        if ntype != CODE_TYPE {
            return refused("This node runs its built-in step already.");
        }
        let Some(based) = based.filter(|b| b.get("type").is_some_and(truthy)) else {
            return refused("This Custom code node wasn't made from a built-in node, so there is nothing to revert to.");
        };
        node["type"] = json!(pystr(&based["type"]));
        node["config"] = based.get("config").filter(|c| c.is_object()).cloned().unwrap_or(json!({}));
        specs.get(&pystr(&based["type"])).map(|spec| pins_with(&node, Some(spec), &sigs))
    } else {
        if edit.code.is_some() && !edit.edits.is_empty() {
            return refused("Pass code (the whole module) or edits, not both.");
        }
        let (current, based) = if ntype == CODE_TYPE {
            (cfg.get("code").and_then(Value::as_str).unwrap_or_default().to_string(), None)
        } else {
            let made = generate(&node, &specs);
            if !truthy(&made["convertible"]) {
                return refused(Some(text(made.get("reason"))).filter(|r| !r.is_empty()).unwrap_or_else(|| "This node can't become custom code.".into()));
            }
            let current = text(made.get("code"));
            let sha = code_sha(&current);
            (current, Some(json!({"type": ntype, "config": cfg, "code_sha": sha})))
        };
        if !edit.expected_sha.trim().is_empty() && edit.expected_sha.trim() != code_sha(&current) {
            return Ok(json!({"ok": false, "conflict": true, "code_sha": code_sha(&current),
                "error": "The code changed since you read it. Read it again with get_workflow_node_code, then edit that."}));
        }
        let new_code = match (&edit.code, edit.edits.is_empty()) {
            (Some(code), _) => code.clone(),
            (None, false) => match apply_edits(current, &edit.edits) {
                Ok(code) => code,
                Err(why) => return refused(why),
            },
            (None, true) => return refused("Pass code (the whole module), edits ([{old, new}]) or revert=true."),
        };
        let checked = {
            let code = new_code.clone();
            tokio::task::spawn_blocking(move || check(&code)).await.map_err(|e| e.to_string())?
        };
        let kept_pins = if let Some(based) = based {
            let kept = specs.get(&ntype).map_or_else(|| json!({"exec": true, "inputs": [], "outputs": []}), |spec| pins_with(&node, Some(spec), &sigs));
            node["config"] = json!({"code": new_code, "based_on": based, "inputs": cfg.get("inputs").filter(|i| i.is_object()).cloned().unwrap_or(json!({})),
                "settings": {}, "spend": cfg.get("spend") == Some(&Value::Bool(true)), "pins": kept});
            Some(kept)
        } else {
            let kept = pins_of(&node, &specs, &sigs);
            let mut next: Fields = cfg.iter().filter(|(k, _)| *k != "code_sha").map(|(k, v)| (k.clone(), v.clone())).collect();
            next.insert("code".into(), json!(new_code));
            node["config"] = Value::Object(next);
            kept
        };
        node["type"] = json!(CODE_TYPE);
        let pins = if truthy(&checked["ok"]) { Some(checked["pins"].clone()) } else { kept_pins };
        if let Some(pins) = &pins {
            node["config"]["pins"] = pins.clone(); // what the wire checks below see (the save sets it the same way)
        }
        pins
    };
    if let Some(slot) = graph["nodes"].as_array_mut().and_then(|nodes| nodes.iter_mut().find(|n| n.is_object() && pystr(&n["id"]) == nid)) {
        *slot = node;
    }
    let dropped = pins.as_ref().map(|p| drop_wires(&mut graph, &nid, p, &specs, &sigs)).unwrap_or_default();
    let misfits = check_wires(&graph, &specs, &sigs);
    if !misfits.is_empty() {
        let shown: Vec<&str> = misfits.iter().take(10).map(String::as_str).collect();
        return Ok(json!({"ok": false, "error": format!("Some data wires don't fit: {}", shown.join("; ")), "wires": misfits}));
    }
    if !edit.allow_locked_changes {
        let held = locked_changes(&wf["graph"], &graph);
        if !held.is_empty() {
            return Ok(json!({"ok": false, "locked": held, "error": format!(
                "The user locked {}. Leave locked nodes exactly as they are, or ask the user; pass allow_locked_changes=true only after they agree.", held.join(", "))}));
        }
    }
    let mut args = Fields::new();
    args.insert("doc".into(), json!({"id": text(wf.get("id")), "graph": graph}));
    let out = store::save_workflow(api.clone(), args).await?;
    if !truthy(&out["ok"]) {
        return Ok(out);
    }
    let saved = out["workflow"].clone();
    let after = node_of(&saved["graph"], &nid).cloned().unwrap_or(json!({}));
    let custom = after["type"] == CODE_TYPE;
    if custom && is_local(&saved) && (edit.person || edit.chat_allows) {
        let by = if edit.person { "person" } else { "chat" };
        approve_code(api, &text(saved.get("id")), &nid, &code_sha(&text(after["config"].get("code"))), by).await?;
    }
    Ok(json!({
        "ok": true,
        "code_sha": if custom { after["config"].get("code_sha").cloned().unwrap_or(Value::Null) } else { Value::Null },
        "pins": if after.as_object().is_some_and(|a| !a.is_empty()) { pins_of(&after, &specs, &sigs) } else { pins },
        "wires_dropped": dropped,
        "problems": if custom { after["config"].get("problems").cloned().unwrap_or(json!([])) } else { json!([]) },
        "workflow": saved,
    }))
}

// --------------------------------------------------------------------------- panel calls

/// `get_workflow_node_code`: the Code tab; `node` is the editor's unsaved node.
pub async fn get_workflow_node_code(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let draft = args.get("node").filter(|n| n.is_object());
    node_code(&api, &text(args.get("workflow_id")), &text(args.get("node_id")), draft, "Save the workflow first to see its code.").await
}

/// `edit_workflow_node_code`: write a node's code (or revert it) and save; a person's save approves it.
pub async fn edit_workflow_node_code(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let edit = Edit {
        code: args.get("code").and_then(Value::as_str).map(str::to_string),
        edits: args.get("edits").and_then(Value::as_array).cloned().unwrap_or_default(),
        revert: args.get("revert").is_some_and(truthy),
        expected_sha: args.get("expected_sha").filter(|s| !s.is_null()).map(pystr).unwrap_or_default(),
        allow_locked_changes: false,
        person: true,
        chat_allows: false,
    };
    edit_node_code(&api, &text(args.get("workflow_id")), &text(args.get("node_id")), edit).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_types_like_python() {
        assert!(accepts("text", "number") && accepts("json", "image") && accepts("images", "image") && accepts("file", "pdf"));
        assert!(!accepts("number", "text") && !accepts("image", "images"));
        assert!(accepts("weird", "text")); // unknown types are "any"
    }

    #[test]
    fn edits_match_once() {
        assert_eq!(apply_edits("a b a".into(), &[json!({"old": "b", "new": "c"})]), Ok("a c a".into()));
        assert!(apply_edits("a b a".into(), &[json!({"old": "a", "new": "c"})]).unwrap_err().contains("2 times"));
        assert!(apply_edits("a".into(), &[json!({"old": "z", "new": "c"})]).unwrap_err().contains("isn't in the code"));
        assert!(apply_edits("a".into(), &[json!({"old": "", "new": "c"})]).unwrap_err().starts_with("Edit 1: give old"));
    }

    #[test]
    fn locks_hold_nodes_and_groups() {
        let old = json!({"nodes": [{"id": "a", "type": "t", "locked": true, "x": 1}, {"id": "b", "type": "t", "label": "B"}],
            "edges": [], "groups": [{"id": "g", "name": "G", "node_ids": ["b"], "locked": true}]});
        assert!(locked_changes(&old, &old).is_empty());
        let mut moved = old.clone();
        moved["nodes"][0]["x"] = json!(1.0);
        assert!(locked_changes(&old, &moved).is_empty()); // 1 and 1.0 are the same spot
        moved["nodes"][0]["x"] = json!(5);
        moved["nodes"][1]["label"] = json!("C");
        assert_eq!(locked_changes(&old, &moved), vec!["t", "B"]);
    }

    #[test]
    fn misfit_and_dropped_wires() {
        let specs: Fields = json!({
            "a": {"outputs": [{"id": "n", "type": "number"}]},
            "b": {"inputs": [{"id": "img", "type": "image"}]},
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        let mut graph = json!({"nodes": [{"id": "1", "type": "a"}, {"id": "2", "type": "b"}],
            "edges": [{"source": "1", "target": "2", "kind": "data", "source_pin": "n", "target_pin": "img"}, {"source": "1", "target": "2", "kind": "main"}]});
        let sigs = Signatures::new();
        assert_eq!(check_wires(&graph, &specs, &sigs), vec!["a.n (number) can't feed b.img (image)"]);
        let dropped = drop_wires(&mut graph, "2", &json!({"exec": false, "inputs": [], "outputs": []}), &specs, &sigs);
        assert_eq!(dropped.len(), 2);
        assert_eq!(dropped[0]["reason"], "no input 'img' any more");
        assert_eq!(dropped[1]["reason"], "a value node has no white pins");
        assert!(graph["edges"].as_array().is_some_and(Vec::is_empty));
    }
}

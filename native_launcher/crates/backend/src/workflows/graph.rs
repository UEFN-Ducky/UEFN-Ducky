//! A workflow's graph and folder path as the Python backend tidies them
//! (`backend/automations/store.py`: `normalize_graph`, `normalize_folder`, `signature_of`,
//! `trigger_of`, `keep_runs`; `pins.py`: `clean_type`, `clean_pins`). Pure functions: the
//! store, templates and bundles all go through these.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::store::pyjson::{pystr, truthy};

type Doc = Map<String, Value>;

/// Named colors a node or a group box can take (the editor maps them to theme colors).
const COLORS: [&str; 5] = ["red", "amber", "green", "blue", "purple"];
/// A picked icon is one emoji; emoji sequences run up to ~8 code points.
const ICON_MAX: usize = 8;
const FOLDER_NAME_MAX: usize = 64;
const FOLDER_PATH_MAX: usize = 512;
pub const RUN_CAP: i64 = 20;
const RUN_CAP_MAX: i64 = 100;
pub const BUILTIN_STARTERS: [&str; 4] = ["start.manual", "start.chat", "start.cron", "flow.input"];
pub const PIN_TYPES: [&str; 13] = ["text", "number", "boolean", "json", "any", "image", "images", "audio", "video", "mesh", "svg", "pdf", "file"];

/// `str(value or "")`.
pub fn text(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `str(value or "").strip()`.
pub fn stripped(value: Option<&Value>) -> String {
    text(value).trim().to_string()
}

/// The first `n` characters (Python's `text[:n]`).
fn cut(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `float(value)` where Python's would not raise; None where it raises.
fn py_float(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = s.trim().to_ascii_lowercase();
            match t.as_str() {
                "inf" | "+inf" | "infinity" | "+infinity" => Some(f64::INFINITY),
                "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
                "nan" | "+nan" | "-nan" => Some(f64::NAN),
                _ => t.replace('_', "").parse().ok().filter(|_| !t.starts_with('_') && !t.ends_with('_') && !t.contains("__")),
            }
        }
        _ => None,
    }
}

/// `float(value or 0)`; text that is no number reads as 0.
/// ponytail: Python raises there and the whole save fails; a 0 here is kinder and never seen.
fn float_or_zero(value: Option<&Value>) -> f64 {
    value.filter(|v| truthy(v)).and_then(py_float).unwrap_or(0.0)
}

fn icon(raw: Option<&Value>) -> String {
    let Some(Value::String(raw)) = raw else { return String::new() };
    let icon = raw.trim();
    if icon.is_empty() || icon.chars().count() > ICON_MAX || icon.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
        return String::new();
    }
    icon.to_string()
}

fn color(raw: Option<&Value>) -> Option<&str> {
    raw.and_then(Value::as_str).filter(|c| COLORS.contains(c))
}

/// Items of a JSON list; anything else holds none.
fn items(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
}

/// `normalize_graph`: nodes with an id and a type, wires between them (one data wire per
/// input pin, no duplicate flow wires), and the group boxes when the graph has any.
pub fn normalize_graph(raw: &Value) -> Value {
    let empty = Doc::new();
    let src = raw.as_object().unwrap_or(&empty);
    let mut nodes: Vec<Value> = Vec::new();
    for n in items(src.get("nodes")).iter().filter_map(Value::as_object) {
        let (nid, ntype) = (stripped(n.get("id")), stripped(n.get("type")));
        if nid.is_empty() || ntype.is_empty() {
            continue;
        }
        let config = n.get("config").filter(|c| c.is_object()).cloned().unwrap_or_else(|| json!({}));
        let mut node = json!({
            "id": nid,
            "type": ntype,
            "x": float_or_zero(n.get("x")),
            "y": float_or_zero(n.get("y")),
            "config": config,
            "label": text(n.get("label")),
            "description": text(n.get("description")),
        });
        if let Some(width) = n.get("width") {
            let width = py_float(width).filter(|w| w.is_finite()).map_or(320.0, |w| w.clamp(280.0, 720.0));
            node["width"] = json!(width);
        }
        if let Some(c) = color(n.get("color")) {
            node["color"] = json!(c);
        }
        if n.get("locked") == Some(&Value::Bool(true)) {
            node["locked"] = json!(true);
        }
        let pick = icon(n.get("icon"));
        if !pick.is_empty() {
            node["icon"] = json!(pick);
        }
        nodes.push(node);
    }
    let ids: HashSet<String> = nodes.iter().map(|n| n["id"].as_str().unwrap_or_default().to_string()).collect();
    let mut edges: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    let mut fed: HashSet<(String, String)> = HashSet::new();
    for e in items(src.get("edges")).iter().filter_map(Value::as_object) {
        let (source, target) = (stripped(e.get("source")), stripped(e.get("target")));
        let kind = Some(text(Some(e.get("kind").filter(|k| truthy(k)).unwrap_or(&json!("main"))))).map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).unwrap_or_else(|| "main".into());
        if !ids.contains(&source) || !ids.contains(&target) || source == target {
            continue;
        }
        if kind == "data" {
            let (source_pin, target_pin) = (stripped(e.get("source_pin")), stripped(e.get("target_pin")));
            if source_pin.is_empty() || target_pin.is_empty() || !fed.insert((target.clone(), target_pin.clone())) {
                continue;
            }
            edges.push(json!({"source": source, "target": target, "kind": kind, "source_pin": source_pin, "target_pin": target_pin}));
            continue;
        }
        if seen.insert((source.clone(), target.clone(), kind.clone())) {
            edges.push(json!({"source": source, "target": target, "kind": kind}));
        }
    }
    let mut out = json!({"nodes": nodes, "edges": edges});
    if src.contains_key("groups") {
        out["groups"] = Value::Array(normalize_groups(src.get("groups"), &ids));
    }
    out
}

/// Visual boxes: a node sits in at most one group; `parent_id` nests a group; missing
/// parents and loops become top level; a group with no nodes and no child groups goes.
fn normalize_groups(raw: Option<&Value>, ids: &HashSet<String>) -> Vec<Value> {
    let mut groups: Vec<Doc> = Vec::new();
    let mut order: Vec<String> = Vec::new();
    let mut parents: HashMap<String, String> = HashMap::new();
    let mut grouped: HashSet<String> = HashSet::new();
    for group in items(raw).iter().filter_map(Value::as_object) {
        let gid = stripped(group.get("id"));
        let Some(members) = group.get("node_ids").and_then(Value::as_array) else { continue };
        if gid.is_empty() || parents.contains_key(&gid) {
            continue;
        }
        let mut kept = Vec::new();
        for member in members.iter().filter_map(Value::as_str) {
            if ids.contains(member) && grouped.insert(member.to_string()) {
                kept.push(json!(member));
            }
        }
        parents.insert(gid.clone(), stripped(group.get("parent_id")));
        order.push(gid.clone());
        let name = Some(text(Some(group.get("name").filter(|n| truthy(n)).unwrap_or(&json!("Group"))))).map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| "Group".into());
        let mut bx = Doc::new();
        bx.insert("id".into(), json!(gid));
        bx.insert("name".into(), json!(name));
        bx.insert("node_ids".into(), Value::Array(kept));
        if let Some(c) = color(group.get("color")) {
            bx.insert("color".into(), json!(c));
        }
        if group.get("locked") == Some(&Value::Bool(true)) {
            bx.insert("locked".into(), json!(true));
        }
        let pick = icon(group.get("icon"));
        if !pick.is_empty() {
            bx.insert("icon".into(), json!(pick));
        }
        groups.push(bx);
    }
    for gid in &order {
        let mut seen = HashSet::from([gid.clone()]);
        let mut at = parents[gid].clone();
        while !at.is_empty() && parents.contains_key(&at) && !seen.contains(&at) {
            seen.insert(at.clone());
            at = parents[&at].clone();
        }
        if !at.is_empty() {
            parents.insert(gid.clone(), String::new());
        }
    }
    let mut alive: HashSet<String> = order.iter().cloned().collect();
    loop {
        let with_children: HashSet<&String> = alive.iter().map(|gid| &parents[gid]).filter(|p| !p.is_empty()).collect();
        let empty: HashSet<String> = groups
            .iter()
            .filter(|g| {
                let gid = g["id"].as_str().unwrap_or_default().to_string();
                alive.contains(&gid) && items(g.get("node_ids")).is_empty() && !with_children.contains(&gid)
            })
            .map(|g| g["id"].as_str().unwrap_or_default().to_string())
            .collect();
        if empty.is_empty() {
            break;
        }
        alive.retain(|gid| !empty.contains(gid));
    }
    let mut out = Vec::new();
    for mut group in groups {
        let gid = group["id"].as_str().unwrap_or_default().to_string();
        if alive.contains(&gid) {
            if alive.contains(&parents[&gid]) {
                group.insert("parent_id".into(), json!(parents[&gid]));
            }
            out.push(Value::Object(group));
        }
    }
    out
}

/// `normalize_folder`: `"Play tests/Tycoon"`, `""` = top level.
pub fn normalize_folder(raw: Option<&Value>) -> String {
    let path = text(raw).replace('\\', "/");
    let parts: Vec<String> = path.split('/').map(|part| cut(&part.split_whitespace().collect::<Vec<_>>().join(" "), FOLDER_NAME_MAX)).filter(|p| !p.is_empty()).collect();
    cut(&parts.join("/"), FOLDER_PATH_MAX)
}

pub fn folder_of(raw: &str) -> String {
    normalize_folder(Some(&json!(raw)))
}

/// Where `folder` lands when folder `src` moves to `dst` (None = not inside it).
pub fn moved_path(folder: &str, src: &str, dst: &str) -> Option<String> {
    if folder != src && !folder.starts_with(&format!("{src}/")) {
        return None;
    }
    let rest = &folder[src.len()..];
    Some(folder_of(&if dst.is_empty() { rest.to_string() } else { format!("{dst}{rest}") }))
}

/// Folders sorted as Python sorts them: segment by segment, case-folded.
pub fn sort_folders(paths: &mut [String]) {
    paths.sort_by_key(|p| p.split('/').map(str::to_lowercase).collect::<Vec<_>>());
}

pub fn clean_type(raw: Option<&Value>) -> String {
    let value = text(raw).trim().to_lowercase();
    if PIN_TYPES.contains(&value.as_str()) { value } else { "any".into() }
}

/// A pin list from a catalog row or plugin.json: id, label, type (+ required, default, description).
pub fn clean_pins(raw: Option<&Value>) -> Value {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in items(raw).iter().filter_map(Value::as_object) {
        let pid = stripped(row.get("id"));
        if pid.is_empty() || !seen.insert(pid.clone()) {
            continue;
        }
        let label = Some(text(row.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| pid.clone());
        let mut pin = json!({"id": pid, "label": label, "type": clean_type(row.get("type"))});
        if row.get("required").is_some_and(truthy) {
            pin["required"] = json!(true);
        }
        if let Some(default) = row.get("default") {
            pin["default"] = default.clone();
        }
        if row.get("description").is_some_and(truthy) {
            pin["description"] = json!(pystr(&row["description"]));
        }
        out.push(pin);
    }
    Value::Array(out)
}

fn nodes_of(nodes: &[Value], kind: &str) -> Vec<Doc> {
    nodes.iter().filter_map(Value::as_object).filter(|n| n.get("type").and_then(Value::as_str) == Some(kind)).cloned().collect()
}

fn config_rows<'a>(node: &'a Doc, key: &str) -> &'a [Value] {
    items(node.get("config").and_then(|c| c.get(key)))
}

/// `signature_of`: what a reusable workflow takes (Inputs node) and gives back (Return nodes).
pub fn signature_of(nodes: &[Value]) -> Value {
    let (inputs, returns) = (nodes_of(nodes, "flow.input"), nodes_of(nodes, "flow.output"));
    if inputs.is_empty() && returns.is_empty() {
        return Value::Null;
    }
    let mut params: Vec<Value> = Vec::new();
    for node in &inputs {
        for row in config_rows(node, "inputs").iter().filter_map(Value::as_object) {
            let name = stripped(row.get("name"));
            if !name.is_empty() && params.iter().all(|p| p["name"] != name.as_str()) {
                let mut param = json!({"name": name, "default": text(row.get("default"))});
                if row.get("type").is_some_and(truthy) {
                    param["type"] = json!(clean_type(row.get("type")));
                }
                params.push(param);
            }
        }
    }
    let mut outputs: Vec<String> = Vec::new();
    let mut output_types = Doc::new();
    for node in &returns {
        for row in config_rows(node, "outputs").iter().filter_map(Value::as_object) {
            let name = stripped(row.get("name"));
            if !name.is_empty() && !outputs.contains(&name) {
                outputs.push(name.clone());
                if row.get("type").is_some_and(truthy) {
                    output_types.insert(name, json!(clean_type(row.get("type"))));
                }
            }
        }
    }
    let mut out = json!({"inputs": params, "outputs": outputs});
    if !output_types.is_empty() {
        out["output_types"] = Value::Object(output_types);
    }
    out
}

fn every(seconds: f64) -> String {
    for (unit, size) in [("d", 86400.0), ("h", 3600.0), ("m", 60.0)] {
        if seconds >= size && seconds % size == 0.0 {
            return format!("Every {}{unit}", (seconds / size).floor() as i64);
        }
    }
    format!("Every {}s", seconds.trunc() as i64)
}

/// `trigger_of`: what starts it, for the list badge: schedule > event > function > chat
/// > manual. `triggers`: node types of enabled plugin triggers.
pub fn trigger_of(nodes: &[Value], triggers: &HashSet<String>) -> Value {
    if let Some(cron) = nodes.iter().find(|n| n.get("type").and_then(Value::as_str) == Some("start.cron")) {
        let cfg = cron.get("config").cloned().unwrap_or_else(|| json!({}));
        let seconds = cfg.get("interval_seconds").filter(|v| truthy(v)).map_or(Some(0.0), py_float).unwrap_or(0.0);
        let label = if seconds > 0.0 { every(seconds) } else { Some(text(cfg.get("cron"))).filter(|c| !c.is_empty()).unwrap_or_else(|| "Schedule".into()) };
        return json!({"kind": "schedule", "label": label});
    }
    let types: HashSet<String> = nodes.iter().map(|n| text(n.get("type"))).collect();
    if types.iter().any(|t| !BUILTIN_STARTERS.contains(&t.as_str()) && triggers.contains(t)) {
        return json!({"kind": "event", "label": "Event"});
    }
    if types.contains("flow.input") {
        return json!({"kind": "function", "label": "Function"});
    }
    if types.contains("start.chat") {
        return json!({"kind": "chat", "label": "Chat"});
    }
    json!({"kind": "manual", "label": "Manual"})
}

/// `keep_runs`: how many runs a workflow keeps, 1 to 100, default 20.
pub fn keep_runs(wf: Option<&Value>) -> i64 {
    let raw = wf.and_then(|w| w.get("keep_runs")).filter(|v| truthy(v));
    let wanted = match raw {
        None => RUN_CAP,
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(RUN_CAP as f64).trunc() as i64),
        Some(Value::String(s)) => match s.trim().parse() {
            Ok(n) => n,
            Err(_) => return RUN_CAP,
        },
        Some(_) => return RUN_CAP,
    };
    wanted.clamp(1, RUN_CAP_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_graph_keeps_only_what_python_keeps() {
        let raw = json!({
            "nodes": [
                {"id": " a ", "type": "start.manual", "x": "3", "width": 9000, "color": "pink", "locked": 1, "icon": "⚡"},
                {"id": "b", "type": "flow.output", "config": {"outputs": [{"name": "out", "type": "TEXT"}]}, "width": null},
                {"id": "", "type": "x"},
                "not a node",
            ],
            "edges": [
                {"source": "a", "target": "b"}, {"source": "a", "target": "b", "kind": "main"},
                {"source": "a", "target": "a"}, {"source": "a", "target": "zz"},
                {"source": "a", "target": "b", "kind": "data", "source_pin": "p", "target_pin": "q"},
                {"source": "a", "target": "b", "kind": "data", "source_pin": "r", "target_pin": "q"},
            ],
        });
        let out = normalize_graph(&raw);
        assert_eq!(out["nodes"].as_array().unwrap().len(), 2);
        assert_eq!(out["nodes"][0]["id"], "a");
        assert_eq!(out["nodes"][0]["x"], 3.0);
        assert_eq!(out["nodes"][0]["width"], 720.0);
        assert_eq!(out["nodes"][0].get("color"), None);
        assert_eq!(out["nodes"][0].get("locked"), None);
        assert_eq!(out["nodes"][0]["icon"], "⚡");
        assert_eq!(out["nodes"][1]["width"], 320.0);
        assert_eq!(out["edges"].as_array().unwrap().len(), 2);
        assert!(out.get("groups").is_none());
        let sig = signature_of(out["nodes"].as_array().unwrap());
        assert_eq!(sig, json!({"inputs": [], "outputs": ["out"], "output_types": {"out": "text"}}));
    }

    #[test]
    fn groups_drop_empties_and_loops() {
        let raw = json!({
            "nodes": [{"id": "a", "type": "t"}, {"id": "b", "type": "t"}],
            "groups": [
                {"id": "g1", "node_ids": ["a", "a"], "parent_id": "g2"},
                {"id": "g2", "node_ids": [], "parent_id": "g1"},
                {"id": "g3", "node_ids": ["a", "b"], "parent_id": "nope"},
                {"id": "g4", "node_ids": []},
            ],
        });
        let groups = normalize_graph(&raw)["groups"].clone();
        // g1 → g2 → g1 loops: both chains end at top level; g2 holds nothing and no child.
        assert_eq!(groups, json!([{"id": "g1", "name": "Group", "node_ids": ["a"]}, {"id": "g3", "name": "Group", "node_ids": ["b"]}]));
    }

    #[test]
    fn folders_badges_and_run_caps() {
        assert_eq!(normalize_folder(Some(&json!(" a  b \\ /c/"))), "a b/c");
        assert_eq!(moved_path("x/y", "x", "z"), Some("z/y".into()));
        assert_eq!(moved_path("xy", "x", "z"), None);
        assert_eq!(moved_path("x/y", "x", ""), Some("y".into()));
        let cron = json!([{"type": "start.cron", "config": {"interval_seconds": 7200}}]);
        assert_eq!(trigger_of(cron.as_array().unwrap(), &HashSet::new())["label"], "Every 2h");
        let odd = json!([{"type": "start.cron", "config": {"interval_seconds": 90}}]);
        assert_eq!(trigger_of(odd.as_array().unwrap(), &HashSet::new())["label"], "Every 90s");
        assert_eq!(keep_runs(Some(&json!({"keep_runs": "500"}))), 100);
        assert_eq!(keep_runs(Some(&json!({"keep_runs": "x"}))), 20);
        assert_eq!(keep_runs(Some(&json!({"keep_runs": 0}))), 20);
        assert_eq!(keep_runs(Some(&json!({"keep_runs": -4}))), 1);
    }
}

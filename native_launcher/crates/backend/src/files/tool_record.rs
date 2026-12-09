//! Plugin and Epic MCP tool results in the change journal (`backend/workspace/tool_record.py`):
//! one choke point for the in-app agent and the IDE bridge. Never fails the tool.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};

use crate::bridge::editor_ops::{classify, slot_path};
use crate::store::pyjson::{dumps, truthy};

// ducky_permission_prompt only answers an approval card; the approved call records itself.
const SKIP: [&str; 2] = ["ducky_call_tool", "ducky_permission_prompt"];
/// `tool_record._PLACE_VERBS` / `_PLACED`: what an Epic tool does comes from the words of its live
/// name, never a list of names (AddToSceneFromClass, SpawnActor, CreateEntity place something).
const PLACE_VERBS: [&str; 5] = ["add", "create", "spawn", "place", "instantiate"];
const PLACED: [&str; 5] = ["scene", "actor", "device", "entity", "prefab"];
const READ_PREFIXES: [&str; 9] = ["Get", "List", "Describe", "Find", "Query", "Is", "Has", "Can", "Export"];

fn tool_words(tool: &str) -> Vec<String> {
    crate::bridge::gateway::words(tool.rsplit('.').next().unwrap_or(tool))
}

fn places(tool: &str) -> bool {
    let words = tool_words(tool);
    words.first().is_some_and(|w| PLACE_VERBS.contains(&w.as_str())) && words.iter().any(|w| PLACED.contains(&w.as_str()))
}

fn spawns_actor(tool: &str) -> bool {
    places(tool) && !tool_words(tool).iter().any(|w| w == "entity" || w == "prefab")
}

fn runs_script(tool: &str) -> bool {
    let words = tool_words(tool);
    words.first().is_some_and(|w| w == "execute") && words.iter().any(|w| w == "python" || w == "script")
}
// Plan mode allowlists these so agents can tick a plan; they still change Ducky.
const PLAN_MUTATORS: [&str; 9] = [
    "ducky_create_plan", "ducky_update_plan", "ducky_plan_add_node", "ducky_plan_update_node", "ducky_plan_delete_node",
    "ducky_plan_move_node", "ducky_create_plan_template", "ducky_update_plan_template", "ducky_instantiate_plan_template",
];
/// `lanes.PATH_ARGS`: the pipeline journals these itself.
const PATH_TOOLS: [&str; 12] = [
    "workspace_write_file", "workspace_edit_file", "workspace_multi_edit", "workspace_replace_lines", "workspace_move_file",
    "workspace_delete_file", "create_project_verse_file", "create_project_file", "rename_project_entry", "move_project_entry",
    "delete_project_entry", "verse_test_scaffold",
];
const OPAQUE_RUNS_KEPT: usize = 256;

static OPAQUE_COUNTS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Mutex::default);
static OPAQUE_FALLBACK: AtomicU64 = AtomicU64::new(1);

fn s(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string()
}

fn chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn opaque_slot(run_id: &str, leaf: &str, kind: &str, program: &str) -> String {
    if run_id.is_empty() {
        return slot_path(kind, &format!("{leaf}/user-{}", OPAQUE_FALLBACK.fetch_add(1, Ordering::Relaxed)), "", program);
    }
    let count = {
        let mut counts = OPAQUE_COUNTS.lock().unwrap_or_else(|e| e.into_inner());
        if counts.len() >= OPAQUE_RUNS_KEPT && !counts.contains_key(run_id) {
            counts.clear(); // ponytail: Python drops the oldest; the number only has to be unique within its run
        }
        let count = counts.entry(run_id.to_string()).or_insert(0);
        *count += 1;
        *count
    };
    slot_path(kind, &format!("{leaf}/{run_id}-{count}"), "", program)
}

fn parse(text: &str) -> Value {
    if !text.trim().starts_with('{') {
        return json!({});
    }
    serde_json::from_str::<Value>(text).ok().filter(Value::is_object).unwrap_or_else(|| json!({}))
}

/// `extract_ducky`: the `_ducky` block of a plugin tool's JSON result.
fn extract_ducky(text: &str) -> Option<Value> {
    if !text.contains("_ducky") {
        return None;
    }
    serde_json::from_str::<Value>(text).ok()?.get("_ducky").filter(|v| v.is_object()).cloned()
}

fn is_read(name: &str) -> bool {
    // ponytail: plugin-declared plan/destructive tools are not passed; the built-in lists decide.
    !PLAN_MUTATORS.contains(&name) && crate::agent::turn::toolsets::is_plan_safe_tool(name, &BTreeSet::new(), &BTreeSet::new())
}

/// `_already_journaled`: the pipeline or the listener's own record wrote the row.
/// `classify("")` is the unknown command, so its note is `_UNKNOWN_NOTE`.
fn already_journaled(name: &str) -> bool {
    PATH_TOOLS.contains(&name) || classify(name).note != classify("").note
}

/// What [`record_tool_result`] would journal: `(command, params, sidecar)`, or None.
/// `program` is the plugin that owns the tool (`plugin_for_tool`, "ducky" for none).
pub fn plan(name: &str, args: &Value, text: &str, run_id: &str, program: &str) -> Option<(String, Value, Value)> {
    let name = name.trim();
    let args = if args.is_object() { args.clone() } else { json!({}) };
    if name.is_empty() || SKIP.contains(&name) || name.starts_with("changeset_") || is_read(name) {
        return None;
    }
    if let Some(side) = extract_ducky(text) {
        return Some((name.to_string(), args, side));
    }
    if name == "unreal__call_tool" {
        return epic(&args, text, run_id);
    }
    if already_journaled(name) {
        return None;
    }
    let short = if args.as_object().is_some_and(|a| a.is_empty()) { String::new() } else { chars(&dumps(&args), 120) };
    let side = json!({
        "program": program,
        "kind": "tool",
        "facet": "call",
        "slot": opaque_slot(run_id, name, "tool", program),
        "targets": [{"kind": "tool", "id": name, "label": name, "path": name}],
        "revertable": "none",
        "reason": format!("{program} did not report how to undo this; return _ducky (inverse/created) to make it revertable"),
        "summary": format!("{name} {short}").trim().to_string(),
        "after": {"result": chars(text, 2000)},
    });
    Some((name.to_string(), args, side))
}

/// Python's `a or b or ...` over string fields, stripped.
fn first(keys: &[(&Value, &str)]) -> String {
    keys.iter().map(|(v, k)| v.get(*k).filter(|x| truthy(x)).and_then(Value::as_str).unwrap_or_default()).find(|x| !x.is_empty()).unwrap_or_default().trim().to_string()
}

fn epic(args: &Value, text: &str, run_id: &str) -> Option<(String, Value, Value)> {
    let tool = s(args, "tool_name");
    let leaf = tool.rsplit('.').next().unwrap_or(&tool);
    if tool.is_empty() || READ_PREFIXES.iter().any(|p| leaf.starts_with(p)) {
        return None;
    }
    let inner = if args["arguments"].is_object() { args["arguments"].clone() } else { json!({}) };
    let toolset = s(args, "toolset_name");
    let blob = parse(text);

    if places(&tool) {
        let path = first(&[(&blob, "actor_path"), (&blob, "path"), (&blob, "ActorPath"), (&blob, "entity_path"), (&blob["returnValue"], "refPath"), (&inner, "label"), (&inner, "name")]);
        let label = Some(first(&[(&blob, "label"), (&blob, "name"), (&inner, "label"), (&inner, "name")])).filter(|l| !l.is_empty()).unwrap_or_else(|| path.clone());
        let guid = first(&[(&blob, "guid"), (&blob, "Guid")]);
        let created: Vec<Value> = if path.is_empty() && label.is_empty() {
            Vec::new()
        } else {
            let ident = if path.is_empty() { label.clone() } else { path };
            let kind = if truthy(&blob["entity_path"]) || truthy(&inner["entity_path"]) { "entity" } else { "actor" };
            let label = if label.is_empty() { ident.clone() } else { label };
            vec![json!({"kind": kind, "id": ident, "guid": guid, "label": label, "path": ident})]
        };
        let kind = if tool.contains("Entity") || tool.contains("Prefab") { "entity" } else { "actor" };
        let label = created.first().map(|c| first(&[(c, "label"), (c, "path")])).filter(|l| !l.is_empty()).unwrap_or_else(|| tool.clone());
        let side = json!({
            "created": created, "targets": created, "kind": kind, "facet": "exists",
            "revertable": if created.is_empty() { "manual" } else { "auto" }, "program": "uefn", "summary": format!("placed {label}"),
        });
        let command = if spawns_actor(&tool) { "spawn_actor".to_string() } else { tool };
        return Some((command, inner, side));
    }

    // Epic's script tools (execute_python chains call_tool).
    if runs_script(&tool) {
        let script = match &inner["script"] {
            Value::Object(o) => o.get("content").cloned().unwrap_or(Value::Null), // 43.00+: {content, language}
            other => other.clone(),
        };
        let before = script.as_str().filter(|c| !c.trim().is_empty()).map(|c| json!({"code": c})).unwrap_or(Value::Null);
        let side = json!({
            "program": "uefn", "kind": "world", "facet": "opaque", "slot": opaque_slot(run_id, &tool, "epic", "uefn"),
            "revertable": "manual", "summary": tool, "reason": "Epic script — effects are not modelled", "before": before,
        });
        return Some((tool, inner, side));
    }

    let keys = ["actor_path", "entity_path", "device", "asset_path", "destPath", "canvasPath", "path", "ActorPath", "label", "name"];
    let ident = [&blob, &inner].iter().flat_map(|src| keys.iter().map(move |k| src.get(*k).and_then(Value::as_str).map(str::trim).unwrap_or_default())).find(|v| !v.is_empty()).unwrap_or_default().to_string();
    let (kind, facet) = epic_kind_facet(&tool);
    let slot = if ident.is_empty() {
        opaque_slot(run_id, &if toolset.is_empty() { tool.clone() } else { format!("{toolset}.{tool}") }, "epic", "uefn")
    } else {
        slot_path(kind, &ident, facet, "uefn")
    };
    let targets = if ident.is_empty() { json!([]) } else { json!([{"kind": kind, "id": ident, "label": ident, "path": ident}]) };
    let side = json!({
        "program": "uefn", "kind": kind, "facet": facet, "revertable": "manual",
        "summary": format!("{tool} {ident}").trim().to_string(), "targets": targets, "slot": slot,
    });
    Some((tool, inner, side))
}

fn epic_kind_facet(tool: &str) -> (&'static str, &'static str) {
    let low = tool.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    if has(&["canvas", "card"]) {
        let facet = if matches!(low.as_str(), "createcanvas" | "savecardtocontent" | "promoteresult") { "asset" } else { "props" };
        ("canvas", facet)
    } else if has(&["material"]) {
        ("material", "props")
    } else if has(&["niagara", "particle"]) {
        ("niagara", "props")
    } else if has(&["widget", "umg"]) {
        ("umg", "props")
    } else if has(&["entity", "prefab"]) {
        ("entity", "props")
    } else if has(&["device"]) {
        ("device", "settings")
    } else if has(&["transform"]) {
        ("actor", "transform")
    } else {
        ("actor", "props")
    }
}

/// `record_tool_result`: journal a plugin / Epic result for the calling run. Never fails.
pub async fn record_tool_result(identity: Value, name: &str, args: &Value, text: &str, ok: bool, program: &str) {
    let run_id = s(&identity, "run_id");
    if let Some((command, params, side)) = plan(name, args, text, &run_id, program) {
        crate::bridge::editor_record::record(identity, command, params, json!({"_ducky": side}), ok, String::new()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_reads_and_journaled_tools() {
        assert!(plan("ducky_call_tool", &json!({}), "", "r", "ducky").is_none());
        assert!(plan("workspace_write_file", &json!({}), "", "r", "ducky").is_none());
        assert!(plan("unreal__call_tool", &json!({"tool_name": "GetActors"}), "", "r", "uefn").is_none());
        assert!(plan("unreal__call_tool", &json!({"toolset_name": "Gen.Canvas", "tool_name": "ExportGraph"}), "", "r", "uefn").is_none());
        let (_, _, canvas_side) = plan("unreal__call_tool", &json!({"toolset_name": "Gen.Cards", "tool_name": "SaveCardToContent", "arguments": {"destPath": "/Game/Chair"}}), "", "r1", "uefn").unwrap();
        assert_eq!(canvas_side["kind"], "canvas");
        assert_eq!(canvas_side["facet"], "asset");
        assert_eq!(canvas_side["slot"], "uefn://canvas/Game/Chair/asset");
        let (_, _, side) = plan("meshy_rig", &json!({"a": 1}), "done", "r1", "meshy").unwrap();
        assert_eq!(side["slot"], "meshy://tool/meshy_rig/r1-1");
        assert_eq!(side["summary"], "meshy_rig {\"a\": 1}");
    }
}

//! Epic's toolset and tool names, read live from the editor's MCP: never a table in Ducky
//! (`backend/mcp_plugins/epic_catalog.py`).
//!
//! A `call_tool` Epic answers "not found" is matched against what `list_toolsets` and the
//! describe tool `tools/list` names say right now. One live tool fits: the call goes out once
//! more with its name and its argument keys. None or several: the error names the closest live
//! tools. [`super::nested`] keeps the catalog per MCP session, so a reconnect reads it again.

use std::sync::LazyLock;

use serde_json::{json, Map, Value};

use crate::agent::teams::broker::ratio;
use crate::store::pyjson::pystr;

/// `{"Toolset.Tool": [argument keys]}`, in the order Epic listed them.
pub type Catalog = Vec<(String, Vec<String>)>;

static DOTTED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)+$").expect("pattern"));
/// UEFN 44 lists toolsets as text lines: `- Module.Class: description`.
static LINE_HEAD: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?m)^\s*[-*]\s*([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)+)\s*:").expect("pattern"));
const SCHEMA_KEYS: [&str; 5] = ["inputSchema", "input_schema", "parameters", "schema", "arguments"];

/// Case and underscores dropped: `set_properties` == `SetProperties`.
pub fn fold(name: &str) -> String {
    name.replace('_', "").to_lowercase()
}

fn text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => pystr(other),
    }
}

/// `split_call`: (toolset, tool); a lone `tool_name` may be `Toolset.Tool`.
pub fn split_call(args: &Map<String, Value>) -> (String, String) {
    let toolset = text(args.get("toolset_name"));
    let tool = text(args.get("tool_name"));
    if !toolset.is_empty() {
        if let Some(short) = tool.strip_prefix(&format!("{toolset}.")) {
            return (toolset, short.to_string());
        }
    } else if let Some((set, leaf)) = tool.rsplit_once('.') {
        return (set.to_string(), leaf.to_string());
    }
    (toolset, tool)
}

/// JSON text holding an object, as that object (Epic: "Expected object parameter: arguments").
fn as_object(arguments: &Value) -> Value {
    match arguments {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) if parsed.is_object() => parsed,
            _ => arguments.clone(),
        },
        other => other.clone(),
    }
}

/// `normalize_call`: `tool_name` short with its toolset in `toolset_name`, `arguments` an
/// object. Names are never changed here.
pub fn normalize_call(args: &Value) -> Value {
    let Some(object) = args.as_object() else { return args.clone() };
    let (toolset, tool) = split_call(object);
    let mut out = object.clone();
    if !toolset.is_empty() {
        out.insert("toolset_name".into(), Value::String(toolset));
    }
    if !tool.is_empty() || object.contains_key("tool_name") {
        out.insert("tool_name".into(), Value::String(tool));
    }
    if let Some(arguments) = object.get("arguments") {
        out.insert("arguments".into(), as_object(arguments));
    }
    Value::Object(out)
}

/// `_unwrap`: JSON text inside an answer (`{"returnValue": "<json>"}`), parsed.
fn unwrap(value: &Value) -> Value {
    match value {
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(parsed) if !parsed.is_string() => unwrap(&parsed),
            _ => value.clone(),
        },
        Value::Object(map) => Value::Object(map.iter().map(|(k, v)| (k.clone(), unwrap(v))).collect()),
        Value::Array(items) => Value::Array(items.iter().map(unwrap).collect()),
        other => other.clone(),
    }
}

fn parse_reply(reply: &str) -> Value {
    unwrap(&Value::String(reply.to_string()))
}

/// Every toolset name in a `list_toolsets` answer, whatever its shape.
pub fn toolset_names(reply: &str) -> Vec<String> {
    fn walk(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::String(s) => {
                // A listed line names its toolset before the colon; its description is not a name.
                let heads: Vec<String> = LINE_HEAD.captures_iter(s).map(|c| c[1].to_string()).collect();
                let parts = if heads.is_empty() { s.replace(',', " ").split_whitespace().map(str::to_string).collect() } else { heads };
                for part in parts {
                    if DOTTED.is_match(&part) && !found.contains(&part) {
                        found.push(part);
                    }
                }
            }
            Value::Object(map) => {
                for (key, inner) in map {
                    if DOTTED.is_match(key) && !found.contains(key) {
                        found.push(key.clone());
                    }
                    if key != "description" && key != "Description" {
                        walk(inner, found);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|inner| walk(inner, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(&parse_reply(reply), &mut found);
    found
}

fn arg_keys(tool: &Map<String, Value>) -> Vec<String> {
    for key in SCHEMA_KEYS {
        match tool.get(key) {
            Some(Value::Object(schema)) => {
                let props = if schema.contains_key("properties") { &schema["properties"] } else { &tool[key] };
                if let Some(props) = props.as_object() {
                    return props.keys().filter(|k| !["type", "required", "properties"].contains(&k.as_str())).cloned().collect();
                }
            }
            Some(Value::Array(params)) => {
                return params.iter().filter_map(|p| p.as_object()).filter(|p| p.get("name").is_some_and(truthy)).map(|p| text(p.get("name"))).collect();
            }
            _ => {}
        }
    }
    Vec::new()
}

/// Python's truth of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn first_text(map: &Map<String, Value>, keys: &[&str]) -> String {
    keys.iter().map(|k| map.get(*k)).find(|v| v.is_some_and(truthy)).map(|v| text(v)).unwrap_or_default()
}

/// `{"Toolset.Tool": [argument keys]}` from a describe answer, whatever its shape: a dict that
/// holds a `tools` list is a toolset; each entry's `name` is a tool.
pub fn tools_of(reply: &str, toolsets: &[String]) -> Catalog {
    fn add(out: &mut Catalog, toolset: &str, tool: &Map<String, Value>) {
        let name = first_text(tool, &["name", "tool_name"]);
        if name.is_empty() {
            return;
        }
        let qualified = if toolset.is_empty() || name.starts_with(&format!("{toolset}.")) { name } else { format!("{toolset}.{name}") };
        let keys = arg_keys(tool);
        match out.iter_mut().find(|(q, _)| *q == qualified) {
            Some(row) => row.1 = keys,
            None => out.push((qualified, keys)),
        }
    }
    fn walk(value: &Value, toolset: &str, toolsets: &[String], out: &mut Catalog) {
        match value {
            Value::Object(map) => {
                let own = first_text(map, &["name", "toolset_name", "toolset"]);
                if let Some(Value::Array(tools)) = map.get("tools") {
                    let here = if toolsets.contains(&own) || DOTTED.is_match(&own) { own.as_str() } else { toolset };
                    tools.iter().filter_map(Value::as_object).for_each(|tool| add(out, here, tool));
                    return;
                }
                for (key, inner) in map {
                    let listed = toolsets.contains(key);
                    if let (true, Value::Array(tools)) = (listed, inner) {
                        tools.iter().filter_map(Value::as_object).for_each(|tool| add(out, key, tool));
                        continue;
                    }
                    walk(inner, if listed { key } else { toolset }, toolsets, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|inner| walk(inner, toolset, toolsets, out)),
            _ => {}
        }
    }
    let mut out = Catalog::new();
    let start = if toolsets.len() == 1 { toolsets[0].as_str() } else { "" };
    walk(&parse_reply(reply), start, toolsets, &mut out);
    out
}

/// `needs_toolset`: a `call_tool` that names no toolset (Ducky's own calls never do).
pub fn needs_toolset(args: &Value) -> bool {
    args.as_object().is_some_and(|o| split_call(o).0.is_empty())
}

/// `fill_toolset`: Ducky's own calls name the tool (and in `ducky_with` other tools of the same
/// toolset), never the toolset: the one live toolset that has them all goes in `toolset_name`.
/// None or several: it goes out without one, and Epic's "not found" names what there is.
pub fn fill_toolset(catalog: &Catalog, args: &Value) -> Value {
    let Some(object) = args.as_object() else { return args.clone() };
    let mut out = object.clone();
    out.shift_remove("ducky_with");
    let (toolset, tool) = split_call(&out);
    if !toolset.is_empty() || tool.is_empty() {
        return Value::Object(out);
    }
    let with = object.get("ducky_with").and_then(Value::as_array).cloned().unwrap_or_default();
    let want: Vec<String> = std::iter::once(fold(&tool)).chain(with.iter().map(|t| fold(&text(Some(t))))).collect();
    let mut sets: Vec<(String, Vec<String>)> = Vec::new();
    for (q, _) in catalog {
        let (name, leaf) = q.rsplit_once('.').unwrap_or(("", q));
        match sets.iter_mut().find(|(s, _)| s == name) {
            Some(row) => row.1.push(fold(leaf)),
            None => sets.push((name.to_string(), vec![fold(leaf)])),
        }
    }
    let hits: Vec<&String> = sets.iter().filter(|(_, have)| want.iter().all(|w| have.contains(w))).map(|(s, _)| s).collect();
    if let [only] = hits.as_slice() {
        out.insert("toolset_name".into(), Value::String((*only).clone()));
        out.insert("tool_name".into(), Value::String(tool));
    }
    Value::Object(out)
}

/// `read_catalog`'s describe calls: (tool, arguments, the toolsets its answer covers), from the
/// describe tool `tools/list` names and its argument shape. Empty when there is none.
pub fn describe_calls(meta_tools: &[Value], toolsets: &[String]) -> Vec<(String, Value, Vec<String>)> {
    let Some(describe) = meta_tools.iter().find(|t| text(t.get("name")).starts_with("describe_toolset")) else { return vec![] };
    if toolsets.is_empty() {
        return vec![];
    }
    let name = text(describe.get("name"));
    let props = describe["inputSchema"]["properties"].as_object().cloned().unwrap_or_default();
    let typed = |kind: &str| props.iter().find(|(_, v)| v["type"] == kind).map(|(k, _)| k.clone());
    let extra: Vec<(String, Value)> = props.iter().filter(|(k, v)| v["type"] == "boolean" && k.contains("schema")).map(|(k, _)| (k.clone(), json!(true))).collect();
    let with = |key: &str, value: Value| {
        let mut args = Map::new();
        args.insert(key.to_string(), value);
        args.extend(extra.iter().cloned());
        Value::Object(args)
    };
    match (typed("array"), typed("string")) {
        (Some(many), _) => vec![(name, with(&many, json!(toolsets)), toolsets.to_vec())],
        (None, Some(one)) => toolsets.iter().map(|t| (name.clone(), with(&one, json!(t)), vec![t.clone()])).collect(),
        (None, None) => vec![],
    }
}

/// `difflib.get_close_matches(word, names, n, cutoff)`.
fn close_matches(word: &str, names: &[String], n: usize, cutoff: f64) -> Vec<String> {
    let mut scored: Vec<(f64, &String)> = names.iter().map(|x| (ratio(x, word), x)).filter(|(s, _)| *s >= cutoff).collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1.cmp(a.1)));
    scored.into_iter().take(n).map(|(_, x)| x.clone()).collect()
}

fn leaf(q: &str) -> &str {
    q.rsplit_once('.').map_or(q, |(_, l)| l)
}

fn set_of(q: &str) -> &str {
    q.rsplit_once('.').map_or(q, |(s, _)| s)
}

/// `resolve`: (the call sent the way the live catalog has it, or None; the closest live names).
pub fn resolve(catalog: &Catalog, args: &Value) -> (Option<Value>, Vec<String>) {
    let Some(object) = args.as_object() else { return (None, vec![]) };
    let (toolset, tool) = split_call(object);
    let want = fold(&tool);
    let same: Vec<&String> = catalog.iter().map(|(q, _)| q).filter(|q| fold(leaf(q)) == want).collect();
    let here: Vec<&String> = same.iter().copied().filter(|q| fold(set_of(q)) == fold(&toolset)).collect();
    let pick = if here.len() == 1 { here } else if same.len() == 1 { same.clone() } else { vec![] };
    let Some(live) = pick.first().map(|q| q.to_string()) else {
        let names: Vec<String> = catalog.iter().map(|(q, _)| q.clone()).collect();
        let wanted = if toolset.is_empty() { tool.clone() } else { format!("{toolset}.{tool}") };
        let mut close: Vec<String> = same.iter().take(3).map(|q| q.to_string()).collect();
        if close.is_empty() {
            close = close_matches(&wanted, &names, 3, 0.4);
        }
        if close.is_empty() {
            let mut leaves: Vec<(String, String)> = Vec::new();
            for q in &names {
                match leaves.iter_mut().find(|(l, _)| l == leaf(q)) {
                    Some(row) => row.1 = q.clone(),
                    None => leaves.push((leaf(q).to_string(), q.clone())),
                }
            }
            let keys: Vec<String> = leaves.iter().map(|(l, _)| l.clone()).collect();
            close = close_matches(&tool, &keys, 3, 0.5).iter().filter_map(|l| leaves.iter().find(|(k, _)| k == l).map(|(_, q)| q.clone())).collect();
        }
        return (None, close);
    };
    let (live_set, live_tool) = (set_of(&live).to_string(), leaf(&live).to_string());
    let keys = catalog.iter().find(|(q, _)| *q == live).map(|(_, k)| k.clone()).unwrap_or_default();
    let mut arguments = object.get("arguments").map(as_object);
    if let (Some(Value::Object(given)), false) = (&arguments, keys.is_empty()) {
        let fix = |k: &String| keys.iter().rev().find(|live| fold(live) == fold(k)).cloned().unwrap_or_else(|| k.clone());
        arguments = Some(Value::Object(given.iter().map(|(k, v)| (fix(k), v.clone())).collect()));
    }
    let mut out = object.clone();
    out.insert("toolset_name".into(), Value::String(live_set));
    out.insert("tool_name".into(), Value::String(live_tool));
    if let Some(arguments) = arguments {
        out.insert("arguments".into(), arguments);
    }
    let out = Value::Object(out);
    if normalize_call(&out) == normalize_call(args) {
        return (None, vec![live]);
    }
    (Some(out), vec![live])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        vec![
            ("NewSet.Files.SearchText".into(), vec!["Pattern".into(), "DestinationPath".into()]),
            ("NewSet.Files.Copy".into(), vec!["SourcePath".into()]),
            ("Other.Devices.ListAssets".into(), vec![]),
        ]
    }

    #[test]
    fn reads_the_live_answers() {
        let listed = json!({"returnValue": json!({"toolsets": [{"name": "NewSet.Files", "description": "see Old.Thing"}, {"name": "Other.Devices"}]}).to_string()}).to_string();
        assert_eq!(toolset_names(&listed), vec!["NewSet.Files", "Other.Devices"]);
        // UEFN 44: text lines, a description that mentions other dotted names.
        let lines = "- Seq.ToolsLibrary: helpers via Python. See Other.Thing for more.\nA second line.\n- Edit.AppToolset: editor state.";
        assert_eq!(toolset_names(lines), vec!["Seq.ToolsLibrary", "Edit.AppToolset"]);
        let described = json!({"toolsets": [
            {"name": "NewSet.Files", "tools": [{"name": "SearchText", "inputSchema": {"properties": {"Pattern": {}, "DestinationPath": {}}}},
                                               {"name": "Copy", "inputSchema": {"properties": {"SourcePath": {}}}}]},
            {"name": "Other.Devices", "tools": [{"name": "Other.Devices.ListAssets", "inputSchema": {"properties": {}}}]}]}).to_string();
        assert_eq!(tools_of(&described, &["NewSet.Files".into(), "Other.Devices".into()]), catalog());
    }

    #[test]
    fn resolves_moved_tools_and_keys_and_names_the_closest() {
        let (fixed, close) = resolve(&catalog(), &json!({"toolset_name": "OldSet.Devices", "tool_name": "ListAssets", "arguments": "{}"}));
        assert_eq!(fixed, Some(json!({"toolset_name": "Other.Devices", "tool_name": "ListAssets", "arguments": {}})));
        assert_eq!(close, vec!["Other.Devices.ListAssets"]);
        let (fixed, _) = resolve(&catalog(), &json!({"tool_name": "NewSet.Files.search_text", "arguments": {"pattern": "x", "Extra": 1}}));
        assert_eq!(fixed.unwrap()["arguments"], json!({"Pattern": "x", "Extra": 1}));
        let (fixed, close) = resolve(&catalog(), &json!({"toolset_name": "NewSet.Files", "tool_name": "SearchTex"}));
        assert!(fixed.is_none());
        assert_eq!(close[0], "NewSet.Files.SearchText");
        assert_eq!(resolve(&catalog(), &json!({"toolset_name": "NewSet.Files", "tool_name": "Copy"})), (None, vec!["NewSet.Files.Copy".to_string()]));
    }

    #[test]
    fn fills_the_live_toolset_from_the_tool_and_its_siblings() {
        let filled = fill_toolset(&catalog(), &json!({"tool_name": "Copy", "ducky_with": ["SearchText"], "arguments": {}}));
        assert_eq!(filled, json!({"tool_name": "Copy", "arguments": {}, "toolset_name": "NewSet.Files"}));
        assert_eq!(fill_toolset(&catalog(), &json!({"tool_name": "Copy", "ducky_with": ["ListAssets"]})), json!({"tool_name": "Copy"}));
        assert!(!needs_toolset(&json!({"tool_name": "A.B.Copy"})));
        assert!(needs_toolset(&json!({"tool_name": "Copy"})));
    }

    #[test]
    fn describe_calls_follow_the_live_schema() {
        let many = json!([{"name": "describe_toolsets", "inputSchema": {"properties": {"toolset_names": {"type": "array"}, "include_schemas": {"type": "boolean"}}}}]);
        let sets = vec!["A.B".to_string(), "C.D".to_string()];
        assert_eq!(describe_calls(many.as_array().unwrap(), &sets), vec![("describe_toolsets".to_string(), json!({"toolset_names": ["A.B", "C.D"], "include_schemas": true}), sets.clone())]);
        let one = json!([{"name": "describe_toolset", "inputSchema": {"properties": {"toolset_name": {"type": "string"}}}}]);
        assert_eq!(describe_calls(one.as_array().unwrap(), &sets).len(), 2);
        assert!(describe_calls(&[], &sets).is_empty());
    }
}

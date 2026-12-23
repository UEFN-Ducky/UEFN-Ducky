//! Nested servers' tools on the agents' one MCP server (`backend/mcp_plugins/bridge_proxy.py`):
//! listed as `prefix__tool`, except on-demand servers (every one but Epic's and rows with
//! `on_demand: false`), whose tools stay findable with `ducky_get_tools` and callable with
//! `ducky_call_tool`. Listing them all sent every schema to every agent, and Codex refuses a
//! server whose `tools/list` passes 2048.
//!
//! `backend/mcp_plugins/session_owner.py` has no port: it keeps the Python SDK's task-bound
//! transport contexts in one task and runs a server's calls one at a time. [`super::nested`]
//! holds no such contexts and sends each call as its own request, so a hung call holds only
//! itself; queueing them again would add a wait Rust removed.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use super::nested::EPIC_MCP_SERVER_ID;
use super::registry;
use crate::store::Store;

/// `on_demand_server_ids`: the servers left out of `tools/list`.
pub fn on_demand_server_ids(servers: &Map<String, Value>) -> HashSet<String> {
    servers.iter().filter(|(sid, block)| block.is_object() && *sid != EPIC_MCP_SERVER_ID && block["on_demand"] != false).map(|(sid, _)| sid.clone()).collect()
}

/// `_listed_tools`: `tools` without those of on-demand servers.
pub fn listed_tools(tools: Vec<Value>, hidden: &HashSet<String>) -> Vec<Value> {
    if hidden.is_empty() {
        return tools;
    }
    tools.into_iter().filter(|t| !registry::parse_plugin_tool(t["name"].as_str().unwrap_or_default()).is_some_and(|(sid, _)| hidden.contains(&sid))).collect()
}

/// Past this many levels a schema is too deep for some clients: the `params` wrapper stands in.
const MAX_SCHEMA_DEPTH: usize = 24;

fn depth(node: &Value) -> usize {
    match node {
        Value::Object(map) => 1 + map.values().map(depth).max().unwrap_or(0),
        Value::Array(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// Claude's API refuses the whole request, every tool with it, when one tool's schema has
/// any of these at its top.
const REFUSED_AT_TOP: [&str; 6] = ["oneOf", "anyOf", "allOf", "$ref", "not", "enum"];

/// Every property name, at any depth, as Claude's API takes one (`^[a-zA-Z0-9_.-]{1,64}$`):
/// one other name fails the whole request too.
fn names_taken(node: &Value) -> bool {
    static NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[a-zA-Z0-9_.-]{1,64}$").expect("pattern"));
    match node {
        Value::Object(map) => {
            let own = map.get("properties").and_then(Value::as_object).is_none_or(|props| props.keys().all(|key| NAME.is_match(key)));
            own && map.values().all(names_taken)
        }
        Value::Array(items) => items.iter().all(names_taken),
        _ => true,
    }
}

/// The nested tool's own arguments as a client takes them: an object at the top (`type`
/// added when only `properties` say so). None when it isn't one, is too deep, or has what
/// Claude's API refuses ([`REFUSED_AT_TOP`], a property name [`names_taken`] refuses).
fn own_schema(schema: &Value) -> Option<Value> {
    let map = schema.as_object()?;
    if REFUSED_AT_TOP.iter().any(|key| map.contains_key(*key)) || !names_taken(schema) {
        return None;
    }
    let has_props = map.get("properties").is_some_and(Value::is_object);
    match map.get("type") {
        None if !has_props => return None,
        Some(kind) if kind != "object" => return None,
        _ => {}
    }
    if depth(schema) > MAX_SCHEMA_DEPTH {
        return None;
    }
    let mut out = map.clone();
    out.insert("type".into(), json!("object"));
    if !has_props {
        out.insert("properties".into(), json!({}));
    }
    Some(Value::Object(out))
}

/// A proxied tool's `tools/list` row: its nested description (else its name), annotations
/// and `_meta`, and the server's own arguments. A schema a client could refuse gets the
/// `(params, pretty)` input instead, so one odd tool never fails the whole list; a call
/// sent either way reaches the server flat (`dispatch::flat_args`).
pub fn proxy_row(tool: &Value) -> Value {
    let name = tool["name"].as_str().unwrap_or_default();
    let description = tool["description"].as_str().filter(|d| !d.is_empty()).unwrap_or(name).trim();
    let wrapper = json!({
        "properties": {
            "params": {"anyOf": [{"additionalProperties": true, "type": "object"}, {"type": "null"}], "default": null, "title": "Params"},
            "pretty": {"default": false, "title": "Pretty", "type": "boolean"},
        },
        "title": "_toolArguments",
        "type": "object",
    });
    let mut row = json!({
        "name": name,
        "description": if description.is_empty() { name } else { description },
        "inputSchema": own_schema(&tool["inputSchema"]).unwrap_or(wrapper),
    });
    for key in ["annotations", "_meta"] {
        if let Some(v) = tool.get(key).filter(|v| !v.is_null()) {
            row[key] = v.clone();
        }
    }
    row
}

/// `normalize_server_id`.
pub fn normalize_server_id(server_id: &str) -> Result<String, String> {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[a-z][a-z0-9_-]{0,63}$").expect("pattern"));
    let sid = server_id.trim().to_lowercase().replace(' ', "_");
    if RE.is_match(&sid) {
        Ok(sid)
    } else {
        Err(format!("Invalid server id: '{server_id}'"))
    }
}

/// `set_server_on_demand`: list this server's tools (false) or keep them on demand (true).
/// The save is the servers store's (`servers::save`): it refuses enabled HTTP servers
/// sharing a port.
pub async fn set_server_on_demand(store: &Store, server_id: &str, on_demand: bool) -> Value {
    let sid = match normalize_server_id(server_id) {
        Ok(sid) => sid,
        Err(e) => return json!({"ok": false, "error": e}),
    };
    let Ok(mut servers) = crate::store::misc::mcp_servers_get(store).await else { return json!({"ok": false, "error": format!("unknown MCP server: {sid}")}) };
    let Some(block) = servers.get_mut(&sid).and_then(Value::as_object_mut) else { return json!({"ok": false, "error": format!("unknown MCP server: {sid}")}) };
    if on_demand {
        block.remove("on_demand");
    } else {
        block.insert("on_demand".into(), json!(false));
    }
    if let Err(e) = super::servers::save(store, &servers).await {
        return json!({"ok": false, "error": e});
    }
    json!({"ok": true, "server_id": sid, "on_demand": on_demand})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epic_and_listed_rows_show_and_the_rest_wait_on_demand() {
        let servers: Map<String, Value> = serde_json::from_value(json!({"unreal-mcp": {}, "blender": {}, "unity": {"on_demand": false}, "odd": "x"})).unwrap();
        assert_eq!(on_demand_server_ids(&servers), HashSet::from(["blender".to_string()]));
        registry::rebuild(&[json!({"id": "blender"}), json!({"id": "unity"})]);
        let tools = vec![json!({"name": "blender__a"}), json!({"name": "unity__b"}), json!({"name": "ping"})];
        let names: Vec<Value> = listed_tools(tools, &on_demand_server_ids(&servers)).into_iter().map(|t| t["name"].clone()).collect();
        assert_eq!(names, [json!("unity__b"), json!("ping")]);
        assert_eq!(proxy_row(&json!({"name": "unity__b", "description": " "}))["description"], "unity__b");
        assert_eq!(normalize_server_id(" My Server "), Ok("my_server".into()));
        assert!(normalize_server_id("1x").is_err());
    }

    #[test]
    fn a_nested_tool_is_listed_with_its_own_arguments() {
        let tool = json!({"name": "site__report", "description": "A report.", "inputSchema": {
            "type": "object", "required": ["days"], "properties": {"days": {"type": "integer", "title": "Days"}, "site": {"type": "string"}},
        }});
        let listed = super::super::plugin_gate::listed(vec![proxy_row(&tool)], &HashSet::new(), false);
        let schema = &listed["tools"][0]["inputSchema"];
        assert_eq!(schema, &json!({"type": "object", "required": ["days"], "properties": {"days": {"type": "integer"}, "site": {"type": "string"}}}));
        assert!(schema["properties"].get("params").is_none(), "no params wrapper: {schema}");
        // Only properties: still an object.
        let bare = proxy_row(&json!({"name": "s__a", "inputSchema": {"properties": {"x": {"type": "string"}}}}));
        assert_eq!(bare["inputSchema"]["type"], "object");
    }

    #[test]
    fn a_schema_a_client_could_refuse_falls_back_to_params() {
        let wrapped = |schema: Value| proxy_row(&json!({"name": "s__a", "inputSchema": schema}))["inputSchema"]["properties"].get("params").is_some();
        assert!(wrapped(Value::Null), "none at all");
        assert!(wrapped(json!({"type": "string"})), "not an object");
        assert!(wrapped(json!({})), "neither type nor properties");
        let mut deep = json!({"type": "string"});
        for _ in 0..MAX_SCHEMA_DEPTH {
            deep = json!({"type": "object", "properties": {"x": deep}});
        }
        assert!(wrapped(deep), "too deep");
        assert!(!wrapped(json!({"type": "object"})), "no arguments at all is fine");
    }

    #[test]
    fn each_schema_form_claudes_api_refuses_falls_back_to_params() {
        let wrapped = |schema: Value| proxy_row(&json!({"name": "s__a", "inputSchema": schema}))["inputSchema"]["properties"].get("params").is_some();
        let props = json!({"x": {"type": "string"}});
        for key in REFUSED_AT_TOP {
            let mut schema = json!({"type": "object", "properties": props.clone()});
            schema[key] = json!([{"type": "object"}]);
            assert!(wrapped(schema), "{key} at the top");
        }
        assert!(wrapped(json!({"type": "object", "properties": {"my arg": {"type": "string"}}})), "a space in a name");
        let mut long = json!({"type": "object", "properties": {}});
        long["properties"]["x".repeat(65)] = json!({"type": "string"});
        assert!(wrapped(long), "a name past 64");
        assert!(wrapped(json!({"type": "object", "properties": {"": {"type": "string"}}})), "an empty name");
        let nested = json!({"type": "object", "properties": {"opts": {"type": "object", "properties": {"día": {"type": "string"}}}}});
        assert!(wrapped(nested), "a refused name deeper down");
        let in_items = json!({"type": "object", "properties": {"rows": {"type": "array", "items": {"type": "object", "properties": {"a/b": {}}}}}});
        assert!(wrapped(in_items), "a refused name inside an array's items");
        // Below the top these are ordinary schema words, and dots and dashes are fine names.
        let fine = json!({"type": "object", "properties": {"mode.kind": {"enum": ["a", "b"]}, "max-depth": {"anyOf": [{"type": "integer"}, {"type": "null"}]}}});
        assert!(!wrapped(fine), "kept as its own");
    }
}

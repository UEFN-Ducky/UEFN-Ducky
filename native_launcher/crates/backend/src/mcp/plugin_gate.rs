//! The `tools/list` an agent gets (`bridge/plugin_gate.py`'s `lean_tool_list` and
//! `lean_schema`, `shared_mcp._listed`): Ducky's own tools, the listener commands and the
//! nested servers that are not on demand, never a Store plugin's own tools, each schema
//! without FastMCP's noise, and a revision over the rows.
//!
//! Python's ListTools/CallTool wrappers have no port: they waited up to 45 s for the
//! plugins to load and cleared FastMCP's tool cache. The sidecars list what they have when
//! asked, and the call gates are `gates::before` / `after`.

use std::collections::HashSet;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::agent::cli::shared::{mark_always_load, CORE_TOOLS};

/// `tools.support.plugin_gate.HOST_DISK_TOOLS`: Store plugin tools listed all the same.
pub const HOST_DISK_TOOLS: &[&str] = &[
    "workspace_list_verse_errors", "workspace_open_verse_file", "workspace_compile_verse", "workspace_push_verse_changes", "skill_read_subskill",
    "skill_search", "uefn_skill", "search_verse_digest", "get_verse_api", "list_verse_digests", "list_verse_types", "list_verse_devices",
    "list_verse_modules",
    // Project memory: every agent is told to save what it learns, so a coding agent's own
    // tool list must carry them (they are the `uefn` plugin's tools).
    "project_memory_list", "project_memory_get", "project_memory_save", "project_memory_append", "project_memory_delete",
    "ducky_memory_overview",
];
/// Arguments the server fills in itself.
const HIDDEN_ARGS: &[&str] = &["pretty"];

/// `lean_schema`: drops `title` labels, `additionalProperties: true`, `default: null`, the
/// `pretty` argument and the `null` branch of an optional argument's `anyOf`.
pub fn lean_schema(node: &Value, optional: bool) -> Value {
    let map = match node {
        Value::Array(items) => return Value::Array(items.iter().map(|i| lean_schema(i, false)).collect()),
        Value::Object(map) => map,
        other => return other.clone(),
    };
    let required: HashSet<&str> = map.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
    let mut out = Map::new();
    for (key, value) in map {
        match (key.as_str(), value) {
            ("title", Value::String(_)) | ("additionalProperties", Value::Bool(true)) | ("default", Value::Null) => {}
            ("properties", Value::Object(props)) => {
                let kept = props.iter().filter(|(n, _)| !HIDDEN_ARGS.contains(&n.as_str())).map(|(n, p)| (n.clone(), lean_schema(p, !required.contains(n.as_str()))));
                out.insert(key.clone(), Value::Object(kept.collect()));
            }
            ("required", Value::Array(names)) => {
                let kept: Vec<Value> = names.iter().filter(|n| !n.as_str().is_some_and(|n| HIDDEN_ARGS.contains(&n))).cloned().collect();
                if !kept.is_empty() {
                    out.insert(key.clone(), Value::Array(kept));
                }
            }
            _ => {
                out.insert(key.clone(), lean_schema(value, false));
            }
        }
    }
    if let Some(Value::Array(any_of)) = out.get("anyOf").filter(|_| optional) {
        let branches: Vec<Value> = any_of.iter().filter(|b| **b != json!({"type": "null"})).cloned().collect();
        if let [Value::Object(only)] = branches.as_slice() {
            let mut merged = only.clone();
            merged.extend(out.into_iter().filter(|(k, _)| k != "anyOf"));
            return Value::Object(merged);
        }
        if !branches.is_empty() && branches.len() < any_of.len() {
            out.insert("anyOf".into(), Value::Array(branches));
        }
    }
    Value::Object(out)
}

/// `lean_tool_list`: every tool but a Store plugin's own (`plugin_tools`), the host-disk
/// ones kept. ponytail: off Windows Python also drops UEFN-only tools when no UEFN can run
/// (`editor_presence.route`); that check has no port, so they stay listed.
pub fn lean_tool_list(tools: Vec<Value>, plugin_tools: &HashSet<String>) -> Vec<Value> {
    tools.into_iter().filter(|t| t["name"].as_str().is_none_or(|n| !plugin_tools.contains(n) || HOST_DISK_TOOLS.contains(&n))).collect()
}

/// `_catalog_revision`: `json.dumps(rows by name, sort_keys=True, separators=(",", ":"))`, hashed.
pub fn catalog_revision(rows: &[Value]) -> String {
    let mut rows = rows.to_vec();
    rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    let mut text = String::new();
    for ch in crate::store::pyjson::sorted(&Value::Array(rows)).to_string().chars() {
        if ch.is_ascii() && ch != '\u{7f}' {
            text.push(ch);
        } else {
            text.extend(ch.encode_utf16(&mut [0; 2]).iter().map(|unit| format!("\\u{unit:04x}")));
        }
    }
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// `_listed` over registered rows: the lean list, strict mode's audited tools only, each
/// schema lean, as the `tools/list` result.
pub fn listed(tools: Vec<Value>, plugin_tools: &HashSet<String>, strict: bool) -> Value {
    let mut rows: Vec<Value> = lean_tool_list(tools, plugin_tools)
        .into_iter()
        .filter(|t| !strict || super::gates::SAFE_TOOLS.contains(&t["name"].as_str().unwrap_or_default()))
        .collect();
    for row in &mut rows {
        let schema = row.get("inputSchema").cloned().unwrap_or(json!({"type": "object"}));
        row["inputSchema"] = lean_schema(&schema, false);
    }
    let revision = catalog_revision(&rows);
    json!({"tools": rows, "_meta": {"revision": revision}})
}

/// What the tool server registers, in its order: every built-in tool (the core ones marked
/// always-load), the Store plugins' host-disk tools, the nested servers' tools that are not
/// on demand, then each listener command no tool covers. Nothing here waits on UEFN: the
/// listener commands are the last kept manifest.
pub fn registered(plugin_rows: Vec<Value>, nested_rows: Vec<Value>, servers: &Map<String, Value>, manifest: &[Value]) -> Vec<Value> {
    let mut tools: Vec<Value> = crate::tools::offered();
    mark_always_load(&mut tools, CORE_TOOLS);
    let mut seen: HashSet<String> = tools.iter().filter_map(|t| t["name"].as_str().map(String::from)).collect();
    for row in plugin_rows.into_iter().chain(super::bridge_proxy::listed_tools(nested_rows, &super::bridge_proxy::on_demand_server_ids(servers)).iter().map(super::bridge_proxy::proxy_row)) {
        if let Some(name) = row["name"].as_str().map(String::from) {
            if seen.insert(name) {
                tools.push(row);
            }
        }
    }
    tools.extend(crate::bridge::dynamic_tools::listings(manifest, &seen));
    tools
}

/// The app's `tools/list`: [`registered`] from the sidecars, the stored nested servers'
/// last lists and the kept listener manifest, then [`listed`].
pub async fn tools_list(api: &crate::api::Api) -> Value {
    let (plugin_rows, plugin_tools) = match crate::plugins::pool() {
        Some(pool) => {
            let rows = pool.list_tools().await;
            let names = rows.iter().filter_map(|r| r["name"].as_str().map(String::from)).collect();
            (rows, names)
        }
        None => (Vec::new(), HashSet::new()),
    };
    let servers = match api.repos.store().await {
        Ok(store) => crate::store::misc::mcp_servers_get(store).await.unwrap_or_default(),
        Err(_) => Default::default(),
    };
    let manifest = crate::bridge::dynamic_tools::kept_manifest().await.unwrap_or_default();
    let strict = crate::api::settings::load(api).await.is_ok_and(|s| crate::store::pyjson::truthy(s.get("ai_ignore_strict")));
    let tools = registered(plugin_rows, super::dispatch::nested_rows().await, &servers, &manifest);
    listed(tools, &plugin_tools, strict)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_optional_argument_loses_its_null_branch_and_pretty_goes() {
        let schema = json!({"title": "xArguments", "type": "object", "required": ["pretty", "a"], "properties": {
            "a": {"title": "A", "type": "string"}, "pretty": {"type": "boolean"},
            "b": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null, "title": "B"},
        }});
        assert_eq!(lean_schema(&schema, false), json!({"type": "object", "required": ["a"], "properties": {"a": {"type": "string"}, "b": {"type": "string"}}}));
    }

    #[test]
    fn plugin_tools_hide_but_host_disk_ones_stay() {
        let plugins: HashSet<String> = ["paint".to_string(), "skill_search".to_string()].into();
        let kept = lean_tool_list(vec![json!({"name": "paint"}), json!({"name": "skill_search"}), json!({"name": "ping"})], &plugins);
        assert_eq!(kept, vec![json!({"name": "skill_search"}), json!({"name": "ping"})]);
    }
}

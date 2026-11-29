//! Nested-server tool names (`backend/mcp_plugins/registry.py`): `prefix__tool`, and which
//! server a prefix belongs to (rebuilt from the servers' manifests, [`rebuild`]).

use std::collections::{BTreeSet, HashMap};
use std::sync::{LazyLock, RwLock};

use serde_json::Value;

use crate::store::pyjson::pystr;

pub const PLUGIN_TOOL_SEP: &str = "__";

static PREFIX_TO_PLUGIN: LazyLock<RwLock<HashMap<String, String>>> = LazyLock::new(RwLock::default);

/// `str(x or "").strip()`.
fn field(value: &Value) -> String {
    match value {
        Value::Null | Value::Bool(false) => String::new(),
        Value::String(s) => s.trim().to_string(),
        Value::Number(n) if n.as_f64() == Some(0.0) => String::new(),
        other => pystr(other).trim().to_string(),
    }
}

/// A manifest's `tool_prefix`, else its `id`.
pub fn tool_prefix(manifest: &Value) -> String {
    let prefix = field(&manifest["tool_prefix"]);
    if prefix.is_empty() {
        field(&manifest["id"])
    } else {
        prefix
    }
}

pub fn register(manifest: &Value) {
    let (id, prefix) = (field(&manifest["id"]), tool_prefix(manifest));
    if !id.is_empty() && !prefix.is_empty() {
        PREFIX_TO_PLUGIN.write().unwrap_or_else(|e| e.into_inner()).insert(prefix, id);
    }
}

pub fn clear() {
    PREFIX_TO_PLUGIN.write().unwrap_or_else(|e| e.into_inner()).clear();
}

/// `rebuild_plugin_prefix_cache`.
pub fn rebuild(manifests: &[Value]) {
    clear();
    manifests.iter().for_each(register);
}

pub fn namespace_tool_name(manifest: &Value, tool: &str) -> String {
    let prefix = tool_prefix(manifest);
    if prefix.is_empty() || tool.starts_with(&format!("{prefix}{PLUGIN_TOOL_SEP}")) {
        return tool.to_string();
    }
    format!("{prefix}{PLUGIN_TOOL_SEP}{tool}")
}

pub fn is_plugin_tool(name: &str) -> bool {
    name.split_once(PLUGIN_TOOL_SEP).is_some_and(|(prefix, _)| PREFIX_TO_PLUGIN.read().unwrap_or_else(|e| e.into_inner()).contains_key(prefix))
}

/// `(server id, its own tool name)` of a `prefix__tool` whose prefix is known.
pub fn parse_plugin_tool(name: &str) -> Option<(String, String)> {
    let (prefix, original) = name.split_once(PLUGIN_TOOL_SEP)?;
    let id = PREFIX_TO_PLUGIN.read().unwrap_or_else(|e| e.into_inner()).get(prefix).cloned()?;
    (!original.is_empty()).then(|| (id, original.to_string()))
}

/// `plugin_intent_pattern`: the manifest's `intents` as whole words, any case.
pub fn intent_pattern(manifest: &Value) -> Option<regex::Regex> {
    let parts: Vec<String> = manifest["intents"].as_array()?.iter().map(field).filter(|i| !i.is_empty()).map(|i| regex::escape(&i)).collect();
    if parts.is_empty() {
        return None;
    }
    regex::Regex::new(&format!(r"(?i)\b({})\b", parts.join("|"))).ok()
}

fn names(manifest: &Value, key: &str) -> impl Iterator<Item = String> {
    manifest[key].as_array().cloned().unwrap_or_default().into_iter().map(|item| field(&item)).filter(|n| !n.is_empty())
}

pub fn destructive_tools(manifest: &Value) -> BTreeSet<String> {
    names(manifest, "destructive_tools").map(|n| namespace_tool_name(manifest, &n)).collect()
}

/// `plugin_plan_tools`: bare or already namespaced names.
pub fn plan_tools(manifest: &Value) -> BTreeSet<String> {
    names(manifest, "plan_tools").map(|n| if n.contains(PLUGIN_TOOL_SEP) { n } else { namespace_tool_name(manifest, &n) }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn names_are_namespaced_once_and_parsed_by_known_prefix() {
        let m = json!({"id": "blender", "tool_prefix": "bl", "destructive_tools": ["wipe", "bl__nuke", ""], "plan_tools": ["x__y", "plan"], "intents": ["mesh", "3d"]});
        assert_eq!(namespace_tool_name(&m, "go"), "bl__go");
        assert_eq!(namespace_tool_name(&m, "bl__go"), "bl__go");
        assert_eq!(destructive_tools(&m), BTreeSet::from(["bl__wipe".into(), "bl__nuke".into()]));
        assert_eq!(plan_tools(&m), BTreeSet::from(["x__y".into(), "bl__plan".into()]));
        assert!(intent_pattern(&m).unwrap().is_match("make a MESH"));
        rebuild(&[m]);
        assert_eq!(parse_plugin_tool("bl__a__b"), Some(("blender".into(), "a__b".into())));
        assert_eq!(parse_plugin_tool("bl__"), None);
        assert!(is_plugin_tool("bl__x") && !is_plugin_tool("blender__x"));
    }
}

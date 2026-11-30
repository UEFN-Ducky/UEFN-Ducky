//! A chat's tool groups (`chats/conversations.all_available_tool_ids` and
//! `_apply_disabled_tool_ids_to_conv`): the groups on now, and a chat's own lists of them
//! minus a deny-list (a profile's `disabled_tool_ids`).
//!
//! ponytail: the desktop (UEFN) plugins' tool rows live in the plugin sidecar; a caller with
//! none passes an empty list, and the chat then follows the Store (`uefn_plugins` null).

use serde_json::{json, Map, Value};

use crate::agent::turn::categories::{enabled_builtin_group_ids, is_builtin_group};
use crate::store::pyjson::pystr;

/// The groups on now, by kind.
#[derive(Debug, Default, Clone)]
pub struct ToolGroups {
    pub builtin: Vec<String>,
    pub mcp: Vec<String>,
    pub uefn: Vec<String>,
}

impl ToolGroups {
    /// `all_available_tool_ids`: built-in groups, then MCP plugins, then desktop plugins, once each.
    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for id in self.builtin.iter().chain(&self.mcp).chain(&self.uefn) {
            if !id.is_empty() && !ids.contains(id) {
                ids.push(id.clone());
            }
        }
        ids
    }
}

/// The groups on now: the built-in ones the setting `disabled_builtin_toolsets` leaves on,
/// the enabled MCP servers, and the desktop plugins' rows given (`uefn_agent_tool_rows`).
pub async fn available(uefn_rows: &[Value]) -> ToolGroups {
    let repos = &crate::tools::core::REPOS;
    let disabled: Vec<String> = match repos.settings().await {
        Ok(settings) => settings.load_fields().await.ok().and_then(|f| f.get("disabled_builtin_toolsets").and_then(Value::as_array).map(|a| a.iter().map(pystr).collect())).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    let mcp = match repos.store().await {
        Ok(store) => crate::mcp::servers::load(store).await.map(|servers| crate::mcp::servers::enabled_ids(&servers)).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    ToolGroups {
        builtin: enabled_builtin_group_ids(&disabled).into_iter().map(String::from).collect(),
        mcp,
        uefn: uefn_rows.iter().map(|r| pystr(&r["id"]).trim().to_string()).filter(|id| !id.is_empty()).collect(),
    }
}

/// `_apply_disabled_tool_ids_to_conv`: the chat's `builtin_toolsets`, `mcp_plugins` and
/// `uefn_plugins` become what is on minus `disabled_tool_ids`. With no desktop plugin denied,
/// `uefn_plugins` is null so a plugin enabled later shows up without rewriting the chat.
pub fn deny_tool_groups(conv: &mut Map<String, Value>, groups: &ToolGroups, disabled_tool_ids: &[String]) {
    let denied: Vec<&str> = disabled_tool_ids.iter().map(|d| d.trim()).filter(|d| !d.is_empty()).collect();
    let keep = |ids: &[String]| -> Vec<String> { ids.iter().filter(|id| !denied.contains(&id.as_str())).cloned().collect() };
    let builtin: Vec<String> = keep(&groups.builtin).into_iter().filter(|id| is_builtin_group(id)).collect();
    conv.insert("builtin_toolsets".into(), json!(builtin));
    conv.insert("mcp_plugins".into(), json!(keep(&groups.mcp)));
    let uefn_denied = groups.uefn.iter().any(|id| denied.contains(&id.as_str()));
    conv.insert("uefn_plugins".into(), if uefn_denied { json!(keep(&groups.uefn)) } else { Value::Null });
}

/// The turn's tool list as the chat's groups allow: Ducky's own tools only with its
/// built-in group, an MCP plugin's (`<prefix>__name`) only when that plugin is in
/// `mcp_plugins`. A chat without a field keeps that kind whole.
/// ponytail: the tool's prefix is taken as its plugin id; a server whose `tool_prefix`
/// differs from its id needs the manifest's prefix mapped here.
pub fn honour_tool_groups(conv: &Value, tools: &[Value]) -> Vec<Value> {
    let ids = |key: &str| conv.get(key).and_then(Value::as_array).map(|a| a.iter().map(pystr).collect::<Vec<String>>());
    let mut tools = match ids("builtin_toolsets") {
        Some(on) => crate::agent::turn::categories::filter_builtin_tools(tools, &on),
        None => tools.to_vec(),
    };
    if let Some(on) = ids("mcp_plugins") {
        tools.retain(|t| match t["name"].as_str().unwrap_or("").split_once("__") {
            Some((prefix, _)) => on.iter().any(|p| p == prefix),
            None => true,
        });
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups() -> ToolGroups {
        ToolGroups { builtin: vec!["builtin_ducky".into()], mcp: vec!["blender".into(), "unreal".into()], uefn: vec!["meshy".into()] }
    }

    #[test]
    fn a_deny_list_takes_its_groups_off_the_chat() {
        assert_eq!(groups().ids(), ["builtin_ducky", "blender", "unreal", "meshy"]);
        let mut conv = Map::new();
        deny_tool_groups(&mut conv, &groups(), &[" blender ".into()]);
        assert_eq!((&conv["builtin_toolsets"], &conv["mcp_plugins"], &conv["uefn_plugins"]), (&json!(["builtin_ducky"]), &json!(["unreal"]), &Value::Null));
        deny_tool_groups(&mut conv, &groups(), &["meshy".into(), "builtin_ducky".into()]);
        assert_eq!((&conv["builtin_toolsets"], &conv["mcp_plugins"], &conv["uefn_plugins"]), (&json!([]), &json!(["blender", "unreal"]), &json!([])));
    }

    #[test]
    fn the_turn_list_honours_the_chat_groups() {
        let tools = [json!({"name": "ducky_get_status"}), json!({"name": "ping"}), json!({"name": "blender__render"}), json!({"name": "unreal__call_tool"})];
        let names = |conv: Value| honour_tool_groups(&conv, &tools).iter().map(|t| pystr(&t["name"])).collect::<Vec<_>>();
        assert_eq!(names(json!({})).len(), 4);
        assert_eq!(names(json!({"builtin_toolsets": [], "mcp_plugins": ["unreal"]})), ["ping", "unreal__call_tool"]);
        assert_eq!(names(json!({"builtin_toolsets": ["builtin_ducky"], "mcp_plugins": null})).len(), 4);
    }
}

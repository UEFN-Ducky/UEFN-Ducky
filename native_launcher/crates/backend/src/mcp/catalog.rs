//! The MCP tool catalog (`frontend/ui_web/mcp_catalog.py`): the Settings tab's rows grouped
//! by category, the permissions editor's slim list, and the shared diagnostics report
//! `ducky_get_tools(diagnostics=true)` returns. Nothing here connects or calls a tool: the
//! report reads observations its caller hands in.
//!
//! `build_workflow_tool_catalog` and `build_server_catalog` stay with their Python callers:
//! they read the Python tool server's own tool manager.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::agent::turn::categories::{tool_category, CATEGORIES};
use crate::agent::turn::toolsets::{is_plan_safe_tool, mode_tool_block_reason, Catalog, CORE_TOOLS, DESTRUCTIVE_TOOLS, EXCLUDED_TOOLS};
use crate::store::pyjson::{pystr, truthy};

static IDENTITY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,128}$").expect("an identity pattern"));

/// `tools.HOST_ONLY_TOOLS`: tools that never talk to the UEFN editor listener.
const HOST_ONLY_TOOLS: &[&str] = &[
    "workspace_list_dir", "workspace_read_file", "workspace_write_file", "workspace_read_files", "workspace_file_outline", "view_image",
    "workspace_tree", "workspace_search", "workspace_find", "workspace_git", "workspace_edit_file", "workspace_multi_edit",
    "workspace_replace_lines", "workspace_move_file", "workspace_delete_file", "workspace_list_verse_errors", "workspace_open_verse_file",
    "workspace_compile_verse", "workspace_push_verse_changes", "code_list_errors", "code_detect_project", "code_open_file",
    "project_memory_list", "project_memory_get", "project_memory_save", "project_memory_append", "project_memory_delete",
    "ducky_memory_overview", "uefn_skill", "uefn_editor_python_hints", "skill_read_subskill", "skill_search", "list_verse_digests",
    "list_verse_types", "list_verse_devices", "list_verse_modules", "search_verse_digest", "get_verse_api", "ducky_get_status",
    "ducky_get_local_project", "ducky_list_projects", "ducky_set_project", "ducky_launch_uefn", "ducky_get_errors", "ducky_list_chats",
    "ducky_list_archive", "ducky_read_chat", "ducky_create_chat", "ducky_create_folder", "ducky_group_create", "ducky_group_invite",
    "ducky_set_muted", "ducky_group_stop", "ducky_group_members", "ducky_group_set_leader", "ducky_group_add_member", "ducky_rename_chat",
    "ducky_move_chat", "ducky_send_chat_message", "ducky_list_duckies", "ducky_spawn_chat", "ducky_recycle_member", "ducky_recycle_subagent",
    "ducky_fresh_session", "ducky_compact_session", "ducky_agent_list", "ducky_agent_send", "ducky_agent_inbox", "ducky_agent_transcript", "ducky_agent_stop",
    "ducky_append_chat_message", "ducky_get_chat_context", "ducky_reset_chat_context", "ducky_restore_chat_context", "ducky_terminal_open",
    "ducky_terminal_run", "ducky_terminal_read_output", "ducky_terminal_list", "ducky_terminal_close", "ducky_read_tool_spill", "web_search",
    "web_fetch", "web_video", "web_github", "sandbox_open", "sandbox_fetch", "sandbox_clone", "sandbox_worktree", "sandbox_setup",
    "sandbox_run", "sandbox_output", "sandbox_launch", "sandbox_look", "sandbox_http", "sandbox_mcp", "sandbox_stop", "sandbox_clear",
    "ducky_health", "ducky_self_care", "ducky_generate_image",
];

/// `is_host_only_tool`: the tool does not use the UEFN editor listener.
pub fn is_host_only_tool(name: &str) -> bool {
    HOST_ONLY_TOOLS.contains(&name) || ["ducky_", "workspace_", "project_memory_", "blender_"].iter().any(|p| name.starts_with(p))
}

/// `_schema_parameters`: a tool's arguments, the required ones first, then by name.
pub fn schema_parameters(schema: &Value) -> Vec<Value> {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else { return Vec::new() };
    let required: BTreeSet<&str> = schema["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let mut params: Vec<Value> = props
        .iter()
        .filter(|(_, spec)| spec.is_object())
        .map(|(key, spec)| {
            let given = |k: &str| spec.get(k).filter(|v| truthy(v)).map(pystr);
            json!({
                "name": key,
                "type": given("type").unwrap_or_else(|| "any".into()),
                "description": given("description").unwrap_or_default().trim(),
                "required": required.contains(key.as_str()),
                "default": spec.get("default").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    params.sort_by(|a, b| (a["required"] != true, a["name"].as_str()).cmp(&(b["required"] != true, b["name"].as_str())));
    params
}

/// `_diagnostic_identity`: a canonical id as is; anything else (a URL, a path) as its hash.
pub fn diagnostic_identity(value: &str) -> String {
    if IDENTITY.is_match(value) {
        return value.to_string();
    }
    let hex: String = Sha256::digest(value.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    format!("redacted-{}", &hex[..12])
}

/// `_diagnostic_observations`: what the process has cached; nothing is probed for it.
#[derive(Default)]
pub struct Observed {
    pub servers: Vec<Value>,
    /// Server id → its last tool list (rows with `name`).
    pub inventories: HashMap<String, Vec<Value>>,
    pub failures: BTreeSet<String>,
    pub http_failures: BTreeSet<String>,
    pub connected: BTreeSet<String>,
    pub complete: bool,
}

fn guidance(status: &str) -> &'static str {
    match status {
        "missing" => "Check the server ID and configured MCP servers before adding anything.",
        "disabled" => "Enable this server in MCP settings only if you intend to use it.",
        "offline" => "Review connection settings, then retry once after the server recovers. Cached tools are not proof of readiness.",
        "connected" => "An initialized local session owner is active. This is not a live health test or proof of model exposure.",
        _ => "No runtime readiness evidence here. Use the existing connection test when appropriate; do not retry in a loop.",
    }
}

/// `build_mcp_diagnostics` over given observations (None = they could not be read). `mode`
/// is already valid.
pub fn diagnostics_report(observed: Option<Observed>, server_id: &str, mode: &str) -> Value {
    let observation_error = observed.is_none();
    let observed = observed.unwrap_or_default();
    let sid = server_id.trim();
    let mut servers: Vec<Value> = observed.servers.iter().filter(|r| sid.is_empty() || r["id"] == sid).cloned().collect();
    if !sid.is_empty() && servers.is_empty() {
        servers.push(json!({"id": sid, "enabled": null, "absent": true}));
    }
    let mut rows = Vec::new();
    for server in &servers {
        let identity = pystr(&server["id"]);
        let disabled = server["enabled"] == false;
        let (failed, http_failed, connected) = (observed.failures.contains(&identity), observed.http_failures.contains(&identity), observed.connected.contains(&identity));
        let status = if server["absent"] == true && observed.complete {
            "missing"
        } else if disabled {
            "disabled"
        } else if failed || http_failed {
            "offline"
        } else if connected {
            "connected"
        } else {
            "unknown"
        };
        let tools = observed.inventories.get(&identity);
        let by_name: BTreeMap<String, Value> = tools.into_iter().flatten().map(|t| (pystr(&t["name"]), t.clone())).collect();
        let catalog: Catalog = by_name.clone().into_iter().collect();
        let (mut blocked, mut excluded, mut tool_rows) = (0, 0, Vec::new());
        for name in by_name.keys() {
            let reason = mode_tool_block_reason(mode, name, &json!({}), &catalog, true);
            let filtered = EXCLUDED_TOOLS.contains(&name.as_str()) || disabled;
            blocked += usize::from(!reason.is_empty());
            excluded += usize::from(filtered);
            let status = if filtered { "unexposed" } else if reason.is_empty() { "unknown" } else { "policy-blocked" };
            tool_rows.push(json!({"name": diagnostic_identity(name), "status": status, "mode_reason": reason}));
        }
        let seen = |n: usize| if tools.is_some() { json!(n) } else { Value::Null };
        let recent = if http_failed {
            "http_connection_failed"
        } else if failed {
            "inventory_refresh_failed"
        } else {
            "unobserved"
        };
        let truncated = tool_rows.len() > 50;
        tool_rows.truncate(50);
        rows.push(json!({
            "server_id": diagnostic_identity(&identity), "enabled": server.get("enabled").cloned().unwrap_or(Value::Null), "status": status,
            "stages": {"started": null, "connected": if connected { json!(true) } else { Value::Null }, "model_exposed": null},
            "counts": {"catalog": seen(by_name.len()), "policy_blocked": seen(blocked), "unexposed_by_filter": seen(excluded)},
            "recent_error": recent, "guidance": guidance(status), "tools": tool_rows, "tools_truncated": truncated,
        }));
    }
    let catalog_tools = (!rows.is_empty() && rows.iter().all(|r| !r["counts"]["catalog"].is_null())).then(|| rows.iter().filter_map(|r| r["counts"]["catalog"].as_u64()).sum::<u64>());
    let connected_servers = (!rows.is_empty() && rows.iter().all(|r| r["stages"]["connected"] == true)).then_some(rows.len());
    json!({
        "correlation_id": crate::api::uuid4().replace('-', ""), "mode": mode, "servers": rows,
        "stage_counts": {"catalog_tools": catalog_tools, "started_servers": null, "connected_servers": connected_servers, "model_exposed_tools": null},
        "observation_error": if observation_error { json!("observation_unavailable") } else { Value::Null },
        "scope": "Process-local cached observations; no connections were attempted. Error age is unobserved.",
        "stage_note": "Unobserved stages stay unknown. Connected means an initialized local session owner is active, not a live health test. Catalog presence and policy eligibility do not prove runtime exposure. Unexposed means excluded by the local configuration/filter only.",
        "policy_guidance": "Use verified read tools in Ask/Plan. Request Agent mode for approved mutations; do not bypass a mode block.",
    })
}

/// What the catalog knows of the plugins: their plan and destructive tools, and each desktop
/// plugin's label with its tool names (`uefn_agent_tool_rows` + `uefn_plugin_tool_group_rows`).
#[derive(Default)]
pub struct Plugins {
    pub plan: BTreeSet<String>,
    pub destructive: BTreeSet<String>,
    pub groups: Vec<Value>,
}

/// `str(x or "")`: a Python-truthy value as text, else empty.
fn or_empty(value: &Value) -> String {
    if truthy(value) {
        pystr(value)
    } else {
        String::new()
    }
}

/// `_catalog_from_tools`' owner label: the label, else the id.
fn group_label(row: &Value) -> String {
    let id = or_empty(&row["id"]).trim().to_string();
    let label = if truthy(&row["label"]) { pystr(&row["label"]).trim().to_string() } else { id.clone() };
    if label.is_empty() {
        id
    } else {
        label
    }
}

fn desktop_category(label: &str) -> (String, String) {
    (format!("uefn_plugin_{}", label.to_lowercase().replace(' ', "_")), format!("Desktop plugin: {label}"))
}

/// `_catalog_from_tools` over one page: `page` = `search_tool_catalog`'s answer (its
/// `matches` are the discovery rows, in order), `tools` = the tools by name.
pub fn catalog_from_tools(page: &Value, tools: &Map<String, Value>, plugins: &Plugins) -> Value {
    let mut owner: HashMap<String, String> = HashMap::new();
    for row in &plugins.groups {
        let label = group_label(row);
        for name in row["tool_names"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim).filter(|n| !n.is_empty()) {
            owner.insert(name.to_string(), label.clone());
        }
    }
    let mut categories: Vec<(String, Value)> = Vec::new();
    let mut rows = Vec::new();
    for meta in page["matches"].as_array().into_iter().flatten() {
        let name = pystr(&meta["name"]);
        let Some(tool) = tools.get(&name) else { continue };
        let plugin = crate::mcp::registry::is_plugin_tool(&name);
        let (cat_id, cat_label) = if plugin {
            let prefix = name.split("__").next().unwrap_or_default();
            (format!("plugin_{prefix}"), format!("MCP plugin: {prefix}"))
        } else if let Some(label) = owner.get(&name) {
            desktop_category(label)
        } else {
            let (id, label) = tool_category(&name).unwrap_or(("other", "Other MCP tools"));
            (id.to_string(), label.to_string())
        };
        let schema = tool.get("inputSchema").filter(|s| truthy(s)).cloned().unwrap_or(json!({"type": "object", "properties": {}}));
        let description = tool.get("description").filter(|d| truthy(d)).map(pystr).unwrap_or_else(|| name.clone());
        let excluded = EXCLUDED_TOOLS.contains(&name.as_str());
        let mut row = meta.clone();
        let fields = json!({
            "name": name, "description": description.trim(), "category_id": cat_id, "category_label": cat_label,
            "in_agent": CORE_TOOLS.contains(&name.as_str()) && !excluded,
            "in_plan": is_plan_safe_tool(&name, &plugins.plan, &plugins.destructive),
            "agent_excluded": excluded,
            "destructive": DESTRUCTIVE_TOOLS.contains(&name.as_str()) || plugins.destructive.contains(&name),
            "host_only": is_host_only_tool(&name), "is_plugin": plugin, "parameters": schema_parameters(&schema),
        });
        if let (Value::Object(row), Value::Object(fields)) = (&mut row, fields) {
            row.extend(fields);
        }
        match categories.iter_mut().find(|(id, _)| *id == cat_id) {
            Some((_, bucket)) => bucket["tools"].as_array_mut().expect("a bucket's tools").push(row.clone()),
            None => categories.push((cat_id.clone(), json!({"id": cat_id, "label": cat_label, "tools": [row.clone()]}))),
        }
        rows.push(row);
    }
    // Fixed categories in their order, then other, then desktop then MCP plugins by label.
    // ponytail: every category id is one of these four kinds, so Python's last "the rest" pass finds nothing.
    let take = |want: &dyn Fn(&str) -> bool| {
        let mut picked: Vec<Value> = categories.iter().filter(|(id, _)| want(id)).map(|(_, b)| b.clone()).collect();
        picked.sort_by(|a, b| a["label"].as_str().cmp(&b["label"].as_str()));
        picked
    };
    let fixed = CATEGORIES.iter().map(|(id, ..)| *id).chain(["other"]);
    let mut ordered: Vec<Value> = fixed.filter_map(|id| categories.iter().find(|(c, _)| c == id).map(|(_, b)| b.clone())).collect();
    ordered.extend(take(&|id| id.starts_with("uefn_plugin_")));
    ordered.extend(take(&|id| id.starts_with("plugin_")));
    let count = |key: &str| rows.iter().filter(|r| r[key] == true).count();
    json!({
        "total": page["total"], "count": rows.len(), "offset": page["offset"], "next_offset": page["next_offset"], "revision": page["revision"],
        "agent_tools": count("in_agent"), "plan_tools": count("in_plan"), "categories": ordered, "tools": rows,
    })
}

/// `build_caps_catalog`'s shape: `_merge_installed_plugin_tools` (every installed desktop
/// plugin's tools, its toggle on or off), then names, descriptions and the destructive flag.
pub fn caps_catalog(full: &Value, installed: &[Value]) -> Value {
    let mut categories: Vec<Value> = full["categories"].as_array().cloned().unwrap_or_default().into_iter().filter(Value::is_object).collect();
    let mut have: BTreeSet<String> = full["tools"].as_array().into_iter().flatten().filter(|t| t.is_object()).map(|t| pystr(&t["name"])).collect();
    for row in installed {
        let label = if truthy(&row["label"]) { pystr(&row["label"]) } else { or_empty(&row["id"]) }.trim().to_string();
        if label.is_empty() {
            continue;
        }
        let (cat_id, cat_label) = desktop_category(&label);
        let at = match categories.iter().position(|c| pystr(&c["id"]) == cat_id) {
            Some(at) => at,
            None => {
                categories.push(json!({"id": cat_id, "label": cat_label, "tools": []}));
                categories.len() - 1
            }
        };
        for name in row["tool_names"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if name.trim().is_empty() || !have.insert(name.to_string()) {
                continue;
            }
            let item = json!({"name": name, "description": name, "destructive": DESTRUCTIVE_TOOLS.contains(&name)});
            let bucket = &mut categories[at];
            if !bucket["tools"].is_array() {
                bucket["tools"] = json!([]);
            }
            bucket["tools"].as_array_mut().expect("tools").push(item);
        }
    }
    let slim: Vec<Value> = categories
        .iter()
        .map(|cat| {
            let tools: Vec<Value> = cat["tools"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|t| t.is_object() && truthy(&t["name"]))
                .map(|t| json!({"name": pystr(&t["name"]), "description": or_empty(&t["description"]), "destructive": truthy(&t["destructive"])}))
                .collect();
            let id = or_empty(&cat["id"]);
            let label = if truthy(&cat["label"]) { pystr(&cat["label"]) } else { id.clone() };
            json!({"id": id, "label": label, "tools": tools})
        })
        .collect();
    json!({"categories": slim})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_sort_required_first_and_identities_hide_paths() {
        let schema = json!({"properties": {"b": {"type": "string"}, "a": {}, "z": {"description": " zz "}, "bad": 1}, "required": ["z"]});
        let names: Vec<Value> = schema_parameters(&schema).iter().map(|p| p["name"].clone()).collect();
        assert_eq!(names, vec![json!("z"), json!("a"), json!("b")]);
        assert_eq!(schema_parameters(&schema)[0]["description"], "zz");
        assert_eq!(diagnostic_identity("unreal-mcp"), "unreal-mcp");
        assert!(diagnostic_identity("http://x/y").starts_with("redacted-"));
    }

    #[test]
    fn an_unknown_server_is_missing_only_when_the_list_is_complete() {
        let out = diagnostics_report(Some(Observed { complete: true, ..Observed::default() }), "nope", "agent");
        assert_eq!(out["servers"][0]["status"], "missing");
        assert_eq!(diagnostics_report(None, "nope", "agent")["servers"][0]["status"], "unknown");
    }
}

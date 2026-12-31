//! Which tools a turn sends, and which ones Ask and Plan mode may run.
//!
//! The floor is CORE (Agent) or PLAN (Plan): every other tool goes through
//! `ducky_call_tool` after `ducky_get_tools`. The mode gate is a pure function
//! over the catalog snapshot (name → tool object with `inputSchema` and
//! `annotations`) and the call's actual arguments.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::store::pyjson::{dumps_ascii, pystr, truthy};

pub const EXCLUDED_TOOLS: &[&str] = &[
    "shutdown", "ducky_permission_prompt", "ai_scene_command", "ai_generate_python", "listener_command",
    "batch_commands", "bulk_wire_verse_device", "bulk_set_verse_editables", "bulk_set_device_settings",
    "setup_verse_device", "spawn_actor_batch", "set_verse_fields", "get_device_settings",
    "list_creative_devices", "set_device_settings", "wire_player_spawners",
];

pub const CORE_TOOLS: &[&str] = &[
    "ducky_get_status", "ducky_get_tools", "ducky_call_tool", "ducky_find", "skill_search", "ducky_ask_user",
    "ducky_rename_self", "web_search", "web_fetch", "workspace_list_dir", "workspace_read_file",
    "workspace_write_file", "workspace_list_verse_errors",
];

pub const PLAN_TOOLS: &[&str] = &[
    "ducky_get_status", "ducky_get_tools", "ducky_find", "ducky_call_tool", "ducky_find_tools", "skill_search",
    "ducky_ask_user", "ducky_rename_self", "web_search", "web_fetch", "web_video", "web_github",
    "ducky_create_plan", "ducky_update_plan", "ducky_get_plan", "ducky_plan_add_node", "ducky_plan_update_node",
    "ducky_plan_delete_node", "ducky_plan_move_node",
    "ping", "get_project_info", "get_level_info", "uefn_skill", "changeset_list", "changeset_contents",
    "changeset_export",
    "workspace_list_dir", "workspace_read_file", "workspace_list_verse_errors",
    "project_memory_list", "project_memory_get", "ducky_memory_overview",
    "search_verse_digest", "get_verse_api", "list_verse_digests", "list_verse_modules", "list_verse_types",
    "list_verse_devices",
    "inspect_verse_device", "list_verse_reference_types", "list_verse_property_hashes",
    "get_all_actors", "get_selected_actors", "get_actor_properties",
    "list_assets", "search_assets", "get_asset_info", "get_selected_assets", "does_asset_exist",
    "uefn_editor_python_hints",
    "device_graph_snapshot", "device_graph_audit", "tester_list_devices", "tester_list_tests", "session_status",
];

pub const DESTRUCTIVE_TOOLS: &[&str] = &[
    "shutdown", "fill_data_table_from_json", "fill_data_table_from_csv", "destroy_entity",
    "remove_skeleton_socket", "convert_actors_to_entities",
];

pub const ASK_READ_TOOLS: &[&str] = &[
    "workspace_read_file", "workspace_read_files", "workspace_list_dir", "workspace_tree", "workspace_search",
    "workspace_find", "workspace_file_outline", "view_image", "workspace_list_verse_errors",
    "workspace_editor_get_state", "web_search", "web_fetch", "web_video", "web_github", "sandbox_open",
    "sandbox_look", "sandbox_output", "sandbox_stack_logs", "sandbox_inventory", "sandbox_inspect_service",
    "sandbox_job_status", "sandbox_events", "sandbox_stats", "sandbox_image_search", "sandbox_image_report", "sandbox_revisions", "sandbox_connections", "ducky_health", "ducky_get_tools", "ducky_find_tools", "ducky_find",
    "ducky_get_plan", "ducky_list_plans", "ducky_get_plan_template", "ducky_list_plan_templates",
    "code_list_errors", "ducky_get_errors", "ducky_read_tool_spill", "ducky_get_status",
    "ducky_get_local_project", "ducky_list_projects", "ducky_list_chats", "ducky_list_archive",
    "ducky_read_chat", "ducky_terminal_list", "ducky_terminal_read_output", "ping", "get_project_info",
    "get_level_info", "get_viewport_camera", "get_all_actors", "get_selected_actors", "get_actor_properties",
    "list_actor_components", "list_assets", "search_assets", "get_asset_info", "get_selected_assets",
    "does_asset_exist", "get_log", "get_editor_log", "list_verse_digests", "list_verse_types",
    "list_verse_devices", "list_verse_modules", "search_verse_digest", "get_verse_api",
];

const OPAQUE_PARAMETERS: &[&str] = &["code", "script", "python", "command", "commands", "operation", "operations"];

pub const PLAN_BOOKKEEPING_TOOLS: &[&str] = &[
    "ducky_create_plan", "ducky_update_plan", "ducky_plan_add_node", "ducky_plan_update_node",
    "ducky_plan_delete_node", "ducky_plan_move_node", "ducky_ask_user", "ducky_rename_self",
];

const ALLOW_SUBSTRINGS: &[&str] = &[
    "_status", "_balance", "_capabilities", "_list_", "_search", "_get_", "_discover_", "_info", "_preview",
    "_categories", "_poll_", "_schema", "_overview", "_snapshot", "_audit", "_results", "_digest", "_bounds",
    "_distance", "_stats", "_state",
];

const ALLOW_PREFIXES: &[&str] = &[
    "list_", "get_", "search_", "read_", "inspect_", "find_", "does_", "measure_", "check_", "describe_",
    "validate_", "session_status",
];

const BLOCK_SUBSTRINGS: &[&str] = &[
    "_send_", "_create_", "_set_", "_delete_", "_remove_", "_install_", "_execute_", "_generate_", "_download_",
    "_download", "_import_", "_import", "_text_to_3d_preview", "_text_to_3d", "_text_to_image", "_image_to_3d",
    "_image_to_image", "_multi_image", "_update_", "_write_", "_ban_", "_kick_", "_timeout_", "_animate",
    "_remesh", "_retexture", "_convert", "_resize", "_connect", "_disconnect", "_clear_", "_scatter", "_sculpt",
    "_rename", "_duplicate", "_spawn", "_destroy", "_apply", "_fill_", "_patch_", "_wire_", "_save", "_compile",
    "_push_", "_run_", "_simulate", "_play_", "_stop_", "_add_", "_assign_", "_control_", "_layout_",
    "_recompile", "_retarget", "_map_", "_snap_", "_align_", "_distribute_", "_terrain_generate",
    "_landscape_create", "_landscape_sculpt", "_pcg_generate", "_select_", "_focus_", "_attach_", "_open_",
    "_export_", "_fixup_", "_navigate", "_command", "_batch", "_cache_clear", "_vim_set", "_vim_command",
];

const BLOCK_PREFIXES: &[&str] = &[
    "create_", "set_", "delete_", "remove_", "spawn_", "send_", "write_", "install_", "update_", "duplicate_",
    "rename_", "import_", "export_", "fill_", "wire_", "patch_", "save_", "play_", "stop_", "run_", "simulate_",
    "control_", "assign_", "connect_", "disconnect_", "clear_", "add_", "align_", "snap_", "distribute_",
    "retarget_", "auto_map_", "convert_", "instantiate_", "destroy_", "select_", "focus_", "attach_", "open_",
    "navigate", "exec_", "ai_generate_", "translate_ui_batch", "translate_ui_cache_clear",
    "workspace_editor_vim_", "workspace_write_", "workspace_compile_", "workspace_push_", "workspace_open_",
    "gdrive_connect", "gdrive_disconnect", "gdrive_download", "gdrive_import_", "discord_send_",
    "discord_create_", "discord_edit_", "discord_delete_", "discord_set_", "discord_timeout_", "discord_kick_",
    "discord_ban_",
];

const ALLOW_EXACT: &[&str] = &[
    "ping", "session_status", "device_graph_snapshot", "device_graph_audit", "actor_state_snapshot",
    "actor_state_diff", "uefn_skill", "skill_read_subskill", "skill_search", "uefn_editor_python_hints",
    "code_detect_project", "code_list_errors", "workspace_list_dir", "workspace_read_file",
    "workspace_read_files", "workspace_file_outline", "view_image", "workspace_tree", "workspace_search",
    "workspace_find", "workspace_git", "workspace_list_verse_errors", "workspace_editor_get_state",
    "gdrive_status", "gdrive_list", "gdrive_search", "gdrive_file_info", "web_search", "web_fetch", "web_video",
    "web_github", "browser_status", "browser_cdp_info", "browser_runtime_info", "browser_site_security",
    "blender_status", "meshy_balance", "meshy_status", "studio3d_balance", "studio3d_status",
    "translate_ui_cache_get", "ik_retarget_capabilities", "anim_author_capabilities", "worldgen_capabilities",
    "scene_graph_capabilities", "data_table_capabilities", "niagara_capabilities", "metahuman_capabilities",
    "metahuman_can_assemble", "metahuman_list", "ducktactoe_state", "landscape_list", "verse_template_list",
    "changeset_list", "changeset_contents", "changeset_export",
];

const BLOCK_EXACT: &[&str] = &[
    "reload_listener", "shutdown", "take_high_res_screenshot", "exec_console_command", "save_all_dirty",
    "save_current_level", "blender_execute_blender_code", "blender_redeploy_addon", "browser_navigate",
    "browser_command", "browser_clear_data", "ducktactoe_new_game", "ducktactoe_move", "verse_test_scaffold",
    "verse_test_run", "verse_test_add_case", "tester_create_simulation", "tester_run_simulation",
    "simulate_device_event", "metahuman_assemble_uefn", "verse_template_apply", "changeset_revert",
    "ducky_revert_creation", "meshy_discover_download", "meshy_text_to_3d_preview", "meshy_rig",
    // Sandbox changes whose names read like queries (`_preview`) or both read and change.
    "sandbox_project_preview", "sandbox_container_create", "sandbox_service_action", "sandbox_job_cancel",
    "sandbox_limits",
];

/// Names agents keep guessing for a tool that has another name.
const GUESSED_TOOL_NAMES: &[(&str, &str)] = &[
    ("ducky_memory_get", "project_memory_get"),
    ("ducky_memory_search", "project_memory_list"),
    ("ducky_memory_get_all", "project_memory_list"),
    ("ducky_memory_list", "project_memory_list"),
    ("ducky_memory_save", "project_memory_save"),
    ("ducky_memory_append", "project_memory_append"),
    ("ducky_read_file", "workspace_read_file"),
    ("ducky_read", "workspace_read_file"),
    ("ducky_list_files", "workspace_find"),
    ("ducky_skill_read", "skill_read_subskill"),
    ("ducky_read_subskill", "skill_read_subskill"),
];

/// Tool name → tool object (`name`, `inputSchema`, `annotations`).
pub type Catalog = Map<String, Value>;

/// Tools for `tools[]`: the floor, in catalog order, without the excluded ones.
pub fn select_tools(all_tools: &[Value], plan_only: bool) -> Vec<Value> {
    let floor = if plan_only { PLAN_TOOLS } else { CORE_TOOLS };
    let mut seen = BTreeSet::new();
    all_tools
        .iter()
        .filter(|t| {
            let name = t["name"].as_str().unwrap_or("");
            !EXCLUDED_TOOLS.contains(&name) && floor.contains(&name) && seen.insert(name.to_string())
        })
        .cloned()
        .collect()
}

/// Inner tool for `ducky_call_tool`; otherwise the outer name.
pub fn effective_tool_name(name: &str, arguments: &Value) -> String {
    let n = name.trim();
    if n != "ducky_call_tool" {
        return n.to_string();
    }
    let inner = arguments.get("name").map(pystr).unwrap_or_default();
    let inner = inner.trim();
    if inner.is_empty() { n.to_string() } else { inner.to_string() }
}

/// Every tool the chat already called (`blocks[].name`, the dispatcher unwrapped).
pub fn tools_used_in_history(history: &[Value]) -> BTreeSet<String> {
    let mut used = BTreeSet::new();
    for message in history {
        for block in message["blocks"].as_array().into_iter().flatten().filter(|b| b.is_object()) {
            let name = block.get("name").map(pystr).unwrap_or_default();
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let args = if block["arguments"].is_object() { block["arguments"].clone() } else { Value::Object(Map::new()) };
            used.insert(effective_tool_name(name, &args));
        }
    }
    used
}

/// Text for intent matching: this message and the last `max_messages` user turns.
pub fn selection_context_text(user_message: &str, history: &[Value], max_messages: usize) -> String {
    let mut parts = Vec::new();
    if !user_message.trim().is_empty() {
        parts.push(user_message.trim().to_string());
    }
    let users: Vec<&Value> = history.iter().filter(|m| m["role"] == "user").collect();
    for message in &users[users.len().saturating_sub(max_messages)..] {
        if let Some(content) = message["content"].as_str().filter(|c| !c.trim().is_empty()) {
            parts.push(content.trim().to_string());
        }
    }
    parts.join("\n")
}

/// One invented MCP name mapped onto the single registered tool it means.
pub fn resolve_invented_tool_name(name: &str, known: &Catalog) -> Option<String> {
    let raw = name.trim();
    if raw.is_empty() || known.contains_key(raw) {
        return None;
    }
    if let Some((_, guessed)) = GUESSED_TOOL_NAMES.iter().find(|(g, _)| *g == raw) {
        if known.contains_key(*guessed) {
            return Some(guessed.to_string());
        }
    }
    let mut found: Vec<String> = Vec::new();
    if let Some(rest) = raw.strip_prefix("mcp__") {
        let rest = rest.strip_prefix("uefn__").unwrap_or(rest);
        if known.contains_key(rest) {
            found.push(rest.to_string());
        }
    }
    if raw.starts_with("mcp-") {
        let tail = raw.rsplit('-').next().unwrap_or("").trim();
        if !tail.is_empty() && tail != raw {
            let suffix = format!("_{tail}");
            let hits: Vec<&String> = known.keys().filter(|k| k.as_str() == tail || k.ends_with(&suffix)).collect();
            if hits.len() == 1 && !found.contains(hits[0]) {
                found.push(hits[0].clone());
            }
        }
    }
    if found.len() == 1 { found.pop() } else { None }
}

pub fn canonical_tool_name(name: &Value, catalog: &Catalog) -> String {
    let Some(name) = name.as_str() else { return String::new() };
    if catalog.contains_key(name) {
        return name.to_string();
    }
    resolve_invented_tool_name(name, catalog).unwrap_or_default()
}

fn blocked_leaf(leaf: &str) -> bool {
    let padded = format!("_{leaf}_");
    BLOCK_EXACT.contains(&leaf)
        || BLOCK_PREFIXES.iter().any(|p| leaf.starts_with(p))
        || BLOCK_SUBSTRINGS.iter().any(|s| padded.contains(s))
        || leaf.split('_').any(|w| ["edit", "move", "replace", "delegate"].contains(&w))
        || leaf.starts_with("ducky_plan_")
        || ["uefn_skill", "skill_read_subskill"].contains(&leaf)
        || ["execute", "python", "script", "command", "shell"].iter().any(|w| leaf.contains(w))
        || ["exec", "call_tool", "ducky_call_tool", "workspace_git", "ducky_ask_user"].contains(&leaf)
}

/// Why Ask mode refuses this call; empty = it may run.
pub fn ask_tool_block_reason(name: &str, arguments: &Value, catalog: &Catalog, discovery: bool, plan: bool) -> String {
    const REASON: &str = "blocked in Ask mode: tool is not a verified read operation";
    let mut name = Value::String(name.to_string());
    let mut arguments = arguments.clone();
    // ponytail: Python's depth-9 loop can only take two rounds (a second dispatcher is refused),
    // so "dispatcher depth exceeded" never fires; the loop here is the two rounds.
    let mut canonical;
    let mut depth = 0;
    loop {
        canonical = canonical_tool_name(&name, catalog);
        if canonical.is_empty() {
            return "blocked in Ask mode: unknown tool".into();
        }
        if !arguments.is_object() {
            return "blocked in Ask mode: arguments must be an object".into();
        }
        if canonical != "ducky_call_tool" {
            break;
        }
        if discovery {
            return String::new();
        }
        if depth > 0 {
            return "blocked in Ask mode: recursive dispatcher".into();
        }
        depth += 1;
        name = arguments.get("name").cloned().unwrap_or(Value::Null);
        arguments = arguments.get("arguments").cloned().unwrap_or(Value::Null);
        if let Some(n) = name.as_str() {
            if ["ducky_get_tools", "ducky_find_tools", "ducky_call_tool"].contains(&n) {
                return "blocked in Ask mode: recursive meta-tool dispatch".into();
            }
        }
    }
    let c = canonical.as_str();
    if ASK_READ_TOOLS.contains(&c) || c == crate::mcp::gates::FEEDBACK_CARD || (plan && PLAN_BOOKKEEPING_TOOLS.contains(&c)) {
        return String::new();
    }
    if !c.contains("__") {
        return REASON.into();
    }
    let tool = &catalog[c];
    let leaf = c.rsplit("__").next().unwrap_or(c).to_lowercase();
    if blocked_leaf(&leaf) {
        return REASON.into();
    }
    let properties = tool["inputSchema"]["properties"].as_object();
    let keys = properties.into_iter().flat_map(|p| p.keys()).chain(arguments.as_object().into_iter().flat_map(|a| a.keys()));
    if keys.map(|k| k.to_lowercase()).any(|k| OPAQUE_PARAMETERS.iter().any(|t| k.contains(t))) {
        return REASON.into();
    }
    let hints = &tool["annotations"];
    if hints["readOnlyHint"] == Value::Bool(true) && hints["destructiveHint"] == Value::Bool(false) {
        return String::new();
    }
    REASON.into()
}

/// The execution policy per agent mode; empty = the call may run.
pub fn mode_tool_block_reason(mode: &str, name: &str, arguments: &Value, catalog: &Catalog, discovery: bool) -> String {
    match mode {
        "ask" => ask_tool_block_reason(name, arguments, catalog, discovery, false),
        "plan" => ask_tool_block_reason(name, arguments, catalog, discovery, true).replace("Ask mode", "Plan mode"),
        "agent" => String::new(),
        _ => "blocked: invalid agent mode".into(),
    }
}

pub const PERMISSION_PROMPT_TOOL: &str = "ducky_permission_prompt";
const NATIVE_READ_TOOLS: &[&str] = &["Read", "Glob", "Grep", "LS", "NotebookRead"];

/// Claude Code's permission prompt answered from the Ask/Plan policy; None = not one.
pub fn mode_permission_answer(mode: &str, name: &str, arguments: &Value, catalog: &Catalog) -> Option<String> {
    if !matches!(mode, "ask" | "plan") || canonical_tool_name(&Value::String(name.into()), catalog) != PERMISSION_PROMPT_TOOL {
        return None;
    }
    let target = arguments.get("tool_name").filter(|t| truthy(t)).map(pystr).unwrap_or_default();
    let input = if arguments["input"].is_object() { arguments["input"].clone() } else { Value::Object(Map::new()) };
    let reason = if NATIVE_READ_TOOLS.contains(&target.as_str()) { String::new() } else { mode_tool_block_reason(mode, &target, &input, catalog, false) };
    let answer = if reason.is_empty() {
        serde_json::json!({"behavior": "allow", "updatedInput": input})
    } else {
        serde_json::json!({"behavior": "deny", "message": reason})
    };
    Some(dumps_ascii(&answer))
}

/// Nested MCP `prefix__tool` → `tool`; otherwise the full name.
pub fn tool_leaf_name(name: &str) -> &str {
    name.rsplit_once("__").map_or(name, |(_, leaf)| leaf)
}

/// True when Plan mode may expose this tool. `plugin_plan` = plan tools plugins declare;
/// `plugin_destructive` = destructive tools plugins declare.
pub fn is_plan_safe_tool(name: &str, plugin_plan: &BTreeSet<String>, plugin_destructive: &BTreeSet<String>) -> bool {
    let n = name.trim();
    if n.is_empty() {
        return false;
    }
    if PLAN_TOOLS.contains(&n) || ASK_READ_TOOLS.contains(&n) || plugin_plan.contains(n) {
        return true;
    }
    if DESTRUCTIVE_TOOLS.contains(&n) || plugin_destructive.contains(n) || BLOCK_EXACT.contains(&n) {
        return false;
    }
    if ALLOW_EXACT.contains(&n) {
        return true;
    }
    let leaf = tool_leaf_name(n);
    if BLOCK_EXACT.contains(&leaf) {
        return false;
    }
    if ALLOW_EXACT.contains(&leaf) {
        return true;
    }
    if BLOCK_PREFIXES.iter().any(|p| leaf.starts_with(p) || n.starts_with(p)) {
        return false;
    }
    // Read-shaped prefixes win over broad mutator substrings (get_ik_rig_info vs "_rig").
    if ALLOW_PREFIXES.iter().any(|p| leaf.starts_with(p)) || ["_list", "_info", "_status"].iter().any(|s| leaf.ends_with(s)) {
        return true;
    }
    if leaf.ends_with("_rig") || BLOCK_SUBSTRINGS.iter().any(|s| leaf.contains(s) || n.contains(s)) {
        return false;
    }
    // ponytail: Python's last regex (`^(list|get|…)_`) is already ALLOW_PREFIXES, so only
    // the discord one is left.
    ALLOW_SUBSTRINGS.iter().any(|s| leaf.contains(s)) || leaf.starts_with("discord_list_") || leaf.starts_with("discord_read_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn floor_and_plan_safety() {
        let tools = vec![json!({"name": "shutdown"}), json!({"name": "web_search"}), json!({"name": "ducky_create_plan"})];
        assert_eq!(select_tools(&tools, false).len(), 1);
        assert_eq!(select_tools(&tools, true).len(), 2);
        let none = BTreeSet::new();
        assert!(is_plan_safe_tool("get_ik_rig_info", &none, &none));
        assert!(!is_plan_safe_tool("meshy_rig", &none, &none));
        assert!(!is_plan_safe_tool("blender__set_material", &none, &none));
        assert!(is_plan_safe_tool("discord_read_messages", &none, &none));
        for read in ["sandbox_inventory", "sandbox_inspect_service", "sandbox_job_status", "sandbox_events", "sandbox_stats", "sandbox_stack_logs", "sandbox_image_search", "sandbox_image_report", "sandbox_revisions", "sandbox_connections"] {
            assert!(is_plan_safe_tool(read, &none, &none), "{read}");
        }
        for change in ["sandbox_project_preview", "sandbox_container_create", "sandbox_service_action", "sandbox_job_cancel", "sandbox_limits", "sandbox_stack_up", "sandbox_copy_in", "sandbox_publish", "sandbox_debug", "sandbox_stack_watch", "sandbox_models", "sandbox_stack_job", "sandbox_k8s_port", "sandbox_template", "sandbox_image_save"] {
            assert!(!is_plan_safe_tool(change, &none, &none), "{change}");
        }
    }

    #[test]
    fn a_sandbox_change_is_refused_in_ask_and_plan_even_through_the_dispatcher() {
        let catalog: Catalog = serde_json::from_value(json!({
            "ducky_call_tool": {}, "sandbox_stats": {}, "sandbox_events": {}, "sandbox_project_preview": {},
            "sandbox_service_action": {}, "sandbox_limits": {}, "sandbox_job_cancel": {},
        }))
        .unwrap();
        assert_eq!(mode_tool_block_reason("plan", "ducky_call_tool", &json!({"name": "sandbox_stats", "arguments": {"seconds": 10}}), &catalog, false), "");
        assert_eq!(mode_tool_block_reason("ask", "sandbox_events", &json!({"name": "api"}), &catalog, false), "");
        for change in ["sandbox_project_preview", "sandbox_service_action", "sandbox_limits", "sandbox_job_cancel"] {
            let call = json!({"name": change, "arguments": {"name": "api"}});
            assert!(mode_tool_block_reason("plan", "ducky_call_tool", &call, &catalog, false).starts_with("blocked in Plan mode"), "{change}");
            assert!(mode_tool_block_reason("ask", change, &json!({}), &catalog, false).starts_with("blocked in Ask mode"), "{change}");
        }
    }

    #[test]
    fn the_permission_prompt_in_plan_mode_allows_a_read_and_refuses_a_change_with_its_reason() {
        let catalog: Catalog = serde_json::from_value(json!({
            "ducky_permission_prompt": {}, "workspace_read_file": {}, "workspace_write_file": {},
        }))
        .unwrap();
        let prompt = |tool: &str| json!({"tool_name": tool, "input": {"path": "a.txt"}});
        let answer = |mode: &str, tool: &str| mode_permission_answer(mode, PERMISSION_PROMPT_TOOL, &prompt(tool), &catalog);
        let read: Value = serde_json::from_str(&answer("plan", "mcp__uefn__workspace_read_file").unwrap()).unwrap();
        assert_eq!(read, json!({"behavior": "allow", "updatedInput": {"path": "a.txt"}}));
        let native: Value = serde_json::from_str(&answer("ask", "Read").unwrap()).unwrap();
        assert_eq!(native["behavior"], "allow");
        let write: Value = serde_json::from_str(&answer("plan", "mcp__uefn__workspace_write_file").unwrap()).unwrap();
        assert_eq!(write, json!({"behavior": "deny", "message": "blocked in Plan mode: tool is not a verified read operation"}));
        let shell: Value = serde_json::from_str(&answer("plan", "Bash").unwrap()).unwrap();
        assert_eq!(shell["behavior"], "deny", "a tool the catalog doesn't know is no read");
        assert_eq!(answer("agent", "Bash"), None, "Agent mode leaves the question to the person's card");
        assert_eq!(mode_permission_answer("plan", "workspace_read_file", &json!({}), &catalog), None, "only the prompt is answered");
    }

    #[test]
    fn ask_gate() {
        let catalog: Catalog = serde_json::from_value(json!({
            "workspace_read_file": {}, "ducky_call_tool": {}, "workspace_write_file": {},
            "srv__get_thing": {"annotations": {"readOnlyHint": true, "destructiveHint": false}},
        }))
        .unwrap();
        assert_eq!(mode_tool_block_reason("ask", "workspace_read_file", &json!({}), &catalog, false), "");
        assert!(mode_tool_block_reason("plan", "workspace_write_file", &json!({}), &catalog, false).contains("Plan mode"));
        assert_eq!(mode_tool_block_reason("ask", "ducky_call_tool", &json!({"name": "srv__get_thing", "arguments": {}}), &catalog, false), "");
        assert!(mode_tool_block_reason("ask", "srv__get_thing", &json!({"code": 1}), &catalog, false).starts_with("blocked"));
        assert_eq!(mode_tool_block_reason("ask", "mcp__uefn__workspace_read_file", &json!({}), &catalog, false), "");
    }
}

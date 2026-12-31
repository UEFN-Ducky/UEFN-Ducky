//! Tool groups the panel shows: the toggleable built-in group (`builtin_toolsets.py`) and the
//! tool categories (`toolsets/categories/*`). The categories' CORE and PLAN floors are in
//! `toolsets`; this has their full lists, the catalog's category of a tool, and the Tester
//! check.
//!
//! `toolsets/intents.py`'s keyword bundles have no caller outside tests (the tool index and
//! `ducky_get_tools` replaced them); its `skill_intent_matched` is `meter::skill_intent_matched`.

use serde_json::{json, Value};

pub const BUILTIN_DUCKY: &str = "builtin_ducky";
/// A removed group, still in older settings.
pub const BUILTIN_UEFN: &str = "builtin_uefn";
pub const BUILTIN_GROUP_IDS: &[&str] = &[BUILTIN_DUCKY];

/// Listener and bridge tools: always there, never in a group.
pub const BRIDGE_TOOLS: &[&str] = &[
    "ping", "listener_command", "reload_listener", "execute_python", "get_log", "get_editor_log", "shutdown",
    "uefn_editor_python_hints", "dismiss_uefn_modal",
];
const DUCKY_TOOL_PREFIXES: [&str; 2] = ["ducky_", "workspace_"];

pub fn is_builtin_group(id: &str) -> bool {
    BUILTIN_GROUP_IDS.contains(&id)
}

/// The group a tool belongs to; None for bridge and plugin tools.
pub fn builtin_group_for_tool(name: &str) -> Option<&'static str> {
    if BRIDGE_TOOLS.contains(&name) {
        return None;
    }
    DUCKY_TOOL_PREFIXES.iter().any(|p| name.starts_with(p)).then_some(BUILTIN_DUCKY)
}

/// The groups on: all minus the setting `disabled_builtin_toolsets`.
pub fn enabled_builtin_group_ids(disabled: &[String]) -> Vec<&'static str> {
    BUILTIN_GROUP_IDS.iter().copied().filter(|g| !disabled.iter().any(|d| d == g)).collect()
}

/// `effective_builtin_group_ids`: the chat's own `builtin_toolsets` when it has the field
/// (unknown ids dropped), else the global ones.
pub fn effective_builtin_group_ids(chat_groups: Option<&[String]>, disabled: &[String]) -> Vec<String> {
    match chat_groups {
        Some(ids) => ids.iter().filter(|g| is_builtin_group(g)).cloned().collect(),
        None => enabled_builtin_group_ids(disabled).into_iter().map(String::from).collect(),
    }
}

/// `filter_builtin_tools`: Ducky's own tools go when its group is off; bridge tools stay.
pub fn filter_builtin_tools(tools: &[Value], enabled: &[String]) -> Vec<Value> {
    if enabled.iter().any(|g| g == BUILTIN_DUCKY) {
        return tools.to_vec();
    }
    tools
        .iter()
        .filter(|t| {
            let name = t["name"].as_str().unwrap_or("");
            BRIDGE_TOOLS.contains(&name) || !DUCKY_TOOL_PREFIXES.iter().any(|p| name.starts_with(p))
        })
        .cloned()
        .collect()
}

/// `set_builtin_group_enabled` without the save: the new `disabled_builtin_toolsets` and the
/// answer. The caller saves the list.
pub fn set_builtin_group_enabled(disabled: &[String], group: &str, enabled: bool) -> Result<(Vec<String>, Value), String> {
    let mut kept: Vec<String> = disabled.iter().filter(|g| is_builtin_group(g)).cloned().collect();
    if group == BUILTIN_UEFN {
        return Ok((kept.clone(), json!({"ok": true, "plugin_id": group, "enabled": true, "disabled_builtin_toolsets": kept, "removed": true})));
    }
    if !is_builtin_group(group) {
        return Err(format!("Not a built-in tool group: '{group}'"));
    }
    if enabled {
        kept.retain(|g| g != group);
    } else if !kept.iter().any(|g| g == group) {
        kept.push(group.to_string());
    }
    Ok((kept.clone(), json!({"ok": true, "plugin_id": group, "enabled": enabled, "disabled_builtin_toolsets": kept})))
}

/// `builtin_group_rows`: the groups as the plugin list's rows.
pub fn builtin_group_rows(disabled: &[String]) -> Vec<Value> {
    let on = enabled_builtin_group_ids(disabled);
    BUILTIN_GROUP_IDS
        .iter()
        .map(|gid| {
            json!({
                "id": gid, "label": "Ducky app tools",
                "description": "The UEFN-Ducky app's own tools: offline Verse file editing & error checking, plus status, chats, terminals.",
                "version": 1, "kind": "builtin", "transport": "builtin", "tags": [], "enabled": on.contains(gid), "default_enabled": true,
                "requirements_note": "", "setup_steps": [], "tool_prefix": "", "intents": [], "path": "",
            })
        })
        .collect()
}

/// `count_builtin_group_tools` over the tool list.
pub fn count_builtin_group_tools(group: &str, tools: &[Value]) -> usize {
    if !is_builtin_group(group) {
        return 0;
    }
    tools.iter().filter(|t| builtin_group_for_tool(t["name"].as_str().unwrap_or("")) == Some(group)).count()
}

// ---- categories ----------------------------------------------------------------------

const PANEL: &[&str] = &[
    "ducky_get_status", "ducky_get_tools", "ducky_call_tool", "ducky_find", "skill_search", "ducky_ask_user", "ducky_rename_self",
    "web_search", "web_fetch", "web_video", "web_github", "sandbox_open", "sandbox_fetch", "sandbox_clone", "sandbox_worktree",
    "sandbox_setup", "sandbox_run", "sandbox_output", "sandbox_launch", "sandbox_look", "sandbox_http", "sandbox_mcp", "sandbox_stop",
    "sandbox_clear", "sandbox_stats", "sandbox_limits", "sandbox_inventory", "sandbox_inspect_service", "sandbox_job_status",
    "sandbox_events", "sandbox_project_preview", "sandbox_container_create", "sandbox_service_action", "sandbox_job_cancel", "sandbox_stack_up", "sandbox_stack_down", "sandbox_stack_logs",
    "sandbox_volume_attach", "sandbox_volume_detach", "sandbox_image_build", "sandbox_kube_apply", "sandbox_kube_delete", "sandbox_k8s_start", "sandbox_k8s", "sandbox_k8s_load",
    "sandbox_k8s_stop", "sandbox_os", "sandbox_disk", "sandbox_copy_in", "sandbox_publish", "sandbox_debug", "sandbox_image_search",
    "sandbox_image_report", "sandbox_stack_watch", "sandbox_revisions", "sandbox_models", "sandbox_stack_job",
    "sandbox_k8s_port", "sandbox_template", "sandbox_connections", "sandbox_image_save", "ducky_health", "ducky_self_care", "ducky_generate_image", "ducky_get_local_project", "ducky_list_projects",
    "ducky_set_project", "ducky_launch_uefn", "ducky_sync_project_to_uefn", "ducky_get_errors", "ducky_agent_transcript",
    "ducky_agent_stop", "ducky_list_chats", "ducky_list_archive", "ducky_create_chat", "ducky_create_folder", "ducky_rename_chat",
    "ducky_move_chat", "ducky_append_chat_message", "ducky_get_chat_context", "ducky_reset_chat_context", "ducky_restore_chat_context",
    "ducky_list_tasks", "ducky_create_task", "ducky_add_task_phase", "ducky_task_handoff", "ducky_verify_task", "ducky_create_plan",
    "ducky_update_plan", "ducky_get_plan", "ducky_list_plans", "ducky_plan_add_node", "ducky_plan_update_node", "ducky_plan_delete_node",
    "ducky_plan_move_node", "ducky_list_plan_templates", "ducky_get_plan_template", "ducky_create_plan_template",
    "ducky_update_plan_template", "ducky_instantiate_plan_template", "ducky_delete_plan", "ducky_move_plan",
    "ducky_delete_plan_template", "ducky_settings_schema", "ducky_settings_get",
    "ducky_appearance_get", "ducky_skills_list_packs", "ducky_mcp_list_plugins", "ducky_profile_list", "ducky_profile_get",
    "ducky_plugin_list", "ducky_plugin_read_file", "ducky_plugin_search", "ducky_plugin_reference", "ducky_plugin_errors", "ducky_verse_template_list",
    "ducky_verse_template_get", "ducky_find_tools",
    // delegation
    "ducky_list_duckies", "ducky_spawn_chat", "ducky_send_chat_message", "ducky_recycle_subagent", "ducky_recycle_member",
    "ducky_fresh_session", "ducky_compact_session", "ducky_read_chat", "ducky_group_create", "ducky_group_invite", "ducky_set_muted", "ducky_group_stop",
    "ducky_group_members", "ducky_group_set_leader", "ducky_group_add_member", "ducky_group_remove_member", "ducky_agent_list", "ducky_agent_send", "ducky_agent_inbox",
    "ducky_accounts", "ducky_set_account", "ducky_edit_agent", "ducky_answer_question", "ducky_feedback_card",
    // the Store
    "ducky_store_categories", "ducky_store_search", "ducky_store_get", "ducky_store_install", "ducky_store_update",
    "ducky_store_set_enabled", "ducky_store_remove",
];
const PROJECT: &[&str] = &[
    "ping", "reload_listener", "save_current_level", "revision_push", "revision_pull", "get_project_info", "uefn_skill", "skill_search",
    "get_level_info", "get_viewport_camera", "set_viewport_camera",
];
const WORKSPACE: &[&str] = &[
    "workspace_list_dir", "workspace_read_file", "workspace_write_file", "workspace_list_verse_errors", "workspace_compile_verse",
    "code_list_errors", "code_detect_project", "workspace_open_verse_file", "workspace_push_verse_changes", "code_open_file",
    "workspace_edit_file", "workspace_search", "workspace_find", "workspace_read_files", "workspace_file_outline", "view_image",
    "workspace_tree", "workspace_multi_edit", "workspace_replace_lines", "workspace_move_file", "workspace_delete_file", "workspace_git",
];
const MEMORY: &[&str] = &[
    "project_memory_list", "project_memory_get", "project_memory_save", "project_memory_append", "ducky_memory_overview", "project_memory_delete",
];
const VERSE_DEVICES: &[&str] = &[
    "inspect_verse_device", "wire_verse_device_ref", "set_verse_editable", "set_currency_config_entries", "resize_verse_array",
    "patch_verse_array_entry", "wire_verse_device_array", "wire_verse_prop_assets", "set_verse_texture_icon", "list_verse_reference_types",
    "list_verse_property_hashes", "spawn_actor", "set_actor_label", "save_current_level",
];
const SCENE: &[&str] = &[
    "get_all_actors", "get_selected_actors", "get_actor_properties", "set_actor_properties", "spawn_actor", "set_actor_transform",
    "select_actors", "focus_selected", "delete_actors",
];
const ASSETS: &[&str] = &[
    "list_assets", "search_assets", "get_asset_info", "get_selected_assets", "does_asset_exist", "save_asset", "duplicate_asset",
    "rename_asset", "delete_asset", "open_asset_in_uefn", "validate_uefn_asset", "uefn_editor_python_hints",
];
pub const VERSE_API: &[&str] = &["search_verse_digest", "get_verse_api", "list_verse_digests", "list_verse_modules", "list_verse_types", "list_verse_devices"];
/// The Tester ducky's whole surface (`TESTER_PROFILE_TOOLS`).
pub const TESTER_PROFILE_TOOLS: &[&str] = &[
    "device_graph_snapshot", "device_graph_audit", "tester_list_devices", "tester_list_tests", "tester_create_simulation",
    "tester_run_simulation", "verse_test_add_case", "verse_test_results", "tester_get_results", "session_status", "simulate_device_event",
    "verse_test_scaffold", "verse_test_run", "actor_state_snapshot", "actor_state_diff", "get_editor_log", "workspace_compile_verse",
    "workspace_push_verse_changes", "workspace_list_verse_errors", "workspace_read_file", "workspace_write_file", "inspect_verse_device",
    "take_high_res_screenshot",
];

/// The catalog's categories, in `mcp_catalog._CATEGORY_MODULES` order (creative devices has
/// no tools of its own: Epic's `unreal__*` covers them).
pub const CATEGORIES: &[(&str, &str, &[&str])] = &[
    ("panel", "Panel & chats", PANEL),
    ("project", "Project & listener", PROJECT),
    ("workspace", "Workspace files", WORKSPACE),
    ("memory", "Project memory", MEMORY),
    ("verse_devices", "Verse devices", VERSE_DEVICES),
    ("creative_devices", "Creative devices", &[]),
    ("scene", "Scene & actors", SCENE),
    ("assets", "Assets & registry", ASSETS),
];

/// `_tool_category_map()[name]`: the last category listing it wins, as the map is built.
pub fn tool_category(name: &str) -> Option<(&'static str, &'static str)> {
    CATEGORIES.iter().rev().find(|(_, _, tools)| tools.contains(&name)).map(|(id, label, _)| (*id, *label))
}

/// `profile_detail_text`: personality and when-to-use, the blank ones left out.
pub fn profile_detail_text(personality: &str, when_to_use: &str) -> String {
    [personality, when_to_use].iter().map(|p| p.trim()).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n")
}

/// `is_tester_conv`: the details name a Tester tool, or `verse_test_` / `tester_`.
pub fn is_tester_profile(personality: &str, when_to_use: &str) -> bool {
    let text = profile_detail_text(personality, when_to_use);
    !text.is_empty() && (TESTER_PROFILE_TOOLS.iter().any(|t| text.contains(t)) || text.contains("verse_test_") || text.contains("tester_"))
}

/// The parity probe: `names` → group and category, `filters` = [tools, enabled],
/// `toggles` = [disabled, group, enabled], `rows` = disabled lists, `testers`.
pub fn probe(body: &Value) -> Value {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let strings = |v: &Value| -> Vec<String> { list(v).iter().filter_map(|s| s.as_str().map(String::from)).collect() };
    let names = list(&body["names"]);
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    json!({
        "groups": names.iter().map(|n| builtin_group_for_tool(&text(n))).collect::<Vec<_>>(),
        "categories": names.iter().map(|n| tool_category(&text(n)).map(|(id, label)| json!([id, label]))).collect::<Vec<_>>(),
        "filters": list(&body["filters"]).iter().map(|c| Value::from(filter_builtin_tools(&list(&c[0]), &strings(&c[1])))).collect::<Vec<_>>(),
        "toggles": list(&body["toggles"]).iter().map(|c| match set_builtin_group_enabled(&strings(&c[0]), &text(&c[1]), c[2] == true) {
            Ok((_, answer)) => answer,
            Err(e) => json!({"error": e}),
        }).collect::<Vec<_>>(),
        "rows": list(&body["rows"]).iter().map(|d| Value::from(builtin_group_rows(&strings(d)))).collect::<Vec<_>>(),
        "testers": list(&body["testers"]).iter().map(|c| is_tester_profile(&text(&c[0]), &text(&c[1]))).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_categories_and_tester() {
        assert_eq!(builtin_group_for_tool("ducky_get_status"), Some(BUILTIN_DUCKY));
        assert_eq!(builtin_group_for_tool("ping"), None);
        assert_eq!(builtin_group_for_tool("spawn_actor"), None);
        let tools = [json!({"name": "ducky_x"}), json!({"name": "ping"}), json!({"name": "spawn_actor"})];
        assert_eq!(filter_builtin_tools(&tools, &[]).len(), 2);
        assert_eq!(filter_builtin_tools(&tools, &[BUILTIN_DUCKY.into()]).len(), 3);
        let (off, _) = set_builtin_group_enabled(&["x".into()], BUILTIN_DUCKY, false).unwrap();
        assert_eq!(off, vec![BUILTIN_DUCKY.to_string()]);
        assert!(set_builtin_group_enabled(&[], "nope", true).is_err());
        assert_eq!(builtin_group_rows(&off)[0]["enabled"], false);
        assert_eq!(tool_category("spawn_actor"), Some(("scene", "Scene & actors")));
        assert_eq!(tool_category("save_current_level"), Some(("verse_devices", "Verse devices")));
        assert!(is_tester_profile("I run verse_test_run", "") && !is_tester_profile("builder", " "));
    }
}

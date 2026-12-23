//! Listener commands with no tool of their own (`backend/bridge/dynamic_tools.py`): the live
//! listener's `describe_commands` manifest, kept in `cache_docs/mcp_command_manifest` for
//! when it is closed, becomes one passthrough tool per command no tool covers
//! ([`listings`]); a call sends its `params` as the command's ([`call`]).
//!
//! Hand-off: the commands that write Verse `@editable` state ([`PREFLIGHT_COMMANDS`]) need
//! the build-and-retry preflight (`tools/verse/wire_preflight.py`), which has no Rust port:
//! [`call`] answers None for them, so they pass through to Python.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::listener::{listener, BridgeError};
use crate::store::pyjson::pystr;
use crate::tools::core::{arg_bool, error, text, tool_json, REPOS};

/// Removed or forbidden commands, and commands a tool or a Store plugin already owns: never
/// exposed, even when an old listener still lists them.
#[rustfmt::skip]
pub const NEVER_EXPOSE: &[&str] = &[
    // The change journal's undo of a creation: a user-initiated revert only, never a tool.
    "ducky_revert_creation",
    "batch_commands", "spawn_actor_batch", "setup_verse_device", "bulk_set_device_settings",
    "bulk_set_verse_editables", "bulk_wire_verse_device",
    // The Materials plugin owns these.
    "create_material", "create_material_instance", "duplicate_material", "connect_material_nodes",
    "disconnect_material_nodes", "connect_material_output", "add_material_expression",
    "delete_material_expression", "clear_material_expressions", "set_material_expression_property",
    "get_material_expression_info", "get_material_info", "set_material_flags",
    "layout_material_expressions", "assign_material_to_mesh", "list_material_expressions",
    "list_uefn_material_expression_classes", "set_material_instance_scalar",
    "set_material_instance_vector", "set_material_instance_texture", "recompile_material",
    // Domain Store plugins.
    "actor_state_diff", "actor_state_snapshot", "add_entity_component", "add_niagara_emitter",
    "add_niagara_module", "add_niagara_renderer", "add_retarget_chains", "add_sequence_binding",
    "add_skeleton_socket", "add_transform_keys", "add_widget_binding", "add_widget_to_tree",
    "ai_generate_python", "align_actors", "anim_author_capabilities", "animated_mesh_capabilities",
    "attach_actor", "auto_map_retarget_chains", "bake_sequence_to_anim", "check_area_clear",
    "configure_animated_mesh", "control_niagara_actor", "convert_actors_to_entities",
    "create_anim_sequence", "create_data_table", "create_entity", "create_folder",
    "create_ik_retargeter_asset", "create_ik_rig_asset", "create_level_sequence", "create_niagara_mesh",
    "create_niagara_system", "create_prefab_from_entities", "create_empty_prefab", "duplicate_prefab",
    "create_retarget_pose", "create_widget_blueprint", "data_table_capabilities", "delete_actors",
    "delete_asset", "describe_class", "destroy_entity", "device_graph_audit", "device_graph_snapshot",
    "distribute_actors", "does_asset_exist", "ducky_memory_overview", "duplicate_actor",
    "duplicate_asset", "duplicate_entity", "exec_console_command", "export_asset",
    "fill_data_table_from_csv", "fill_data_table_from_json", "find_clear_area",
    "finalize_niagara_system", "find_devices", "fixup_redirectors", "focus_selected",
    "foliage_clear_generated", "foliage_get_stats", "foliage_list_sources", "foliage_scatter",
    "get_actor_bone_transform", "get_actor_bounds", "get_actor_properties", "get_actors_in_radius",
    "get_all_actors", "get_anim_sequence_info", "get_asset_info", "get_data_table_info",
    "get_data_table_rows", "get_dependencies", "get_device_settings", "get_editor_stats",
    "get_entity_component_property", "get_entity_info", "get_fort_actor_info", "get_ground_z",
    "get_ik_retargeter_info", "get_ik_rig_info", "get_retarget_pose_info", "get_level_bounds",
    "get_level_info", "get_niagara_component_info", "get_niagara_system_info", "get_project_info",
    "get_referencers", "get_retarget_preset", "get_selected_actors", "get_selected_assets",
    "get_selected_entities", "get_sequence_info", "get_skeletal_mesh_info", "get_static_mesh_info",
    "get_verse_api", "get_verse_editables", "get_viewport_camera", "get_widget_blueprint_info",
    "ik_retarget_capabilities", "import_asset", "inspect_creative_device", "inspect_verse_device",
    "instantiate_prefab", "landscape_create", "landscape_get_info", "landscape_list",
    "landscape_rename", "landscape_sculpt", "list_actor_classes", "list_actor_components",
    "list_assets", "list_creative_devices", "list_data_tables", "list_entities", "list_fort_actors",
    "list_niagara_systems", "list_niagara_user_parameters", "list_scene_component_classes",
    "list_skeleton_bones", "list_skeleton_sockets", "list_subsystems", "list_verse_devices",
    "list_verse_digests", "list_verse_modules", "list_verse_property_hashes",
    "list_verse_reference_types", "list_verse_types", "list_widget_bindings",
    "list_widget_blueprints", "measure_distance", "niagara_capabilities", "open_asset_in_uefn",
    "patch_verse_array_entry", "pcg_generate", "pcg_get_graph_info", "play_in_editor",
    "move_player_pawn", "project_memory_append", "project_memory_delete", "project_memory_get",
    "project_memory_list", "project_memory_save", "remove_entity_component",
    "remove_retarget_chains", "remove_skeleton_socket", "remove_widget_binding",
    "remove_widget_from_tree", "rename_asset", "rename_entity", "resize_verse_array",
    "retarget_animation", "retarget_animation_pipeline", "save_all_dirty", "save_asset",
    "save_current_level", "save_directory", "scene_graph_capabilities", "search_assets",
    "search_unreal_api", "search_verse_digest", "select_actors", "select_entities", "session_status",
    "set_actor_folder", "set_actor_label", "set_actor_properties", "set_actor_tags",
    "set_actor_transform", "set_anim_bone_keys", "set_creative_device_fields",
    "set_currency_config_entries", "set_current_retarget_pose", "set_device_settings",
    "set_entity_component_property", "set_entity_parent", "set_widget_property",
    "set_entity_transform", "set_mesh_collision", "set_niagara_component_parameter",
    "set_niagara_module_parameter", "set_object_property", "set_retarget_pose_bone_rotation",
    "set_retarget_pose_root_offset", "set_retarget_root", "set_verse_editable",
    "set_verse_texture_icon", "set_viewport_camera", "simulate_device_event", "skill_read_subskill",
    "snap_actor_to_grid", "snap_actor_to_ground", "spawn_actor", "stop_pie",
    "take_high_res_screenshot", "terrain_generate", "terrain_get_info", "terrain_remove_generated",
    "tester_create_simulation", "tester_get_results", "tester_list_devices", "tester_list_tests",
    "tester_run_simulation", "uefn_skill", "umg_capabilities", "validate_uefn_asset",
    "verse_test_add_case", "verse_test_results", "verse_test_run", "verse_test_scaffold",
    "wire_player_spawners", "wire_verse_device_array", "wire_verse_device_ref",
    "wire_verse_prop_assets", "workspace_compile_verse", "workspace_list_verse_errors",
    "workspace_open_verse_file", "workspace_push_verse_changes", "worldgen_capabilities",
];

/// Commands that fail with "STALE REFLECTION" until their Verse class is built.
pub const PREFLIGHT_COMMANDS: &[&str] = &[
    "set_npc_definition_behavior",
    "resize_verse_array_field",
    "patch_verse_array_entry",
    "set_verse_editable",
    "set_currency_config_entries",
    "wire_verse_device_ref",
    "wire_verse_device_array",
];

const WAIT_FOR_RELOAD: Duration = Duration::from_secs(8);
const RETRY_SLEEP: Duration = Duration::from_millis(700);
const CACHE_KEY: &str = "mcp_command_manifest";

/// `_fetch_live_manifest`: the live manifest, waiting out a reload that is settling; None
/// when UEFN is closed or mid-command (no probe then: the kept manifest covers it).
pub async fn live_manifest() -> Option<Vec<Value>> {
    let client = listener();
    let health = client.health(0.35).await?;
    if health["busy"] == true || health["queue_size"].as_i64().unwrap_or(0) > 0 {
        return None;
    }
    let deadline = Instant::now() + WAIT_FOR_RELOAD;
    loop {
        match client.send("", "describe_commands", &json!({}), 4.0).await {
            Ok(data) => return data["commands"].as_array().cloned(),
            Err(BridgeError::Offline(_)) => return None,
            Err(e) if e.message().contains("Unknown command") => {
                // A listener from before describe_commands: names from ping, no docs.
                let pinged = client.send("", "ping", &json!({}), 4.0).await.ok()?;
                let names = pinged["commands"].as_array().cloned().unwrap_or_default();
                return Some(names.iter().map(|n| json!({"name": pystr(n), "doc": "", "params": []})).collect());
            }
            Err(_) if Instant::now() >= deadline => return None,
            Err(_) => tokio::time::sleep(RETRY_SLEEP).await, // busy: a reload in flight
        }
    }
}

/// The manifest kept from the last fetch; nothing asks the listener.
pub(crate) async fn kept_manifest() -> Option<Vec<Value>> {
    let store = REPOS.store().await.ok()?;
    let doc = crate::store::kv::get_doc(store, "cache_docs", CACHE_KEY.into()).await.ok().flatten()?;
    doc["commands"].as_array().cloned()
}

async fn keep_manifest(commands: &[Value]) {
    if let Ok(store) = REPOS.store().await {
        let _ = crate::store::kv::set_doc(store, "cache_docs", CACHE_KEY.into(), json!({"commands": commands, "saved_at": crate::store::now()})).await;
    }
}

/// The live manifest (kept for later), else the one kept from the last fetch.
pub async fn manifest() -> Vec<Value> {
    match live_manifest().await {
        Some(live) => {
            keep_manifest(&live).await;
            live
        }
        None => kept_manifest().await.unwrap_or_default(),
    }
}

/// `str(cmd.get(key) or "")`.
fn field(value: &Value) -> String {
    if value.is_null() || value == &json!("") {
        String::new()
    } else {
        pystr(value)
    }
}

fn arg_names(params: &Value) -> String {
    let names: Vec<String> = params.as_array().into_iter().flatten().map(|p| field(&p["name"])).filter(|n| !n.is_empty()).collect();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

/// `_make_passthrough`'s docstring.
pub fn description(doc: &str, params: &Value) -> String {
    let doc = doc.trim();
    format!("{} (auto-exposed listener command; pass arguments as one `params` dict — keys: {})", if doc.is_empty() { "UEFN listener command." } else { doc }, arg_names(params))
}

/// The input schema FastMCP gives `(params: Optional[dict] = None, pretty: bool = False)`.
fn input_schema(name: &str) -> Value {
    json!({
        "properties": {
            "params": {"anyOf": [{"additionalProperties": true, "type": "object"}, {"type": "null"}], "default": null, "title": "Params"},
            "pretty": {"default": false, "title": "Pretty", "type": "boolean"},
        },
        "title": format!("{name}Arguments"),
        "type": "object",
    })
}

/// `register_dynamic_listener_tools`: a `tools/list` row for each manifest command that no
/// tool in `existing` covers and that is not hidden, in manifest order.
pub fn listings(manifest: &[Value], existing: &HashSet<String>) -> Vec<Value> {
    let mut seen = existing.clone();
    let mut out = Vec::new();
    for cmd in manifest {
        let name = field(&cmd["name"]);
        if name.is_empty() || seen.contains(&name) || NEVER_EXPOSE.contains(&name.as_str()) {
            continue;
        }
        out.push(json!({"name": name, "description": description(&field(&cmd["doc"]), &cmd["params"]), "inputSchema": input_schema(&name)}));
        seen.insert(name);
    }
    out
}

/// One passthrough call; None for a [`PREFLIGHT_COMMANDS`] command (Python runs those).
/// `manifest_params` (the manifest row's) name the keys in the hint for arguments put
/// beside `params`.
pub async fn call(identity: &Value, command: &str, args: &Value, manifest_params: &Value) -> Option<Value> {
    call_through(command, args, manifest_params, |params| async move { listener().send_as(identity, command, &params, super::listener::REQUEST_TIMEOUT_S).await }).await
}

/// [`call`] with the listener's send given: `send(params)` answers as `Listener::send_as`.
pub async fn call_through<F, Fut>(command: &str, args: &Value, manifest_params: &Value, send: F) -> Option<Value>
where
    F: FnOnce(Value) -> Fut,
    Fut: std::future::Future<Output = Result<Value, BridgeError>>,
{
    if PREFLIGHT_COMMANDS.contains(&command) {
        return None;
    }
    let params = if args["params"].is_object() { args["params"].clone() } else { json!({}) };
    Some(match send(params).await {
        Ok(result) => text(tool_json(&result, arg_bool(args, "pretty"))),
        Err(BridgeError::Failed(msg)) if msg.contains("required positional argument") => {
            // Arguments passed beside `params` never reach the command.
            let first = msg.lines().next().unwrap_or_default();
            error(command, format!("{command} got no arguments: put them inside `params`, e.g. params={{...}} with keys: {}. ({first})", arg_names(manifest_params)))
        }
        Err(e) => error(command, e.message()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covered_and_hidden_commands_are_never_listed() {
        let manifest = vec![
            json!({"name": "spawn_layout", "doc": " Place a layout. ", "params": [{"name": "path"}, {"name": "at"}]}),
            json!({"name": "spawn_actor", "doc": "hidden"}),
            json!({"name": "ping"}),
            json!({"name": ""}),
            json!({"name": null}),
            json!({"name": "spawn_layout"}),
            json!({"name": "new_thing"}),
        ];
        let rows = listings(&manifest, &HashSet::from(["ping".to_string()]));
        let names: Vec<&str> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["spawn_layout", "new_thing"]);
        assert_eq!(rows[0]["description"], "Place a layout. (auto-exposed listener command; pass arguments as one `params` dict — keys: path, at)");
        assert_eq!(rows[1]["description"], "UEFN listener command. (auto-exposed listener command; pass arguments as one `params` dict — keys: none)");
    }
}

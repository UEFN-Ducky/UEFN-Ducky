//! Which listener commands change the project, and how far they can be undone
//! (`backend/workspace/editor_ops.py`): the table the change record classifies by.
//! Anything in neither table is opaque: recorded, never trusted to have an inverse.

pub const MUT_READ: &str = "read";
pub const MUT_WRITE: &str = "write";
pub const MUT_OPAQUE: &str = "opaque";
pub const REVERT_AUTO: &str = "auto";
pub const REVERT_MANUAL: &str = "manual";
pub const REVERT_NONE: &str = "none";

#[derive(Clone, Debug, PartialEq)]
pub struct OpSpec {
    pub command: String,
    pub mutates: &'static str,
    pub kind: &'static str,
    /// The facet of the target it changes: half of the journal slot.
    pub slot: &'static str,
    pub revertable: &'static str,
    pub creates: bool,
    pub note: &'static str,
}

const A: &str = REVERT_AUTO;
const M: &str = REVERT_MANUAL;
const N: &str = REVERT_NONE;

/// (command, kind, facet, revertable, creates, note): `_MUTATIONS`.
#[rustfmt::skip]
const MUTATIONS: &[(&str, &str, &str, &str, bool, &str)] = &[
    ("spawn_actor", "actor", "exists", A, true, ""),
    ("spawn_actor_batch", "actor", "exists", A, true, "removed from the tool surface; still registered on the listener"),
    ("duplicate_actor", "actor", "exists", A, true, ""),
    ("delete_actors", "actor", "exists", N, false, "named Outliner actors; not restorable"),
    ("spawn_layout", "actor", "exists", M, true, "places a JSON layout in chunks, every actor tagged; remove_layout(undo_tag) takes it back out"),
    ("remove_layout", "actor", "exists", N, false, "deletes every actor carrying the layout's undo_tag; not restorable"),
    ("set_actor_transform", "actor", "transform", A, false, ""),
    ("set_actor_properties", "actor", "props", A, false, ""),
    ("set_actor_label", "actor", "label", A, false, ""),
    ("set_actor_folder", "actor", "folder", A, false, ""),
    ("set_actor_tags", "actor", "tags", A, false, ""),
    ("attach_actor", "actor", "attach", M, false, "no detach command exists, so a prior parent of None cannot be restored"),
    ("snap_actor_to_ground", "actor", "transform", A, false, ""),
    ("snap_actor_to_grid", "actor", "transform", A, false, ""),
    ("align_actors", "actor", "transform", A, false, ""),
    ("distribute_actors", "actor", "transform", A, false, ""),
    ("set_object_property", "asset", "props", M, false, "no transaction and saves by default; capture the prior value before writing"),
    ("set_mesh_collision", "asset", "collision", M, false, ""),
    ("set_device_settings", "device", "settings", A, false, ""),
    ("bulk_set_device_settings", "device", "settings", M, false, "bulk_* is retired from the tool surface"),
    ("set_creative_device_fields", "device", "settings", M, false, "listed in the throttle set; superseded by Epic device tools"),
    ("set_verse_editable", "verse", "editable", A, false, ""),
    ("wire_verse_device_ref", "verse", "editable", A, false, ""),
    ("wire_verse_device_array", "verse", "editable", A, false, ""),
    ("wire_verse_prop_assets", "verse", "editable", A, false, ""),
    ("wire_player_spawners", "verse", "editable", M, false, ""),
    ("patch_verse_array_entry", "verse", "editable", A, false, ""),
    ("resize_verse_array_field", "verse", "editable", M, false, "replaces the array with fresh defaults; prior contents are lost"),
    ("set_verse_texture_icon", "verse", "editable", M, false, ""),
    ("set_currency_config_entries", "verse", "editable", M, false, ""),
    ("setup_verse_device", "verse", "editable", M, false, "retired from the tool surface; still registered"),
    ("bulk_set_verse_editables", "verse", "editable", M, false, "bulk_* is retired"),
    ("bulk_wire_verse_device", "verse", "editable", M, false, "bulk_* is retired"),
    ("rename_asset", "asset", "exists", A, false, "self-inverting; pair the revert with fixup_redirectors"),
    ("duplicate_asset", "asset", "exists", A, true, ""),
    ("import_asset", "asset", "exists", A, true, ""),
    ("create_folder", "asset", "exists", N, true, "an empty content folder is harmless and UEFN forgets it on reload"),
    ("delete_asset", "asset", "exists", N, false, "one unreferenced project asset; not restorable"),
    ("delete_project_folder", "asset", "exists", N, false, "user-asked folder unit after Lore drop; not restorable"),
    ("delete_directory", "asset", "exists", N, false, "refused by the listener — recorded as a blocked attempt"),
    ("export_asset", "asset", "", N, false, "writes outside the project; nothing in the project changes"),
    ("fixup_redirectors", "asset", "", N, false, ""),
    ("create_material", "material", "exists", A, true, "silently deletes an existing asset at the path — see ADR 0002"),
    ("create_material_instance", "material", "exists", A, true, "silently deletes an existing asset at the path — see ADR 0002"),
    ("duplicate_material", "material", "exists", A, true, "silently deletes an existing asset at the destination — see ADR 0002"),
    ("set_material_instance_scalar", "material", "param", A, false, ""),
    ("set_material_instance_vector", "material", "param", A, false, ""),
    ("set_material_instance_texture", "material", "param", A, false, ""),
    ("set_material_flags", "material", "flags", M, false, ""),
    ("assign_material_to_mesh", "material", "slot", M, false, ""),
    ("add_material_expression", "material", "graph", M, false, ""),
    ("delete_material_expression", "material", "graph", M, false, ""),
    ("clear_material_expressions", "material", "graph", M, false, ""),
    ("set_material_expression_property", "material", "graph", M, false, ""),
    ("connect_material_nodes", "material", "graph", M, false, ""),
    ("disconnect_material_nodes", "material", "graph", M, false, ""),
    ("connect_material_output", "material", "graph", M, false, ""),
    ("layout_material_expressions", "material", "graph", M, false, "cosmetic node layout only"),
    ("recompile_material", "material", "", N, false, ""),
    ("create_niagara_system", "niagara", "exists", A, true, ""),
    ("create_niagara_mesh", "niagara", "exists", A, true, ""),
    ("add_niagara_emitter", "niagara", "graph", M, false, ""),
    ("add_niagara_module", "niagara", "graph", M, false, ""),
    ("add_niagara_renderer", "niagara", "graph", M, false, ""),
    ("set_niagara_module_parameter", "niagara", "param", M, false, ""),
    ("set_niagara_component_parameter", "niagara", "param", M, false, ""),
    ("finalize_niagara_system", "niagara", "", M, false, ""),
    ("control_niagara_actor", "niagara", "", N, false, "runtime playback control, not a project change"),
    ("create_widget_blueprint", "umg", "exists", A, true, ""),
    ("add_widget_to_tree", "umg", "tree", M, false, ""),
    ("remove_widget_from_tree", "umg", "tree", M, false, ""),
    ("set_widget_property", "umg", "props", M, false, ""),
    ("add_widget_binding", "umg", "bindings", M, false, ""),
    ("remove_widget_binding", "umg", "bindings", M, false, ""),
    ("build_widget_tree", "umg", "tree", M, false, ""),
    ("set_widget_slot", "umg", "tree", M, false, ""),
    ("set_named_slot_content", "umg", "tree", M, false, ""),
    ("create_widget_animation", "umg", "animations", M, false, ""),
    ("bind_widget_animation", "umg", "animations", M, false, ""),
    ("add_animation_keys", "umg", "animations", M, false, ""),
    ("add_verse_field", "umg", "fields", M, false, ""),
    ("edit_verse_field", "umg", "fields", M, false, ""),
    ("remove_verse_field", "umg", "fields", M, false, ""),
    ("duplicate_verse_field", "umg", "fields", M, false, ""),
    ("bind_verse_field", "umg", "bindings", M, false, ""),
    ("bind_widget_event", "umg", "bindings", M, false, ""),
    ("create_data_table", "datatable", "exists", A, true, ""),
    ("fill_data_table_from_json", "datatable", "rows", M, false, "replaces every row and saves; a row read-back is lossy, so this is never auto-reverted"),
    ("fill_data_table_from_csv", "datatable", "rows", M, false, "replaces every row and saves; a row read-back is lossy, so this is never auto-reverted"),
    ("create_entity", "entity", "exists", M, true, ""),
    ("duplicate_entity", "entity", "exists", M, true, ""),
    ("destroy_entity", "entity", "exists", N, false, "irreversible and not covered by the actor delete refusal"),
    ("rename_entity", "entity", "label", M, false, ""),
    ("set_entity_transform", "entity", "transform", M, false, ""),
    ("set_entity_parent", "entity", "attach", M, false, ""),
    ("add_entity_component", "entity", "components", M, false, ""),
    ("remove_entity_component", "entity", "components", M, false, ""),
    ("set_entity_component_property", "entity", "props", M, false, ""),
    ("create_prefab_from_entities", "entity", "exists", M, true, ""),
    ("create_empty_prefab", "entity", "exists", A, true, ""),
    ("duplicate_prefab", "entity", "exists", A, true, ""),
    ("instantiate_prefab", "entity", "exists", M, true, ""),
    ("convert_actors_to_entities", "entity", "exists", N, false, "documented one-way conversion"),
    ("create_ik_rig_asset", "asset", "exists", A, true, ""),
    ("create_ik_retargeter_asset", "asset", "exists", A, true, ""),
    ("set_retarget_root", "asset", "props", M, false, ""),
    ("add_retarget_chains", "asset", "chains", M, false, ""),
    ("remove_retarget_chains", "asset", "chains", M, false, ""),
    ("auto_map_retarget_chains", "asset", "chains", M, false, ""),
    ("retarget_animation", "asset", "exists", M, true, ""),
    ("retarget_animation_pipeline", "asset", "exists", M, true, ""),
    ("add_skeleton_socket", "asset", "sockets", M, false, ""),
    ("remove_skeleton_socket", "asset", "sockets", M, false, ""),
    ("pcg_generate", "world", "", A, true, ""),
    ("terrain_generate", "world", "", A, true, ""),
    ("terrain_remove_generated", "world", "", M, false, ""),
    ("foliage_scatter", "world", "", A, true, ""),
    ("foliage_clear_generated", "world", "", M, false, ""),
    ("landscape_create", "world", "exists", A, true, ""),
    ("landscape_rename", "world", "label", M, false, ""),
    ("landscape_sculpt", "world", "", M, false, ""),
    ("area_create", "world", "exists", A, true, ""),
    ("blockout_layout", "world", "exists", A, true, ""),
    ("revision_check_in", "world", "", N, false, "saves dirty packages and pushes them to the remote; a pushed change is not undone here"),
    ("revision_sync", "world", "", N, false, "pulls the remote into the island and reloads the map"),
    ("ducky_revert_creation", "other", "exists", N, false, "the change journal's undo of a creation; never callable by an agent"),
];

/// `_OPAQUE`.
#[rustfmt::skip]
const OPAQUE: &[(&str, &str, &str, &str, bool, &str)] = &[
    ("execute_python", "world", "opaque", A, true, "arbitrary Python in the editor; only a snapshot diff can say what it did"),
    ("exec_console_command", "world", "opaque", A, true, "fire-and-forget console command with no result"),
    ("batch_commands", "other", "", M, false, "runs several commands in one call; retired from the tool surface"),
];

/// `READ_COMMANDS`: commands that cannot change project state.
#[rustfmt::skip]
pub const READ_COMMANDS: &[&str] = &[
    "actor_state_diff", "actor_state_snapshot", "area_list", "blockout_list_presets",
    "check_area_clear", "data_table_capabilities", "describe_class", "describe_commands",
    "device_graph_snapshot", "does_asset_exist", "find_clear_area", "foliage_get_stats",
    "foliage_list_sources", "get_actor_bone_transform", "get_actor_bounds",
    "get_actor_properties", "get_actors_in_radius", "get_all_actors", "get_asset_info",
    "get_data_table_info", "get_data_table_rows", "get_dependencies", "get_device_settings",
    "get_editor_log", "get_editor_stats", "get_entity_component_property", "get_entity_info",
    "get_fort_actor_info", "get_ground_z", "get_level_bounds", "get_level_info", "get_log",
    "get_material_expression_info", "get_material_info", "get_memory_ledger", "get_niagara_component_info",
    "get_niagara_system_info", "get_project_info", "get_referencers", "get_selected_actors",
    "get_selected_assets", "get_selected_entities", "get_static_mesh_info", "get_verse_api",
    "get_verse_editables", "get_viewport_camera", "get_widget_blueprint_info",
    "landscape_get_info", "landscape_list", "list_actor_classes", "list_actor_components",
    "list_assets", "list_creative_devices", "list_data_tables", "list_entities",
    "list_fort_actors", "list_material_expressions", "list_niagara_systems",
    "list_niagara_user_parameters", "list_scene_component_classes", "list_subsystems",
    "list_uefn_material_expression_classes", "list_verse_devices", "list_verse_modules",
    "list_verse_property_hashes", "list_verse_reference_types", "list_verse_fields",
    "list_widget_animations", "list_widget_bindings", "list_widget_blueprints",
    "list_widget_classes", "list_named_slots", "list_bindable_properties", "list_verse_field_types",
    "get_widget_class_info",
    "listener_traffic", "measure_distance", "niagara_capabilities", "pcg_get_graph_info",
    "ping", "revision_conflicts", "revision_status", "revision_targets", "scene_graph_capabilities",
    "search_assets", "search_unreal_api",
    "search_verse_digest", "session_status", "status", "terrain_get_info", "umg_capabilities",
    "validate_uefn_asset", "worldgen_capabilities",
    "get_npc_definition_info", "list_npc_definitions", "npc_author_capabilities",
    "focus_selected", "open_asset_in_uefn", "play_in_editor", "move_player_pawn", "select_actors",
    "select_entities", "set_viewport_camera", "stop_pie", "render_trim", "take_high_res_screenshot",
    "reload_listener", "shutdown",
    "save_all_dirty", "save_asset", "save_current_level", "save_directory",
];

const UNKNOWN_NOTE: &str = "a plugin command Ducky cannot model — record an inverse via _ducky or api.changeset.record";
const READ_PREFIXES: &[&str] = &["get_", "list_", "search_", "find_", "describe_", "inspect_", "read_", "query_"];

fn spec(command: &str, mutates: &'static str, revertable: &'static str, note: &'static str) -> OpSpec {
    OpSpec { command: command.to_string(), mutates, kind: "other", slot: "", revertable, creates: false, note }
}

/// `classify`: unknown commands are opaque unless named like a read.
pub fn classify(command: &str) -> OpSpec {
    let name = command.trim();
    for (table, mutates) in [(MUTATIONS, MUT_WRITE), (OPAQUE, MUT_OPAQUE)] {
        if let Some(&(c, kind, slot, revertable, creates, note)) = table.iter().find(|row| row.0 == name) {
            return OpSpec { command: c.to_string(), mutates, kind, slot, revertable, creates, note };
        }
    }
    if READ_COMMANDS.contains(&name) {
        return spec(name, MUT_READ, N, "");
    }
    if READ_PREFIXES.iter().any(|p| name.starts_with(p)) || name.ends_with("_capabilities") {
        return spec(name, MUT_READ, N, "classified by name; not in the table");
    }
    spec(name, MUT_OPAQUE, M, UNKNOWN_NOTE)
}

/// `usable_ident`: a real id, or "" for an all-zero GUID.
pub fn usable_ident(value: &str) -> String {
    let text = value.trim();
    let compact: String = text.chars().filter(|c| !matches!(c, '{' | '}' | '-')).collect();
    if compact.is_empty() || compact.chars().all(|c| c == '0') {
        return String::new();
    }
    text.to_string()
}

/// `slot_path`: `uefn://actor/<id>/transform`.
pub fn slot_path(kind: &str, ident: &str, facet: &str, program: &str) -> String {
    let prog = Some(program.trim()).filter(|p| !p.is_empty()).unwrap_or("uefn");
    let target = ident.trim().replace('\\', "/");
    let target = Some(target.trim_matches('/')).filter(|t| !t.is_empty()).unwrap_or("unknown");
    let kind = if kind.is_empty() { "other" } else { kind };
    let facet = facet.trim_matches('/');
    if facet.is_empty() {
        format!("{prog}://{kind}/{target}")
    } else {
        format!("{prog}://{kind}/{target}/{facet}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_as_python_does() {
        let spawn = classify("spawn_actor");
        assert_eq!((spawn.mutates, spawn.kind, spawn.slot, spawn.revertable, spawn.creates), (MUT_WRITE, "actor", "exists", A, true));
        assert_eq!(classify("execute_python").mutates, MUT_OPAQUE);
        assert_eq!(classify("save_asset").mutates, MUT_READ);
        assert_eq!(classify("list_npc_things").note, "classified by name; not in the table");
        assert_eq!(classify("plugin_capabilities").mutates, MUT_READ);
        let unknown = classify("frobnicate");
        assert_eq!((unknown.mutates, unknown.revertable, unknown.note), (MUT_OPAQUE, M, UNKNOWN_NOTE));
    }

    #[test]
    fn slots_and_ids() {
        assert_eq!(usable_ident("{00000000-0000-0000-0000-000000000000}"), "");
        assert_eq!(usable_ident(" ab12 "), "ab12");
        assert_eq!(slot_path("actor", "/Game/A\\B/", "transform", ""), "uefn://actor/Game/A/B/transform");
        assert_eq!(slot_path("", "", "", "blender"), "blender://other/unknown");
    }
}

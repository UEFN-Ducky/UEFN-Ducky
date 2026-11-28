//! An agent never changes what the other PC is editing (`backend/bridge/island_locks.py`).
//!
//! UEFN locks an actor's (or an asset's) file on the Lore server once it is modified, until
//! the check-in. Before a mutating command goes out, `Listener::lock_refusal` looks up its targets in
//! the island watch's lock list (`island_watch::others_locks`); only when another owner
//! holds locks does one `revision_targets` read ask the listener which file each target
//! lives in. Anything unknown (no island, no lock list, an older listener) lets it through.

use serde_json::Value;

use crate::verse_editor::island_watch::norm_path;

/// Params that name what a mutating command changes.
const TARGET_KEYS: &[&str] = &[
    "actor_path", "actor_paths", "child_path", "manager_path", "asset_path", "old_path", "material_path",
    "material_instance_path", "system_path", "widget_path", "data_table_path", "directory",
];

/// Commands whose generic keys would name something they only read.
fn keys_of(command: &str) -> &'static [&'static str] {
    match command {
        "assign_material_to_mesh" => &["actor_path"],
        "add_entity_component" | "export_asset" | "control_niagara_actor" => &[],
        "landscape_rename" | "landscape_sculpt" => &["actor_path", "label"],
        _ => TARGET_KEYS,
    }
}

/// `editor_ops.READ_COMMANDS` that no read prefix covers.
const READS: &[&str] = &[
    "actor_state_diff", "actor_state_snapshot", "area_list", "blockout_list_presets", "check_area_clear",
    "device_graph_snapshot", "does_asset_exist", "foliage_get_stats", "foliage_list_sources", "landscape_get_info",
    "landscape_list", "listener_traffic", "measure_distance", "pcg_get_graph_info", "ping", "revision_conflicts",
    "revision_status", "revision_targets", "session_status", "status", "terrain_get_info", "validate_uefn_asset",
    "focus_selected", "open_asset_in_uefn", "play_in_editor", "move_player_pawn", "select_actors", "select_entities",
    "set_viewport_camera", "stop_pie", "render_trim", "take_high_res_screenshot", "reload_listener", "shutdown",
    "save_all_dirty", "save_asset", "save_current_level", "save_directory",
];
const READ_PREFIXES: &[&str] = &["get_", "list_", "search_", "find_", "describe_", "inspect_", "read_", "query_"];

/// `editor_ops` commands that bring something new into existence: nothing to hold yet.
const CREATES: &[&str] = &[
    "spawn_actor", "spawn_actor_batch", "duplicate_actor", "spawn_layout", "duplicate_asset", "import_asset",
    "create_folder", "create_material", "create_material_instance", "duplicate_material", "create_niagara_system",
    "create_niagara_mesh", "create_widget_blueprint", "create_data_table", "create_entity", "duplicate_entity",
    "create_prefab_from_entities", "create_empty_prefab", "duplicate_prefab", "instantiate_prefab", "create_ik_rig_asset",
    "create_ik_retargeter_asset", "retarget_animation", "retarget_animation_pipeline", "pcg_generate", "terrain_generate",
    "foliage_scatter", "landscape_create", "area_create", "blockout_layout", "execute_python", "exec_console_command",
];

/// `_guarded`: a command that changes something already there.
pub fn guarded(command: &str) -> bool {
    let name = command.trim();
    let read = READS.contains(&name) || READ_PREFIXES.iter().any(|p| name.starts_with(p)) || name.ends_with("_capabilities");
    !read && !CREATES.contains(&name)
}

/// Actor paths/labels and asset/folder paths this command would change, in order.
pub fn targets(command: &str, params: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in keys_of(command) {
        let value = &params[*key];
        let items = value.as_array().map(|a| a.iter().collect()).unwrap_or_else(|| vec![value]);
        for item in items.into_iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            if !out.iter().any(|seen| seen == item) {
                out.push(item.to_string());
            }
        }
    }
    out
}

pub fn message(label: &str, owner: &str, more: usize) -> String {
    let owner = if owner.is_empty() { "someone else" } else { owner };
    let mut text = format!("{label} is being edited on the other PC by {owner}: pick something else or wait");
    if more > 0 {
        text += &format!(" ({more} more of its targets {} locked too)", if more == 1 { "is" } else { "are" });
    }
    text
}

/// Who else holds `path` (a file, or any file under a folder).
fn owner_of(path: &str, locks: &serde_json::Map<String, Value>) -> Option<String> {
    let word = |owner: &Value| owner.as_str().unwrap_or_default().to_string();
    if let Some(owner) = locks.get(path) {
        return Some(word(owner));
    }
    let prefix = format!("{}/", path.trim_end_matches('/'));
    locks.iter().find(|(locked, _)| locked.starts_with(&prefix)).map(|(_, owner)| word(owner))
}

/// Which locked targets `resolved` (`{ident: {file, label}}`, the listener's
/// `revision_targets`) names: the refusal, or "" for none.
pub fn refusal_for(idents: &[String], locks: &serde_json::Map<String, Value>, resolved: &Value) -> String {
    let hits: Vec<(String, String)> = idents
        .iter()
        .filter_map(|ident| {
            let info = &resolved[ident.as_str()];
            let file = info["file"].as_str().filter(|f| !f.is_empty())?;
            let owner = owner_of(&norm_path(file), locks)?;
            let label = info["label"].as_str().filter(|l| !l.is_empty()).unwrap_or(ident);
            Some((label.to_string(), owner))
        })
        .collect();
    hits.first().map_or_else(String::new, |(label, owner)| message(label, owner, hits.len() - 1))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn targets_read_the_changed_params_only() {
        assert_eq!(targets("align_actors", &json!({"actor_paths": ["A", "B", "A"], "axis": "x"})), ["A", "B"]);
        assert_eq!(targets("wire_verse_device_ref", &json!({"actor_path": "Dev", "target_path": "Other"})), ["Dev"]);
        assert_eq!(targets("assign_material_to_mesh", &json!({"actor_path": "Cube", "material_path": "/I/M"})), ["Cube"]);
        assert!(targets("export_asset", &json!({"asset_path": "/I/M"})).is_empty());
    }

    #[test]
    fn reads_and_creations_are_never_guarded() {
        assert!(guarded("set_actor_transform") && guarded("delete_actors") && guarded("some_plugin_op"));
        assert!(!guarded("get_actor_properties") && !guarded("spawn_actor") && !guarded("save_asset") && !guarded("umg_capabilities"));
    }

    #[test]
    fn the_first_locked_target_is_named_and_the_rest_counted() {
        let cube = std::env::temp_dir().join("Isle").join("Content").join("A.uasset").to_string_lossy().into_owned();
        let folder = std::env::temp_dir().join("Isle").join("Content").to_string_lossy().into_owned();
        let locks = json!({norm_path(&cube): "Mich ou"});
        let locks = locks.as_object().unwrap();
        let resolved = json!({"A": {"file": cube, "label": "VerifyCube"}, "F": {"file": folder, "label": "Content"}, "Gone": {}});
        let idents = ["A", "F", "Gone"].map(String::from);
        assert_eq!(refusal_for(&idents, locks, &resolved), "VerifyCube is being edited on the other PC by Mich ou: pick something else or wait (1 more of its targets is locked too)");
        assert_eq!(refusal_for(&idents[2..], locks, &resolved), "");
    }
}

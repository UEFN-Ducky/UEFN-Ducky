//! The turn's guards against a looping model (`backend/agent/runner.py`): the same call
//! again with the same answer, the same question again, and more than one heavy editor
//! tool a step.

use std::collections::HashMap;

use serde_json::Value;

use crate::store::pyjson;

/// A call may run again until this many earlier ones gave the same answer.
pub const MAX_IDENTICAL_RESULT_CALLS: usize = 2;
/// Identical calls a turn, even when their answers differ.
pub const MAX_SIGNATURE_CALLS: usize = 4;
/// Steps in a row whose every call was blocked end the turn.
pub const MAX_BLOCKED_STEPS: usize = 3;
/// Model calls one turn may make before it ends.
pub const MAX_STEPS: i64 = 200;
/// The answer to a call the chat's permissions refuse.
pub const REFUSED_BY_SETTING: &str = "Refused: this chat's permissions never allow this tool. Do not call it again; use another tool or tell the person what you need.";
/// The answer to a call that needs approval where no card can be shown.
pub const NO_APPROVAL_CARD: &str = "Refused: this tool needs the person's approval and no approval card can be shown here. Do not call it again; tell the person what you would do instead.";

pub fn step_cap_message() -> String {
    format!("I stopped here: this turn reached its limit of {MAX_STEPS} steps. Tell me how you'd like me to go on.")
}
/// Heavy editor tools a step (`bridge/serial.py`'s `HEAVY_MCP_TOOLS`).
pub const MAX_HEAVY_TOOLS_PER_STEP: usize = 1;

/// `bridge.serial.BUSY_HINT`.
pub const BUSY_HINT: &str = "Listener busy — another editor command is still running. \
Call only ONE heavy editor tool per assistant message; wait for its result before the next. \
Never os.walk Fortnite/AppData from execute_python.";

/// `bridge.serial.HEAVY_MCP_TOOLS`.
pub const HEAVY_MCP_TOOLS: &[&str] = &[
    "inspect_verse_device", "get_verse_editables", "list_verse_property_hashes", "wire_verse_device_ref", "wire_verse_device_array",
    "wire_verse_prop_assets", "set_verse_editable", "wire_player_spawners", "resize_verse_array", "patch_verse_array_entry",
    "set_verse_texture_icon", "set_currency_config_entries", "spawn_actor", "delete_actors", "duplicate_actor", "set_actor_transform",
    "set_actor_properties", "set_actor_label", "set_actor_folder", "set_actor_tags", "attach_actor", "snap_actor_to_ground",
    "snap_actor_to_grid", "align_actors", "distribute_actors", "save_current_level", "save_all_dirty", "revision_push", "revision_pull",
    "set_creative_device_fields", "set_device_settings", "inspect_creative_device", "create_material", "create_material_instance",
    "duplicate_material", "connect_material_nodes", "disconnect_material_nodes", "connect_material_output", "set_material_instance_scalar",
    "set_material_instance_vector", "set_material_instance_texture", "recompile_material", "assign_material_to_mesh",
    "add_material_expression", "delete_material_expression", "clear_material_expressions", "set_material_expression_property",
    "set_material_flags", "layout_material_expressions", "create_niagara_system", "create_niagara_mesh", "add_niagara_emitter",
    "add_niagara_module", "add_niagara_renderer", "set_niagara_module_parameter", "finalize_niagara_system",
    "set_niagara_component_parameter", "control_niagara_actor", "create_widget_blueprint", "add_widget_to_tree", "remove_widget_from_tree",
    "set_widget_property", "add_widget_binding", "remove_widget_binding", "build_widget_tree", "set_widget_slot", "set_named_slot_content",
    "create_widget_animation", "bind_widget_animation", "add_animation_keys", "add_verse_field", "bind_verse_field", "bind_widget_event",
    "get_widget_blueprint_info", "fill_data_table_from_json", "fill_data_table_from_csv", "create_data_table", "rename_asset",
    "delete_asset", "duplicate_asset", "save_asset", "import_asset", "export_asset", "fixup_redirectors", "save_directory",
    "create_folder", "create_ik_rig_asset", "create_ik_retargeter_asset", "set_retarget_root", "add_retarget_chains",
    "remove_retarget_chains", "auto_map_retarget_chains", "retarget_animation", "retarget_animation_pipeline", "add_skeleton_socket",
    "remove_skeleton_socket", "pcg_generate", "terrain_generate", "terrain_remove_generated", "foliage_scatter",
    "foliage_clear_generated", "landscape_sculpt", "exec_console_command", "take_high_res_screenshot", "play_in_editor", "stop_pie",
    "set_object_property", "set_viewport_camera", "execute_python", "ai_generate_python", "reload_listener",
];

const READONLY_PREFIXES: &[&str] = &[
    "ping", "get_", "list_", "search_", "find_", "inspect_", "describe_", "does_", "workspace_list_", "workspace_read_",
    "workspace_editor_get_", "ducky_get_", "ducky_list_", "ducky_read_", "ducky_terminal_read_", "project_memory_list",
    "project_memory_get", "ducky_memory_overview", "uefn_skill", "skill_read_subskill", "skill_search", "ik_retarget_capabilities",
];

pub fn is_heavy(name: &str) -> bool {
    HEAVY_MCP_TOOLS.contains(&name)
}

/// A read: an identical call is only redundant while nothing changed in between.
pub fn is_readonly(name: &str) -> bool {
    READONLY_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// `toolsets.effective_tool_name`: the inner tool of a `ducky_call_tool`.
pub fn effective_name(name: &str, arguments: &Value) -> String {
    let name = name.trim();
    if name != "ducky_call_tool" {
        return name.to_string();
    }
    let inner = arguments.get("name").filter(|v| pyjson::truthy(v)).map(pyjson::pystr).unwrap_or_default();
    let inner = inner.trim();
    if inner.is_empty() { name.to_string() } else { inner.to_string() }
}

/// `_call_signature`: the name and the arguments as `json.dumps(sort_keys=True)` writes them.
pub fn call_signature(name: &str, arguments: &Value) -> String {
    let args = if pyjson::truthy(arguments) { arguments.clone() } else { Value::Object(Default::default()) };
    format!("{name}\0{}", pyjson::dumps_ascii(&pyjson::sorted(&args)))
}

pub fn repeat_message(name: &str, count: usize) -> String {
    format!(
        "Repeated-call guard: `{name}` was already called {count}× this turn with identical \
arguments and returned the same result, so this call was blocked. Retrying it will not \
change anything. Do one of these instead: take a different concrete action, change the \
arguments if you need different data, or reply to the user with what you already have. \
If you were polling for the listener/editor to come online, it will not on its own — stop \
polling and proceed. If the blocker is something only the user can do (open or add a \
project, press a dialog, approve a change), call `ducky_ask_user` once and end the turn."
    )
}

pub fn looping_stop_message(name: &str) -> String {
    format!(
        "I stopped here: I kept repeating `{name}` and it kept giving the same answer, so going \
on would only cost time. Tell me what to change or how you'd like me to go on."
    )
}

/// Each call signature's answers so far this turn.
#[derive(Default)]
pub struct Executed(HashMap<String, Vec<String>>);

impl Executed {
    /// True when this call must not run again.
    pub fn blocks(&self, sig: &str) -> (bool, usize) {
        let prior = self.0.get(sig).map(Vec::as_slice).unwrap_or_default();
        let tail = &prior[prior.len().saturating_sub(MAX_IDENTICAL_RESULT_CALLS)..];
        let identical = prior.len() >= MAX_IDENTICAL_RESULT_CALLS && tail.iter().all(|answer| *answer == tail[0]);
        (identical || prior.len() >= MAX_SIGNATURE_CALLS, prior.len())
    }

    /// `note_executed_call`: a change that worked resets every other call's history.
    pub fn note(&mut self, sig: &str, llm_content: &str, ok: bool, readonly: bool) {
        if ok && !readonly {
            let own = self.0.remove(sig);
            self.0.clear();
            if let Some(own) = own {
                self.0.insert(sig.to_string(), own);
            }
        }
        self.0.entry(sig.to_string()).or_default().push(llm_content.to_string());
    }
}

/// The turn's last answered `ducky_ask_user`: asking again before any tool worked since
/// gets that answer back.
#[derive(Default)]
pub struct AskedAlready {
    answer: String,
    worked_since: bool,
}

impl AskedAlready {
    pub fn blocks(&self, name: &str) -> bool {
        name == "ducky_ask_user" && !self.answer.is_empty() && !self.worked_since
    }

    pub fn note(&mut self, name: &str, ok: bool, llm_content: &str) {
        if name == "ducky_ask_user" && ok {
            self.answer = llm_content.to_string();
            self.worked_since = false;
        } else if ok {
            self.worked_since = true;
        }
    }

    pub fn message(&self) -> String {
        let answer: String = self.answer.trim().chars().take(600).collect();
        format!(
            "Not asked again: the person already answered a question in this turn and no tool has \
worked since. Their answer: {answer} Use that answer. If something \
keeps failing (a file you cannot open, a tool that errors), stop and tell the person what it is."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_same_answer_twice_blocks_the_third_call() {
        let mut seen = Executed::default();
        let sig = call_signature("ping", &json!({"b": 1, "a": "é"}));
        assert_eq!(sig, "ping\0{\"a\": \"\\u00e9\", \"b\": 1}");
        seen.note(&sig, "same", true, true);
        assert!(!seen.blocks(&sig).0);
        seen.note(&sig, "same", true, true);
        assert_eq!(seen.blocks(&sig), (true, 2));
        // A change that worked lets the read run again; its own history stays.
        let write = call_signature("workspace_write_file", &json!({}));
        seen.note(&write, "ok", true, false);
        assert!(!seen.blocks(&sig).0);
        assert_eq!(seen.blocks(&write).1, 1);
    }

    #[test]
    fn a_second_question_before_any_work_gets_the_answer() {
        let mut asked = AskedAlready::default();
        asked.note("ducky_ask_user", true, " yes ");
        assert!(asked.blocks("ducky_ask_user") && asked.message().contains("Their answer: yes Use"));
        asked.note("workspace_read_file", true, "");
        assert!(!asked.blocks("ducky_ask_user"));
        assert_eq!(effective_name("ducky_call_tool", &json!({"name": " x "})), "x");
        assert!(is_readonly("ducky_get_status") && !is_readonly("workspace_write_file") && is_heavy("spawn_actor"));
    }
}

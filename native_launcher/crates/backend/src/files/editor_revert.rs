//! Undo of one editor change (`journal._revert_editor`, `plugin_revert`): the recorded
//! inverse steps, the deletes of what it created, or an inverse made from the wire it
//! set, sent to UEFN's listener or to the plugin that drives the program.
//!
//! ponytail: a `ducky_revert_creation` without `restore_command` in its params is not
//! looked up in the run it undid (Python searches `reverts_run_id`); it reads as manual.

use std::collections::{HashMap, VecDeque};

use serde_json::{json, Value};

use super::editor::Editor;
use crate::bridge::listener::BridgeError;
use crate::store::pyjson::{int, pystr, truthy};

fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

fn or(first: String, then: impl FnOnce() -> String) -> String {
    if first.is_empty() { then() } else { first }
}

/// `usable_ident`: an id that names something ("" for empty or all-zero GUIDs).
pub fn usable_ident(raw: &str) -> String {
    let raw = raw.trim();
    let bare: String = raw.chars().filter(|c| !matches!(c, '{' | '}' | '-')).collect();
    if bare.is_empty() || bare.chars().all(|c| c == '0') { String::new() } else { raw.to_string() }
}

/// `program_of_slot`: `file` for a project path, else its `program://` prefix (`uefn` bare).
pub fn program_of_slot(path: &str) -> String {
    match path.trim().split_once("://") {
        None => "file".into(),
        Some(("", _)) => "uefn".into(),
        Some((program, _)) => program.into(),
    }
}

pub fn program_of_entry(entry: &Value) -> String {
    or(s(&entry["editor"]["program"]), || program_of_slot(&s(&entry["path"])))
}

/// `programs_of_entries`: every program but files, once each.
pub fn programs_of(entries: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for program in entries.iter().map(program_of_entry) {
        if !program.is_empty() && program != "file" && !out.contains(&program) {
            out.push(program);
        }
    }
    out
}

fn command_of(entry: &Value) -> String {
    or(s(&entry["editor"]["command"]), || s(&entry["tool"]))
}

/// `entry_revert_key`: one slot per thing changed, so a run's writes of it undo together.
pub fn entry_revert_key(entry: &Value) -> String {
    let (spec, path) = (&entry["editor"], s(&entry["path"]));
    let params = &spec["params"];
    let prog = match path.split_once("://") {
        Some((p, _)) if !p.is_empty() => p.to_string(),
        _ => "uefn".into(),
    };
    let id = s(&params["id"]);
    if command_of(entry) == "ducky_revert_creation" && !id.is_empty() {
        return format!("uefn://actor/{id}/exists");
    }
    let field = s(&params["field"]).trim().to_string();
    if !field.is_empty() {
        return format!("{prog}://verse/{}/{field}", or(s(&params["actor_path"]), || "device".into()));
    }
    let Some((_, rest)) = path.split_once("://") else { return super::journal::file_revert_key(&path) };
    let target = s(&spec["targets"][0]["path"]);
    let parts: Vec<&str> = rest.split('/').collect();
    if target.is_empty() || !usable_ident(parts.get(1).copied().unwrap_or_default()).is_empty() {
        return path;
    }
    let kind = or(s(&spec["kind"]), || parts.first().map(|p| p.to_string()).filter(|p| !p.is_empty()).unwrap_or_else(|| "actor".into()));
    let facet = or(s(&spec["facet"]), || parts.get(2).map(|p| p.to_string()).unwrap_or_default());
    format!("{prog}://{kind}/{target}/{facet}")
}

/// `_is_creation_entry`: the change made something (an actor, an asset).
/// ponytail: `created` targets or a spawn; Python also reads the command's verb.
pub fn is_creation(entry: &Value) -> bool {
    entry["editor"]["created"].as_array().is_some_and(|c| !c.is_empty()) || command_of(entry) == "spawn_actor"
}

/// `_manual_row`: what the person undoes by hand.
pub fn manual_row(path: &str, newest: &Value, earliest: &Value) -> Value {
    let (spec, target) = (&earliest["editor"], &earliest["editor"]["targets"][0]);
    json!({
        "seq": int(&newest["seq"]),
        "path": path,
        "command": command_of(earliest),
        "label": or(s(&target["label"]), || or(s(&target["path"]), || s(&target["id"]))),
        "target": or(s(&target["id"]), || s(&target["path"])),
        "reason": or(s(&spec["reason"]), || s(&earliest["reason"])),
        "summary": s(&spec["summary"]),
    })
}

/// `_remap_params`: an actor re-spawned by this revert has a new name.
fn remap_params(params: &Value, remap: &HashMap<String, String>) -> Value {
    let mut out = params.clone();
    let swap = |v: &Value| v.as_str().and_then(|k| remap.get(k)).map(|n| json!(n)).unwrap_or_else(|| v.clone());
    if let Some(map) = out.as_object_mut() {
        for key in ["actor_path", "target_path", "child_path", "parent_path", "id"] {
            if let Some(v) = map.get_mut(key) {
                *v = swap(v);
            }
        }
        for key in ["target_paths", "actor_paths"] {
            if let Some(Value::Array(items)) = map.get_mut(key) {
                for v in items.iter_mut() {
                    *v = swap(v);
                }
            }
        }
    }
    out
}

/// `_spawned_ident`: the name of what `spawn_actor` made.
fn spawned_ident(result: &Value) -> String {
    let actor = &result["actor"];
    if actor.is_object() {
        return or(s(&actor["path"]), || or(s(&actor["actor_path"]), || s(&actor["id"])));
    }
    if actor.is_string() {
        return s(actor);
    }
    or(s(&result["path"]), || s(&result["actor_path"]))
}

/// `_synthesize_editor_inverse`: a wire with no recorded inverse is cleared.
fn synthesize_inverse(spec: &Value) -> Vec<Value> {
    let params = &spec["params"];
    if s(&params["actor_path"]).is_empty() || s(&params["field"]).is_empty() {
        return Vec::new();
    }
    let with = |command: &str, extra: Value| {
        let mut p = params.clone();
        p.as_object_mut().into_iter().for_each(|m| m.extend(extra.as_object().cloned().unwrap_or_default()));
        json!({"command": command, "params": p})
    };
    match s(&spec["command"]).as_str() {
        "wire_verse_device_array" => vec![with("wire_verse_device_array", json!({"target_paths": [], "replace": true}))],
        "wire_verse_prop_assets" => vec![with("wire_verse_prop_assets", json!({"asset_paths": []}))],
        "wire_verse_device_ref" | "set_verse_editable" => vec![with("set_verse_editable", json!({"value": null}))],
        _ => Vec::new(),
    }
}

fn actor_missing(message: &str) -> bool {
    message.to_lowercase().contains("actor not found")
}

/// `_revert_editor`: "reverted" or "manual". Offline: the program is closed, and the
/// caller stops reverting.
pub fn revert_editor(editor: &dyn Editor, earliest: &Value, remap: &mut HashMap<String, String>) -> Result<&'static str, BridgeError> {
    let spec = &earliest["editor"];
    let (tool, params) = (command_of(earliest), &spec["params"]);
    let mut steps: Vec<Value> = spec["inverse"].as_array().cloned().unwrap_or_default();
    let mut created: Vec<Value> = spec["created"].as_array().cloned().unwrap_or_default();
    let mut deleted_id = String::new();
    if tool == "ducky_revert_creation" {
        deleted_id = s(&params["id"]);
        let restore = s(&params["restore_command"]);
        if !restore.is_empty() {
            steps = vec![json!({"command": restore, "params": params["restore_params"].clone()})];
            created.clear();
        } else if steps.is_empty() {
            return Ok("manual");
        }
    }
    if steps.is_empty() && created.is_empty() {
        steps = synthesize_inverse(spec);
    }
    if steps.is_empty() && created.is_empty() {
        return Ok(if spec["revertable"] == "none" { "reverted" } else { "manual" });
    }
    let mut program = or(s(&spec["program"]), || program_of_slot(&s(&earliest["path"])));
    if program.is_empty() || program == "file" {
        program = "uefn".into();
    }
    if program != "uefn" {
        created.clear();
    }
    for target in &created {
        let id = or(s(&target["path"]), || or(usable_ident(&s(&target["id"])), || s(&target["label"])));
        let mut p = json!({"kind": or(s(&target["kind"]), || "actor".into()), "id": id, "guid": usable_ident(&s(&target["guid"]))});
        if !tool.is_empty() && params.is_object() {
            p["restore_command"] = json!(tool);
            p["restore_params"] = params.clone();
        }
        steps.push(json!({"command": "ducky_revert_creation", "params": p}));
    }
    let (mut queue, mut deferred) = (VecDeque::from(steps), false);
    while let Some(step) = queue.pop_front() {
        let command = s(&step["command"]);
        let p = remap_params(&step["params"], remap);
        let err = match editor.program_tool(&program, &command, p.clone()) {
            Ok(result) => {
                let made = spawned_ident(&result);
                if command == "spawn_actor" && !deleted_id.is_empty() && !made.is_empty() {
                    remap.insert(deleted_id.clone(), made);
                }
                continue;
            }
            Err(BridgeError::Offline(why)) => {
                let name = if program == "uefn" { "UEFN".to_string() } else { program.clone() };
                return Err(BridgeError::Offline(format!("open {name} to undo editor changes ({why})")));
            }
            Err(err) => err,
        };
        let message = err.message().to_string();
        if command == "ducky_revert_creation" && message.contains("still used by") && !queue.is_empty() && !deferred {
            deferred = true;
            queue.push_back(step);
            continue;
        }
        if matches!(command.as_str(), "wire_verse_device_ref" | "wire_verse_device_array") {
            let clear = json!({"actor_path": p["actor_path"], "field": p["field"], "value": null});
            match editor.program_tool(&program, "set_verse_editable", clear) {
                Ok(_) => continue,
                Err(again) if actor_missing(again.message()) => continue,
                Err(_) => {}
            }
        }
        if actor_missing(&message) {
            continue;
        }
        return Err(err);
    }
    Ok("reverted")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::editor::tests::StandIn;

    #[test]
    fn keys_programs_and_idents_read_as_pythons() {
        assert_eq!(usable_ident("{00000000-0000-0000-0000-000000000000}"), "");
        assert_eq!(usable_ident(" Cube_1 "), "Cube_1");
        assert_eq!(program_of_slot("blender://cube"), "blender");
        assert_eq!(program_of_slot("://x"), "uefn");
        assert_eq!(program_of_slot("Content/a.txt"), "file");
        let wired = json!({"path": "uefn://x", "editor": {"params": {"field": "Door", "actor_path": "Dev_1"}}});
        assert_eq!(entry_revert_key(&wired), "uefn://verse/Dev_1/Door");
        let undo = json!({"path": "uefn://actor/x/exists", "editor": {"command": "ducky_revert_creation", "params": {"id": "Cube_1"}}});
        assert_eq!(entry_revert_key(&undo), "uefn://actor/Cube_1/exists");
        let unnamed = json!({"path": "uefn://actor//transform", "editor": {"targets": [{"path": "Cube_1"}]}});
        assert_eq!(entry_revert_key(&unnamed), "uefn://actor/Cube_1/transform");
        assert_eq!(entry_revert_key(&json!({"path": "Content/Verse/a.verse"})), "Verse/a.verse");
        assert_eq!(programs_of(&[json!({"path": "a.txt"}), json!({"path": "uefn://a"}), json!({"path": "uefn://b"})]), ["uefn"]);
    }

    #[test]
    fn inverse_steps_run_created_things_go_and_wires_clear() {
        let ed = StandIn::default();
        let mut remap = HashMap::new();
        let moved = json!({"path": "uefn://actor/Cube_1/transform", "tool": "set_actor_transform",
            "editor": {"inverse": [{"command": "set_actor_transform", "params": {"actor_path": "Cube_1", "location": [0, 0, 0]}}]}});
        assert_eq!(revert_editor(&ed, &moved, &mut remap).unwrap(), "reverted");
        let spawned = json!({"path": "uefn://actor/Cube_2/exists", "tool": "spawn_actor", "editor": {"command": "spawn_actor", "params": {"x": 1}, "created": [{"path": "Cube_2"}]}});
        assert_eq!(revert_editor(&ed, &spawned, &mut remap).unwrap(), "reverted");
        let wired = json!({"path": "uefn://x", "editor": {"command": "wire_verse_device_ref", "params": {"actor_path": "Dev_1", "field": "Door"}}});
        assert_eq!(revert_editor(&ed, &wired, &mut remap).unwrap(), "reverted");
        assert_eq!(revert_editor(&ed, &json!({"path": "uefn://x", "editor": {"command": "paint"}}), &mut remap).unwrap(), "manual");
        let calls = ed.calls.lock().unwrap().clone();
        assert!(calls[0].starts_with("set_actor_transform {\"actor_path\":\"Cube_1\""), "{calls:?}");
        assert!(calls[1].starts_with("ducky_revert_creation {\"kind\":\"actor\",\"id\":\"Cube_2\",\"guid\":\"\",\"restore_command\":\"spawn_actor\""), "{calls:?}");
        assert_eq!(calls[2], "set_verse_editable {\"actor_path\":\"Dev_1\",\"field\":\"Door\",\"value\":null}");
        // Redo of that delete spawns it again, and later steps follow its new name.
        let redo = json!({"path": "uefn://actor/Cube_2/exists", "editor": {"command": "ducky_revert_creation", "params": {"id": "Cube_2", "restore_command": "spawn_actor", "restore_params": {"x": 1}}}});
        assert_eq!(revert_editor(&ed, &redo, &mut remap).unwrap(), "reverted");
        assert_eq!(remap["Cube_2"], "Spawned_2");
        let closed = StandIn { offline: true, ..StandIn::default() };
        let err = revert_editor(&closed, &moved, &mut remap).unwrap_err();
        assert!(matches!(&err, BridgeError::Offline(m) if m.starts_with("open UEFN to undo editor changes")), "{err:?}");
        let gone = StandIn { refuse: vec![("set_actor_transform".into(), "Actor not found: Cube_1".into())], ..StandIn::default() };
        assert_eq!(revert_editor(&gone, &moved, &mut remap).unwrap(), "reverted");
    }
}

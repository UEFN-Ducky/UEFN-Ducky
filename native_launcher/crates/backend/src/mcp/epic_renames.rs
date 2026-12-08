//! Epic UEFN MCP names that 44.00 changed (`backend/mcp_plugins/epic_renames.py`).
//!
//! UEFN 44.00 (Dec 5 2026) renamed `VerseToolset.VerseToolset` to
//! `SolarisEditor.VerseSourceEditorSubsystem` (`Grep` became `SearchFiles`; `Copy` and `Move`
//! take `DestinationPath` for `DestPath`) and moved the classic-device tools of
//! `ValkyrieFortniteToolset.DeviceToolset` to `CreativeDeviceTools.CreativeDeviceSubsystem`
//! with the same arguments, and folded `ValkyrieToolset.EntityToolset` / `PrefabToolset` into
//! `EntityEditor.SceneGraphEditorSubsystem` (`FindEntities` became `ListEntities`). Agents and
//! skills still send the old names and 44.00 refuses
//! them, so [`rename_epic_call`] rewrites such a call before it goes out. Tools removed with
//! no same-shape replacement get [`removed_tool_hint`] after Epic's "not found".

use serde_json::{Map, Value};

use crate::store::pyjson::pystr;

pub const VERSE_SOURCE: &str = "SolarisEditor.VerseSourceEditorSubsystem";
pub const CREATIVE_DEVICES: &str = "CreativeDeviceTools.CreativeDeviceSubsystem";
const LEVEL: &str = "EditorToolset.LevelToolset";
const OBJECT: &str = "EditorToolset.ObjectToolset";
const SCENE_GRAPH: &str = "EntityEditor.SceneGraphEditorSubsystem";
const PYTHON_SCRIPTING: &str = "editor_toolset.toolsets.python_scripting.PythonScriptingTools";
pub const CANVAS: &str = "CanvasToolset.CanvasToolset";
pub const CANVAS_CARDS: &str = "CanvasToolset.CanvasCardToolset";

/// Epic's own CanvasCardWorkflowSkill names these in snake_case; 44.00 MCP registers PascalCase.
fn canvas_alias(toolset: &str) -> Option<&'static str> {
    match toolset {
        "canvas_toolset" => Some(CANVAS),
        "canvas_card_toolset" => Some(CANVAS_CARDS),
        _ => None,
    }
}

const OLD_VERSE: [&str; 2] = ["VerseToolset.VerseToolset", "ValkyrieToolset.VerseToolset"];
const OLD_DEVICES: [&str; 2] = ["ValkyrieFortniteToolset.DeviceToolset", "ValkyrieToolset.DeviceToolset"];
const MOVED_DEVICE_TOOLS: [&str; 8] = [
    "ListDeviceAssets",
    "ListClassicDeviceOptions",
    "GetClassicDeviceOptionValues",
    "SetClassicDeviceOption",
    "GetBindingOptions",
    "ListEventBindings",
    "AddEventBinding",
    "RemoveEventBinding",
];

const OLD_SCENE: [&str; 2] = ["ValkyrieToolset.EntityToolset", "ValkyrieToolset.PrefabToolset"];
/// Entity / Prefab tools 44.00's Scene Graph subsystem has under the same name.
const SCENE_SAME: [&str; 19] = [
    "AddComponent",
    "CreateEntity",
    "DeleteEntity",
    "GetComponents",
    "GetEntityTransform",
    "ListComponentClasses",
    "ListEntityClasses",
    "RemoveComponent",
    "RenameEntity",
    "ReparentEntity",
    "SetEntityTransform",
    "ApplyPrefabEdits",
    "BreakPrefabInstance",
    "CreatePrefab",
    "CreatePrefabFromEntities",
    "GetPrefab",
    "GetPrefabForEntity",
    "GetPrefabOverrides",
    "ResetPrefabInstance",
];

/// `_SCENE_TOOLS`: the 44.00 name of an Entity / Prefab tool, None when it has none.
fn scene_tool(tool: &str) -> Option<&str> {
    if tool == "FindEntities" {
        Some("ListEntities")
    } else if SCENE_SAME.contains(&tool) {
        Some(tool)
    } else {
        None
    }
}

fn verse_tool(tool: &str) -> &str {
    if tool == "Grep" { "SearchFiles" } else { tool }
}

fn verse_arg(key: &str) -> Option<&'static str> {
    match key {
        "destPath" => Some("destinationPath"),
        "DestPath" => Some("DestinationPath"),
        _ => None,
    }
}

fn text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => pystr(other),
    }
}

/// `_split`: (toolset, tool, qualified); a lone `tool_name` may be `Toolset.Tool`.
fn split(args: &Map<String, Value>) -> (String, String, bool) {
    let toolset = text(args.get("toolset_name"));
    let tool = text(args.get("tool_name"));
    if toolset.is_empty() {
        if let Some((set, leaf)) = tool.rsplit_once('.') {
            return (set.to_string(), leaf.to_string(), true);
        }
    }
    (toolset, tool, false)
}

/// `_rename_keys`: the arguments with `DestPath` keys renamed in place; anything else as it is.
fn rename_keys(arguments: Value) -> Value {
    let Some(object) = arguments.as_object() else { return arguments };
    if !object.keys().any(|key| verse_arg(key).is_some()) {
        return arguments;
    }
    Value::Object(object.iter().map(|(key, value)| (verse_arg(key).map_or_else(|| key.clone(), str::to_string), value.clone())).collect())
}

/// `_as_object`: JSON text that holds an object, as that object (44.00: "Expected object parameter: arguments").
fn as_object(arguments: &Value) -> Value {
    match arguments {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed) if parsed.is_object() => parsed,
            _ => arguments.clone(),
        },
        other => other.clone(),
    }
}

/// `rename_epic_call`: `call_tool` arguments as 44.00 takes them: 43.x toolset, tool and argument
/// names in 44.00's, `tool_name` short with its toolset in `toolset_name` (44.00 answers "Tool
/// 'Toolset.Tool' not found" otherwise) and `arguments` an object, not JSON text.
pub fn rename_epic_call(args: &Value) -> Value {
    let Some(object) = args.as_object() else { return args.clone() };
    let (mut toolset, mut tool, _qualified) = split(object);
    if !toolset.is_empty() {
        if let Some(short) = tool.strip_prefix(&format!("{toolset}.")) {
            tool = short.to_string();
        }
    }
    let mut arguments = object.get("arguments").map(as_object);
    if OLD_VERSE.contains(&toolset.as_str()) || toolset == VERSE_SOURCE {
        toolset = VERSE_SOURCE.to_string();
        tool = verse_tool(&tool).to_string();
        arguments = arguments.map(rename_keys);
    } else if OLD_DEVICES.contains(&toolset.as_str()) && MOVED_DEVICE_TOOLS.contains(&tool.as_str()) {
        toolset = CREATIVE_DEVICES.to_string();
    } else if let Some(renamed) = OLD_SCENE.contains(&toolset.as_str()).then(|| scene_tool(&tool)).flatten() {
        let renamed = renamed.to_string();
        toolset = SCENE_GRAPH.to_string();
        tool = renamed;
    } else if let Some(canonical) = canvas_alias(&toolset) {
        toolset = canonical.to_string();
    }
    let mut out = object.clone();
    if !toolset.is_empty() {
        out.insert("toolset_name".into(), Value::String(toolset));
    }
    if !tool.is_empty() || object.contains_key("tool_name") {
        out.insert("tool_name".into(), Value::String(tool));
    }
    if let Some(arguments) = arguments {
        out.insert("arguments".into(), arguments);
    }
    Value::Object(out)
}

fn read_options() -> String {
    format!(
        "read a classic device's options with {CREATIVE_DEVICES}.ListClassicDeviceOptions, any other property (a Verse device's \
         settings are on its Script sub-object) with {OBJECT}.GetProperties"
    )
}

fn execute_python() -> String {
    format!(
        "run Python with {PYTHON_SCRIPTING}.execute_python (read_me first): the script's last expression is the result, print \
         goes to the Output Log, and `await call_tool(\"Toolset.Tool\", **kwargs)` calls a tool"
    )
}

/// `removed_tool_hint`: what to call instead of a tool or toolset 44.00 removed, "" when it is not one.
pub fn removed_tool_hint(args: &Value) -> String {
    let Some(object) = args.as_object() else { return String::new() };
    let (toolset, tool, _qualified) = split(object);
    let instead = match tool.replace('_', "").to_lowercase().as_str() {
        "placedevice" => format!("place the device with {LEVEL}.AddToSceneFromAsset (assetPath from {CREATIVE_DEVICES}.ListDeviceAssets, name, xform with translation)"),
        "listdeviceproperties" | "getdeviceproperties" => read_options(),
        "setdeviceproperty" => format!(
            "set a classic device's option with {CREATIVE_DEVICES}.SetClassicDeviceOption, any other property (a Verse device's \
             settings are on its Script sub-object) with {OBJECT}.SetProperties"
        ),
        "executetoolscript" => execute_python(),
        "getexecutionenvironment" => format!("read {PYTHON_SCRIPTING}.read_me"),
        "getcomponentproperty" => format!("read it with {OBJECT}.GetProperties on the component (handles from {SCENE_GRAPH}.GetComponents)"),
        "setcomponentproperty" => {
            format!("set it with {OBJECT}.SetProperties on the component (values as JSON text; handles from {SCENE_GRAPH}.GetComponents)")
        }
        "listcomponentproperties" => format!("list them with {OBJECT}.ListProperties on the component"),
        _ => match toolset.as_str() {
            "editor_toolset.toolsets.programmatic.ProgrammaticToolset" => execute_python(),
            "ValkyrieToolset.EntityToolset" | "ValkyrieToolset.PrefabToolset" => format!("use {SCENE_GRAPH}"),
            _ => return String::new(),
        },
    };
    let gone = if !toolset.is_empty() && !tool.is_empty() { format!("{toolset}.{tool}") } else if tool.is_empty() { toolset } else { tool };
    format!("{gone} was removed in UEFN 44.00: {instead}.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn old_verse_and_device_calls_go_out_in_44_names() {
        let out = rename_epic_call(&json!({"toolset_name": "VerseToolset.VerseToolset", "tool_name": "Move", "arguments": {"sourcePath": "/a.verse", "destPath": "/b.verse"}}));
        assert_eq!(out, json!({"toolset_name": VERSE_SOURCE, "tool_name": "Move", "arguments": {"sourcePath": "/a.verse", "destinationPath": "/b.verse"}}));
        let grep = rename_epic_call(&json!({"tool_name": "VerseToolset.VerseToolset.Grep", "arguments": "{\"pattern\": \"x\"}"}));
        assert_eq!(grep, json!({"tool_name": "SearchFiles", "arguments": {"pattern": "x"}, "toolset_name": VERSE_SOURCE}));
        let doubled = rename_epic_call(&json!({"toolset_name": "EditorToolset.LevelToolset", "tool_name": "EditorToolset.LevelToolset.FindActors"}));
        assert_eq!(doubled, json!({"toolset_name": "EditorToolset.LevelToolset", "tool_name": "FindActors"}));
        let device = rename_epic_call(&json!({"toolset_name": "ValkyrieFortniteToolset.DeviceToolset", "tool_name": "SetClassicDeviceOption", "arguments": {}}));
        assert_eq!(device["toolset_name"], CREATIVE_DEVICES);
        let found = rename_epic_call(&json!({"toolset_name": "ValkyrieToolset.EntityToolset", "tool_name": "FindEntities", "arguments": {}}));
        assert_eq!((found["toolset_name"].as_str(), found["tool_name"].as_str()), (Some(SCENE_GRAPH), Some("ListEntities")));
        let property = json!({"toolset_name": "ValkyrieToolset.EntityToolset", "tool_name": "SetComponentProperty", "arguments": {}});
        assert_eq!(rename_epic_call(&property), property);
        assert!(removed_tool_hint(&property).contains("ObjectToolset.SetProperties"));
        let placed = json!({"toolset_name": "ValkyrieFortniteToolset.DeviceToolset", "tool_name": "PlaceDevice", "arguments": {}});
        assert_eq!(rename_epic_call(&placed), placed);
        assert!(removed_tool_hint(&placed).contains("AddToSceneFromAsset"));
        assert_eq!(removed_tool_hint(&json!({"toolset_name": "EditorToolset.LevelToolset", "tool_name": "AddToSceneFromAsset"})), "");
        let cards = rename_epic_call(&json!({"tool_name": "canvas_card_toolset.ListCards", "arguments": "{\"canvasPath\": \"\"}"}));
        assert_eq!(cards, json!({"toolset_name": CANVAS_CARDS, "tool_name": "ListCards", "arguments": {"canvasPath": ""}}));
        let canvas = rename_epic_call(&json!({"toolset_name": "canvas_toolset", "tool_name": "CreateCanvas", "arguments": {"name": "A", "path": "/P"}}));
        assert_eq!(canvas["toolset_name"], CANVAS);
    }
}

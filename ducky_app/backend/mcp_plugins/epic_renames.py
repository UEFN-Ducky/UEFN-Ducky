"""Epic UEFN MCP names that 44.00 changed: old calls sent the new way, removed tools named.

UEFN 44.00 (Dec 5 2026) renamed ``VerseToolset.VerseToolset`` to
``SolarisEditor.VerseSourceEditorSubsystem`` (``Grep`` became ``SearchFiles``; ``Copy`` and
``Move`` take ``DestinationPath`` for ``DestPath``) and moved the classic-device tools of
``ValkyrieFortniteToolset.DeviceToolset`` to ``CreativeDeviceTools.CreativeDeviceSubsystem``
with the same arguments, and folded ``ValkyrieToolset.EntityToolset`` / ``PrefabToolset`` into
``EntityEditor.SceneGraphEditorSubsystem`` (``FindEntities`` became ``ListEntities``). Agents and skills still send the old names, and 44.00 refuses them,
unknown arguments included, so ``rename_epic_call`` rewrites such a call before it goes out. It
also sends every call the way 44.00 takes it (short ``tool_name``, ``arguments`` an object).

Tools 44.00 removed with no same-shape replacement (``PlaceDevice``, the generic device
property tools, the component property tools, ``ProgrammaticToolset``) are not guessed at: Epic answers "not found" and
``removed_tool_hint`` names what to call instead. Rust: ``src/mcp/epic_renames.rs``.
"""

from __future__ import annotations

import json
from typing import Any

VERSE_SOURCE = "SolarisEditor.VerseSourceEditorSubsystem"
CREATIVE_DEVICES = "CreativeDeviceTools.CreativeDeviceSubsystem"
LEVEL = "EditorToolset.LevelToolset"
OBJECT = "EditorToolset.ObjectToolset"
SCENE_GRAPH = "EntityEditor.SceneGraphEditorSubsystem"
PYTHON_SCRIPTING = "editor_toolset.toolsets.python_scripting.PythonScriptingTools"
CANVAS = "CanvasToolset.CanvasToolset"
CANVAS_CARDS = "CanvasToolset.CanvasCardToolset"

# Epic's own CanvasCardWorkflowSkill names these in snake_case; 44.00 MCP registers PascalCase.
_CANVAS_ALIASES = {
    "canvas_toolset": CANVAS,
    "canvas_card_toolset": CANVAS_CARDS,
}

_OLD_VERSE = frozenset({"VerseToolset.VerseToolset", "ValkyrieToolset.VerseToolset"})
_OLD_DEVICES = frozenset({"ValkyrieFortniteToolset.DeviceToolset", "ValkyrieToolset.DeviceToolset"})
_MOVED_DEVICE_TOOLS = frozenset({
    "ListDeviceAssets",
    "ListClassicDeviceOptions",
    "GetClassicDeviceOptionValues",
    "SetClassicDeviceOption",
    "GetBindingOptions",
    "ListEventBindings",
    "AddEventBinding",
    "RemoveEventBinding",
})
_OLD_SCENE = frozenset({"ValkyrieToolset.EntityToolset", "ValkyrieToolset.PrefabToolset"})
# Entity / Prefab tools 44.00's Scene Graph subsystem has under the same name (or renamed).
_SCENE_TOOLS = {
    **{name: name for name in (
        "AddComponent", "CreateEntity", "DeleteEntity", "GetComponents", "GetEntityTransform",
        "ListComponentClasses", "ListEntityClasses", "RemoveComponent", "RenameEntity", "ReparentEntity",
        "SetEntityTransform", "ApplyPrefabEdits", "BreakPrefabInstance", "CreatePrefab",
        "CreatePrefabFromEntities", "GetPrefab", "GetPrefabForEntity", "GetPrefabOverrides",
        "ResetPrefabInstance",
    )},
    "FindEntities": "ListEntities",
}
_VERSE_TOOLS = {"Grep": "SearchFiles"}
_VERSE_ARGS = {"destPath": "destinationPath", "DestPath": "DestinationPath"}

_READ_OPTIONS = (
    f"read a classic device's options with {CREATIVE_DEVICES}.ListClassicDeviceOptions, "
    f"any other property (a Verse device's settings are on its Script sub-object) with {OBJECT}.GetProperties"
)
_SET_OPTION = (
    f"set a classic device's option with {CREATIVE_DEVICES}.SetClassicDeviceOption, "
    f"any other property (a Verse device's settings are on its Script sub-object) with {OBJECT}.SetProperties"
)
_EXECUTE_PYTHON = (
    f"run Python with {PYTHON_SCRIPTING}.execute_python (read_me first): the script's last "
    "expression is the result, print goes to the Output Log, and "
    "`await call_tool(\"Toolset.Tool\", **kwargs)` calls a tool"
)
# Folded tool name (case and underscores dropped) -> what 44.00 has instead.
_REMOVED_TOOLS = {
    "placedevice": (
        f"place the device with {LEVEL}.AddToSceneFromAsset (assetPath from "
        f"{CREATIVE_DEVICES}.ListDeviceAssets, name, xform with translation)"
    ),
    "listdeviceproperties": _READ_OPTIONS,
    "getdeviceproperties": _READ_OPTIONS,
    "setdeviceproperty": _SET_OPTION,
    "executetoolscript": _EXECUTE_PYTHON,
    "getexecutionenvironment": f"read {PYTHON_SCRIPTING}.read_me",
    "getcomponentproperty": (
        f"read it with {OBJECT}.GetProperties on the component (handles from {SCENE_GRAPH}.GetComponents)"
    ),
    "setcomponentproperty": (
        f"set it with {OBJECT}.SetProperties on the component (values as JSON text; handles from "
        f"{SCENE_GRAPH}.GetComponents)"
    ),
    "listcomponentproperties": f"list them with {OBJECT}.ListProperties on the component",
}
_REMOVED_TOOLSETS = {
    "editor_toolset.toolsets.programmatic.ProgrammaticToolset": _EXECUTE_PYTHON,
    "ValkyrieToolset.EntityToolset": f"use {SCENE_GRAPH}",
    "ValkyrieToolset.PrefabToolset": f"use {SCENE_GRAPH}",
}


def _split(args: dict[str, Any]) -> tuple[str, str, bool]:
    """(toolset, tool, qualified): a lone ``tool_name`` may be ``Toolset.Tool``."""
    toolset = str(args.get("toolset_name") or "")
    tool = str(args.get("tool_name") or "")
    if not toolset and "." in tool:
        toolset, tool = tool.rsplit(".", 1)
        return toolset, tool, True
    return toolset, tool, False


def _rename_keys(arguments: Any) -> Any:
    """The arguments with ``DestPath`` keys renamed in place; anything else as it is."""
    if not isinstance(arguments, dict) or not any(key in _VERSE_ARGS for key in arguments):
        return arguments
    return {_VERSE_ARGS.get(key, key): value for key, value in arguments.items()}


def _as_object(arguments: Any) -> Any:
    """JSON text that holds an object, as that object (44.00: "Expected object parameter: arguments")."""
    if not isinstance(arguments, str):
        return arguments
    try:
        parsed = json.loads(arguments)
    except ValueError:
        return arguments
    return parsed if isinstance(parsed, dict) else arguments


def rename_epic_call(args: Any) -> Any:
    """``call_tool`` arguments as 44.00 takes them: 43.x toolset, tool and argument names in
    44.00's, ``tool_name`` short with its toolset in ``toolset_name`` (44.00 answers "Tool
    'Toolset.Tool' not found" otherwise) and ``arguments`` an object, not JSON text."""
    if not isinstance(args, dict):
        return args
    toolset, tool, _qualified = _split(args)
    if toolset and tool.startswith(toolset + "."):
        tool = tool[len(toolset) + 1:]
    arguments = _as_object(args.get("arguments"))
    if toolset in _OLD_VERSE or toolset == VERSE_SOURCE:
        toolset, tool = VERSE_SOURCE, _VERSE_TOOLS.get(tool, tool)
        arguments = _rename_keys(arguments)
    elif toolset in _OLD_DEVICES and tool in _MOVED_DEVICE_TOOLS:
        toolset = CREATIVE_DEVICES
    elif toolset in _OLD_SCENE and tool in _SCENE_TOOLS:
        toolset, tool = SCENE_GRAPH, _SCENE_TOOLS[tool]
    elif toolset in _CANVAS_ALIASES:
        toolset = _CANVAS_ALIASES[toolset]
    out = dict(args)
    if toolset:
        out["toolset_name"] = toolset
    if tool or "tool_name" in args:
        out["tool_name"] = tool
    if "arguments" in args:
        out["arguments"] = arguments
    return args if out == args else out


def removed_tool_hint(args: Any) -> str:
    """What to call instead of a tool or toolset 44.00 removed, "" when it is not one."""
    if not isinstance(args, dict):
        return ""
    toolset, tool, _qualified = _split(args)
    instead = _REMOVED_TOOLS.get(tool.replace("_", "").lower()) or _REMOVED_TOOLSETS.get(toolset, "")
    if not instead:
        return ""
    gone = f"{toolset}.{tool}" if toolset and tool else (tool or toolset)
    return f"{gone} was removed in UEFN 44.00: {instead}."

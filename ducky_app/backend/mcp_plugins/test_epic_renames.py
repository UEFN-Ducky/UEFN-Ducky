"""43.x Epic MCP names go out in 44.00's; removed tools get a hint naming what replaced them."""

from __future__ import annotations

import json

from backend.mcp_plugins.epic_array_set import expand_epic_call
from backend.mcp_plugins.epic_renames import (
    CANVAS,
    CANVAS_CARDS,
    CREATIVE_DEVICES,
    VERSE_SOURCE,
    removed_tool_hint,
    rename_epic_call,
)


def test_an_old_verse_move_goes_to_the_44_toolset_with_destination_path() -> None:
    args = {"toolset_name": "VerseToolset.VerseToolset", "tool_name": "Move",
            "arguments": {"sourcePath": "/I/a.verse", "destPath": "/I/b.verse"}}
    assert rename_epic_call(args) == {"toolset_name": VERSE_SOURCE, "tool_name": "Move",
                                      "arguments": {"sourcePath": "/I/a.verse", "destinationPath": "/I/b.verse"}}
    assert args["toolset_name"] == "VerseToolset.VerseToolset"  # the caller's dict is left alone


def test_grep_is_search_files_and_json_arguments_become_an_object() -> None:
    # Live 44.00 (Dec 8 2026): "Expected object parameter: arguments" for JSON text, and
    # "Tool 'Toolset.Tool' not found" for a qualified tool_name.
    out = rename_epic_call({"tool_name": "VerseToolset.VerseToolset.Grep", "arguments": json.dumps({"pattern": "x"})})
    assert out == {"tool_name": "SearchFiles", "arguments": {"pattern": "x"}, "toolset_name": VERSE_SOURCE}
    copied = rename_epic_call({"toolset_name": VERSE_SOURCE, "tool_name": "Copy",
                               "arguments": json.dumps({"SourcePath": "/a", "DestPath": "/b"})})
    assert copied["arguments"] == {"SourcePath": "/a", "DestinationPath": "/b"}


def test_every_call_is_sent_the_way_44_takes_it() -> None:
    qualified = rename_epic_call({"tool_name": "EditorToolset.LevelToolset.FindActors", "arguments": "{}"})
    assert qualified == {"toolset_name": "EditorToolset.LevelToolset", "tool_name": "FindActors", "arguments": {}}
    doubled = rename_epic_call({"toolset_name": "EditorToolset.LevelToolset", "tool_name": "EditorToolset.LevelToolset.FindActors"})
    assert doubled == {"toolset_name": "EditorToolset.LevelToolset", "tool_name": "FindActors"}
    plain = {"tool_name": "list_toolsets", "arguments": "not json"}
    assert rename_epic_call(plain) is plain  # a top-level tool; text that is no object stays for Epic to refuse


def test_moved_device_tools_change_toolset_only() -> None:
    args = {"toolset_name": "ValkyrieFortniteToolset.DeviceToolset", "tool_name": "SetClassicDeviceOption",
            "arguments": {"DevicePath": "/x", "OptionName": "Visible in Game", "Value": "False"}}
    assert rename_epic_call(args) == {**args, "toolset_name": CREATIVE_DEVICES}


def test_removed_and_current_calls_are_sent_as_they_are() -> None:
    placed = {"toolset_name": "ValkyrieFortniteToolset.DeviceToolset", "tool_name": "PlaceDevice", "arguments": {}}
    assert rename_epic_call(placed) is placed
    level = {"toolset_name": "EditorToolset.LevelToolset", "tool_name": "AddToSceneFromAsset", "arguments": {}}
    assert rename_epic_call(level) is level
    assert expand_epic_call("call_tool", {**placed})[0] == placed


def test_removed_tools_name_their_replacement() -> None:
    placed = removed_tool_hint({"toolset_name": "ValkyrieFortniteToolset.DeviceToolset", "tool_name": "PlaceDevice"})
    assert placed.startswith("ValkyrieFortniteToolset.DeviceToolset.PlaceDevice was removed in UEFN 44.00")
    assert "EditorToolset.LevelToolset.AddToSceneFromAsset" in placed
    assert "SetClassicDeviceOption" in removed_tool_hint({"tool_name": "Devices.SetDeviceProperty"})
    assert "execute_python" in removed_tool_hint({"tool_name": "execute_tool_script"})
    assert "SceneGraphEditorSubsystem" in removed_tool_hint({"toolset_name": "ValkyrieToolset.EntityToolset", "tool_name": "X"})
    assert removed_tool_hint({"toolset_name": "EditorToolset.LevelToolset", "tool_name": "AddToSceneFromAsset"}) == ""
    assert removed_tool_hint("not a dict") == ""


def test_old_entity_and_prefab_calls_go_to_the_scene_graph_subsystem() -> None:
    found = rename_epic_call({"toolset_name": "ValkyrieToolset.EntityToolset", "tool_name": "FindEntities", "arguments": {}})
    assert (found["toolset_name"], found["tool_name"]) == ("EntityEditor.SceneGraphEditorSubsystem", "ListEntities")
    prefab = rename_epic_call({"tool_name": "ValkyrieToolset.PrefabToolset.GetPrefab", "arguments": {}})
    assert (prefab["toolset_name"], prefab["tool_name"]) == ("EntityEditor.SceneGraphEditorSubsystem", "GetPrefab")
    # Component properties moved to ObjectToolset with other arguments: sent as they are, then a hint.
    prop = {"toolset_name": "ValkyrieToolset.EntityToolset", "tool_name": "SetComponentProperty", "arguments": {}}
    assert rename_epic_call(prop) is prop
    assert "EditorToolset.ObjectToolset.SetProperties" in removed_tool_hint(prop)


def test_a_verse_build_in_its_own_toolset_is_heavy() -> None:
    from backend.mcp_plugins.epic import epic_tool_heavy

    assert epic_tool_heavy("call_tool", {"toolset_name": "SolarisEditor.VerseSourceEditorSubsystem", "tool_name": "BuildAll"})
    assert not epic_tool_heavy("call_tool", {"toolset_name": "SolarisEditor.VerseSourceEditorSubsystem", "tool_name": "ReadFile"})


def test_canvas_snake_case_aliases_rewrite_to_44_toolsets() -> None:
    cards = rename_epic_call({"tool_name": "canvas_card_toolset.ListCards", "arguments": '{"canvasPath": ""}'})
    assert cards == {"toolset_name": CANVAS_CARDS, "tool_name": "ListCards", "arguments": {"canvasPath": ""}}
    canvas = rename_epic_call({"toolset_name": "canvas_toolset", "tool_name": "CreateCanvas", "arguments": {"name": "A", "path": "/P"}})
    assert canvas == {"toolset_name": CANVAS, "tool_name": "CreateCanvas", "arguments": {"name": "A", "path": "/P"}}


def test_canvas_runs_are_heavy_and_billed_and_export_graph_is_read_only() -> None:
    from backend.bridge.call_limits import canvas_billed_no_answer_message
    from backend.mcp_plugins.epic import epic_tool_heavy, epic_tool_mutating, is_canvas_billed_run

    assert epic_tool_heavy("call_tool", {"toolset_name": CANVAS_CARDS, "tool_name": "RunCard"})
    assert epic_tool_heavy("call_tool", {"tool_name": "canvas_card_toolset.RefineCard"})
    assert epic_tool_heavy("call_tool", {"toolset_name": CANVAS_CARDS, "tool_name": "SaveCardToContent"})
    assert epic_tool_heavy("call_tool", {"toolset_name": CANVAS, "tool_name": "Run"})
    assert not epic_tool_heavy("call_tool", {"toolset_name": "OtherToolset", "tool_name": "Run"})
    assert not epic_tool_heavy("call_tool", {"toolset_name": CANVAS_CARDS, "tool_name": "ListCards"})

    assert is_canvas_billed_run("call_tool", {"toolset_name": CANVAS_CARDS, "tool_name": "RunCard"})
    assert is_canvas_billed_run("call_tool", {"tool_name": "CanvasToolset.CanvasCardToolset.RefineCard"})
    assert is_canvas_billed_run("call_tool", {"toolset_name": CANVAS, "tool_name": "Run"})
    assert not is_canvas_billed_run("call_tool", {"toolset_name": CANVAS_CARDS, "tool_name": "SaveCardToContent"})
    assert not is_canvas_billed_run("call_tool", {"toolset_name": "OtherToolset", "tool_name": "Run"})

    assert not epic_tool_mutating("call_tool", {"toolset_name": CANVAS, "tool_name": "ExportGraph"})
    assert not epic_tool_mutating("call_tool", {"tool_name": "CanvasToolset.CanvasToolset.ExportGraph"})
    assert epic_tool_mutating("call_tool", {"toolset_name": CANVAS_CARDS, "tool_name": "RunCard"})

    msg = canvas_billed_no_answer_message("unreal__call_tool", 300.0)
    assert "Do NOT rerun" in msg and "ListCards" in msg and "GetItemResult" in msg

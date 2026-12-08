"""Plugin and Epic tool results in the journal (``files/tool_record.rs``, through
``/__rs/files/tool_record``): Rust picks the same command, params and ``_ducky`` sidecar
that Python's ``tool_record.record_tool_result`` hands ``editor_record.record``."""

from __future__ import annotations

import json
import re
import uuid
from typing import Any

import pytest

_CASES = [
    ("ducky_call_tool", {"name": "x"}, ""),
    ("changeset_list", {}, ""),
    ("ducky_get_status", {}, ""),
    ("workspace_write_file", {"relative_path": "a.txt"}, ""),
    ("get_actors", {}, ""),
    ("spawn_actor", {"actor_path": "/x"}, ""),
    ("meshy_rig", {"model": "m", "note": "ünïcode " * 30}, "rigged " * 400),
    ("meshy_rig", {}, ""),
    ("ducky_create_plan", {"title": "t"}, '{"ok": true}'),
    ("blender_move", {"o": 1}, '{"message": "ok", "_ducky": {"program": "blender", "kind": "object"}}'),
    ("blender_move", {"o": 1}, '{"_ducky": "not a dict"}'),
    ("unreal__call_tool", {"tool_name": "GetLevelActors"}, ""),
    ("unreal__call_tool", {"tool_name": ""}, ""),
    ("unreal__call_tool", {"tool_name": "PlaceDevice", "arguments": {"label": "Btn"}},
     '{"actor_path": "/Game/L.L:Btn_1", "guid": "AB", "label": "Btn 1"}'),
    ("unreal__call_tool", {"tool_name": "CreateEntity", "arguments": {"entity_path": "/e"}}, "not json"),
    # UEFN 44 placement (result shape seen live, Dec 8 2026)
    ("unreal__call_tool", {"toolset_name": "EditorToolset.LevelToolset", "tool_name": "AddToSceneFromAsset",
                           "arguments": {"assetPath": "/CreativeCoreDevices/SetupAssets/PID_Device_Button.PID_Device_Button", "name": "Btn_Start"}},
     '{"returnValue":{"refPath":"/Isle/Isle.Isle:PersistentLevel.Device_Button_C_UAID_1"}}'),
    ("unreal__call_tool", {"toolset_name": "EditorToolset.LevelToolset", "tool_name": "AddToSceneFromClass", "arguments": {"name": "Crate"}}, "{}"),
    ("unreal__call_tool", {"tool_name": "SpawnActor", "arguments": {}}, "{}"),
    ("unreal__call_tool", {"tool_name": "execute_tool_script", "arguments": {"script": "print(1)"}}, ""),
    ("unreal__call_tool", {"tool_name": "execute_tool_script", "arguments": {"script": {"content": "x", "language": "py"}}}, ""),
    ("unreal__call_tool", {"tool_name": "execute_tool_script", "arguments": {"script": "  "}}, ""),
    ("unreal__call_tool", {"toolset_name": "editor_toolset.toolsets.python_scripting.PythonScriptingTools",
                           "tool_name": "execute_python", "arguments": {"script": {"content": "1", "language": "Python"}}}, '{"returnValue": "1"}'),
    ("unreal__call_tool", {"tool_name": "SetMaterialParam", "toolset_name": "Mat", "arguments": {"asset_path": " /M "}}, ""),
    ("unreal__call_tool", {"tool_name": "SetDeviceProperty", "arguments": {}}, '{"device": "D1"}'),
    ("unreal__call_tool", {"tool_name": "SetTransform", "toolset_name": "Level", "arguments": {}}, ""),
    ("unreal__call_tool", {"tool_name": "AddNiagara"}, ""),
    # UEFN 44 Canvas: ExportGraph is a read; Canvas mutations track canvasPath / destPath under kind=canvas.
    ("unreal__call_tool", {"toolset_name": "CanvasToolset.CanvasToolset", "tool_name": "ExportGraph", "arguments": {"canvasPath": "/Game/C.C"}}, "{}"),
    ("unreal__call_tool", {"toolset_name": "CanvasToolset.CanvasToolset", "tool_name": "CreateCanvas", "arguments": {"path": "/Game/Canvas", "name": "Hero"}}, '"/Game/Canvas/Hero.Hero"'),
    ("unreal__call_tool", {"toolset_name": "CanvasToolset.CanvasCardToolset", "tool_name": "SaveCardToContent", "arguments": {"canvasPath": "/Game/Canvas/Hero.Hero", "cardGuid": "G1", "destPath": "/Game/Props/Chair"}}, "[]"),
    ("unreal__call_tool", {"toolset_name": "CanvasToolset.CanvasCardToolset", "tool_name": "RunCard", "arguments": {"canvasPath": "/Game/Canvas/Hero.Hero", "cardGuid": "G1"}}, '{"status":"ok"}'),
]


def _python(name: str, args: dict[str, Any], text: str, run_id: str, monkeypatch: Any) -> Any:
    from backend.workspace import editor_record, tool_record

    seen: list[Any] = []

    def capture(command, params, body, *, ok):
        seen.append({"command": command, "params": dict(params or {}), "sidecar": body["_ducky"]})

    def sidecar(command, params, text_, *, ok):
        side = editor_record.extract_ducky(text_)
        if side:
            capture(command, params, {"_ducky": side}, ok=ok)
        return side

    monkeypatch.setattr(tool_record, "record", capture)
    monkeypatch.setattr(tool_record, "record_sidecar_text", sidecar)
    monkeypatch.setattr(tool_record, "current_writer", lambda **_kw: {"run_id": run_id})
    monkeypatch.setattr(tool_record, "_plugin_for_tool", lambda _n: "meshy")
    tool_record.record_tool_result(name, args, text, ok=True)
    assert len(seen) <= 1
    return seen[0] if seen else None


@pytest.mark.parametrize("name,args,text", _CASES, ids=lambda v: str(v)[:40])
def test_the_journal_row_is_python_s(rust_store, monkeypatch, name, args, text) -> None:
    run_id = uuid.uuid4().hex[:12]
    theirs = json.loads(json.dumps(_python(name, args, text, run_id, monkeypatch)))
    status, ours = rust_store.request("/__rs/files/tool_record",
                                      {"name": name, "args": args, "text": text, "run_id": run_id, "program": "meshy"})
    assert status == 200, ours
    assert ours == theirs, f"\nrust   {ours}\npython {theirs}"


def test_without_a_run_the_slot_is_numbered(rust_store, monkeypatch) -> None:
    theirs = _python("meshy_rig", {}, "", "", monkeypatch)
    status, ours = rust_store.request("/__rs/files/tool_record", {"name": "meshy_rig", "args": {}, "text": "", "run_id": "", "program": "meshy"})
    assert status == 200, ours
    norm = lambda row: json.loads(re.sub(r"user-\d+", "user-N", json.dumps(row)))  # noqa: E731
    assert norm(ours) == norm(theirs)
    assert "/user-" in ours["sidecar"]["slot"]

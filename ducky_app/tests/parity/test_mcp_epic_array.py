"""Epic instance-array writes and the POSIX login PATH, Rust's (``src/mcp/epic_array_set.rs``,
``src/mcp/login_path.rs``) against Python's ``backend.mcp_plugins.epic_array_set`` and
``login_path``. No Epic MCP runs; the home folder is a temp folder."""

from __future__ import annotations

import json
import os
import sys

import pytest

from backend.mcp_plugins import epic_array_set, epic_renames, login_path

from .test_bridge import _rust_backend

SCRIPT = "await execute_tool('SetProperties', {'values': {'perInstanceSMData': [1]}})"
CASES = [
    ("call_tool", {"tool_name": "SetProperties", "arguments": {"values": json.dumps({"perInstanceSMData": [{"a": 1}], "x": 2})}}),
    ("call_tool", {"tool_name": "EditorToolset.set_properties", "arguments": json.dumps({"values": {"PerInstanceSMCustomData": [1.5]}})}),
    ("call_tool", {"tool_name": "SetProperties", "arguments": {"values": {"perInstanceSMData": []}}}),
    ("call_tool", {"tool_name": "set_properties", "arguments": {"values": {"tags": ["a"]}}}),
    ("call_tool", {"tool_name": "execute_tool_script", "arguments": {"script": SCRIPT}}),
    ("call_tool", {"tool_name": "ExecuteToolScript", "arguments": json.dumps({"script": {"content": SCRIPT, "language": "Python"}})}),
    ("call_tool", {"tool_name": "execute_tool_script", "arguments": {"script": "print(1)"}}),
    ("call_tool", {"toolset_name": "editor_toolset.toolsets.python_scripting.PythonScriptingTools", "tool_name": "execute_python",
                   "arguments": {"script": {"content": "await call_tool('EditorToolset.ObjectToolset.SetProperties', values='{\"perInstanceSMData\": [1]}')", "language": "Python"}}}),
    ("call_tool", {"tool_name": "SetProperties", "arguments": "not json"}),
    ("list_toolsets", {"tool_name": "SetProperties", "arguments": {"values": {"perInstanceSMData": [1]}}}),
    # 44.00 renames (epic_renames): Verse toolset, Grep, DestPath, the moved device tools.
    ("call_tool", {"toolset_name": "VerseToolset.VerseToolset", "tool_name": "Move", "arguments": {"sourcePath": "/a", "destPath": "/b"}}),
    ("call_tool", {"tool_name": "VerseToolset.VerseToolset.Grep", "arguments": json.dumps({"Pattern": "é", "DestPath": "/b"})}),
    ("call_tool", {"toolset_name": "SolarisEditor.VerseSourceEditorSubsystem", "tool_name": "Copy", "arguments": "not json"}),
    ("call_tool", {"toolset_name": "ValkyrieFortniteToolset.DeviceToolset", "tool_name": "AddEventBinding", "arguments": {}}),
    ("call_tool", {"toolset_name": "ValkyrieFortniteToolset.DeviceToolset", "tool_name": "PlaceDevice", "arguments": {}}),
    ("call_tool", {"toolset_name": "ValkyrieToolset.EntityToolset", "tool_name": "FindEntities", "arguments": {"nameFilter": "x"}}),
    ("call_tool", {"tool_name": "ValkyrieToolset.PrefabToolset.CreatePrefab", "arguments": "{}"}),
    ("call_tool", {"toolset_name": "ValkyrieToolset.EntityToolset", "tool_name": "GetComponentProperty", "arguments": {}}),
]
HINTS = [
    {"toolset_name": "ValkyrieFortniteToolset.DeviceToolset", "tool_name": "PlaceDevice"},
    {"tool_name": "Devices.GetDeviceProperties"},
    {"tool_name": "set_device_property"},
    {"toolset_name": "editor_toolset.toolsets.programmatic.ProgrammaticToolset", "tool_name": "execute_tool_script"},
    {"toolset_name": "editor_toolset.toolsets.programmatic.ProgrammaticToolset", "tool_name": "other"},
    {"toolset_name": "ValkyrieToolset.PrefabToolset", "tool_name": "Spawn"},
    {"toolset_name": "ValkyrieToolset.EntityToolset", "tool_name": "SetComponentProperty"},
    {"tool_name": "list_component_properties"},
    {"toolset_name": "EditorToolset.LevelToolset", "tool_name": "AddToSceneFromAsset"},
    {},
    "text",
]


@pytest.fixture
def rust(monkeypatch, tmp_path):
    backend = _rust_backend(monkeypatch, tmp_path)
    yield lambda path, body: backend.request(path, body)[1]
    backend.close()


@pytest.mark.parametrize("mcp_tool,args", CASES)
def test_the_same_calls_go_to_unreal(rust, mcp_tool, args) -> None:
    assert rust("/__rs/mcp/epic_array", {"mcp_tool": mcp_tool, "args": args}) == epic_array_set.expand_epic_call(mcp_tool, args)


@pytest.mark.parametrize("args", HINTS)
def test_the_same_hint_for_a_removed_tool(rust, args) -> None:
    assert rust("/__rs/mcp/epic_removed_hint", {"args": args}) == epic_renames.removed_tool_hint(args)


@pytest.mark.skipif(sys.platform in ("win32", "darwin"), reason="the login PATH is Linux's (macOS reads a login shell)")
def test_the_login_path_is_the_same(rust, tmp_path) -> None:
    home = tmp_path / "home"
    for d in (".local/bin", ".nvm/versions/node/v9.1.0/bin", ".nvm/versions/node/v20.3.0/bin", "bin"):
        (home / d).mkdir(parents=True)
    base = os.pathsep.join(["/a", "/a", str(home / "bin")])
    block = {"command": "cmd", "args": ["/c", "sh.exe", "-c", "true"], "env": {"PATH": base}, "label": "x"}
    out = rust("/__rs/mcp/login_path", {"home": str(home), "path": base, "block": block})
    assert out["dirs"] == login_path.login_dirs(home)
    assert out["path"] == login_path.login_path(base, home)
    # Python's block uses the real home; compare what does not depend on it.
    py = login_path.posix_stdio_block(block)
    assert (out["block"]["command"], out["block"]["args"], out["block"]["label"]) == (py["command"], py["args"], py["label"])

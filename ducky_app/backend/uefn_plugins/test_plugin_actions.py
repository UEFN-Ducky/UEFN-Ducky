"""``@api.action``: one function is a tool, a panel call and a workflow node, and ``plugin.json``
follows the code."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from backend.uefn_plugins.plugin_host import plugin_actions as actions
from backend.uefn_plugins.plugin_host.api import _PluginApi
from backend.uefn_plugins.plugin_lint import lint_draft

SOURCE = '''"""Notes."""
from __future__ import annotations
from typing import Literal


def register(api) -> None:
    @api.action(read=True)
    def list(kind: str = "") -> dict:
        """List the notes, all of them or only one kind."""
        return {"ok": True, "kind": kind}

    @api.action(label="Move a note", destructive=True)
    def move(note: str, to: int = 1, fields: dict | None = None, way: Literal["up", "far down"] = "up", sure: bool = False) -> dict:
        """Move a note to another place in its list."""
        if to < 1:
            raise ValueError("Places start at 1.")
        return {"ok": True, "note": note, "to": to, "fields": fields, "way": way, "sure": sure}

    @api.action(name="notes_quiet", node=False, rpc=False)
    def anything() -> str:
        """A tool alone, with no node and no panel call."""
        return "plain"
'''


class _Api(_PluginApi):
    """Keeps what is registered instead of putting it on the servers."""

    def __init__(self) -> None:
        super().__init__("notes")
        self.tools: dict[str, Any] = {}
        self.rpcs: dict[str, Any] = {}
        self.nodes: dict[str, Any] = {}

    def tool(self, fn: Any = None, *, name: str | None = None, **_: Any) -> Any:
        return lambda func: self.tools.setdefault(name, func)

    def register_panel_rpc(self, name: str, fn: Any) -> None:
        self.rpcs[name] = fn

    def register_pipeline_node(self, node_type: str, handler: Any = None) -> Any:
        self.nodes[node_type] = handler


@pytest.fixture
def api() -> _Api:
    space: dict[str, Any] = {}
    exec(compile(SOURCE, "notes", "exec"), space)  # noqa: S102 - the sample above
    made = _Api()
    space["register"](made)
    return made


def test_one_function_is_a_tool_a_panel_call_and_a_node(api: _Api) -> None:
    assert sorted(api.tools) == ["notes_list", "notes_move", "notes_quiet"]
    assert sorted(api.rpcs) == ["list", "move"] and sorted(api.nodes) == ["notes.list", "notes.move"]
    want = {"ok": True, "note": "a", "to": 2, "fields": None, "way": "up", "sure": False}
    assert api.tools["notes_move"](note="a", to=2) == api.rpcs["move"](note="a", to=2) == want


def test_wrong_input_is_an_answer_never_a_crash(api: _Api) -> None:
    move = api.rpcs["move"]
    assert move() == {"ok": False, "error": "Give note."}
    assert move(note="a", to=0) == {"ok": False, "error": "Places start at 1."}
    assert "Unknown: where. It takes note, to," in move(note="a", where=3)["error"]


def test_a_node_reads_pins_then_settings_in_the_arguments_types(api: _Api) -> None:
    node = api.nodes["notes.move"]
    out = node({"inputs": {"note": "a", "to": ""}, "config": {"note": "b", "to": "3", "fields": '{"x": 1}', "sure": "true"}})
    assert (out["note"], out["to"], out["fields"], out["sure"]) == ("a", 3, {"x": 1}, True)
    assert out["result"]["to"] == 3
    assert node({"config": {"note": "a", "to": "many"}})["error"] == "to: 'many' is not a number value."
    assert node({})["ok"] is False


def test_the_tool_schema_has_the_functions_types(api: _Api) -> None:
    from mcp.server.fastmcp.tools.base import Tool

    schema = Tool.from_function(api.tools["notes_move"], name="notes_move").parameters
    assert schema["required"] == ["note"] and schema["properties"]["way"]["enum"] == ["up", "far down"]


def _draft(tmp_path: Path, source: str = SOURCE, **manifest: Any) -> Path:
    root = tmp_path / "notes"
    (root / "backend").mkdir(parents=True, exist_ok=True)
    (root / "skills" / "notes").mkdir(parents=True, exist_ok=True)
    (root / "backend" / "__init__.py").write_text(source, encoding="utf-8")
    (root / "skills" / "notes" / "SKILL.md").write_text("---\nname: notes\ndescription: x\n---\n", encoding="utf-8")
    (root / "plugin.json").write_text(json.dumps({"id": "notes", "label": "Notes", **manifest}), encoding="utf-8")
    return root


def test_plugin_json_follows_the_code(tmp_path: Path) -> None:
    root = _draft(tmp_path)
    assert actions.sync_manifest(root, "notes") is True
    assert actions.sync_manifest(root, "notes") is False  # nothing more to do
    manifest = json.loads((root / "plugin.json").read_text(encoding="utf-8"))
    nodes = {n["id"]: n for n in manifest["contributes"]["automations"]["nodes"]}
    assert list(nodes) == ["notes.list", "notes.move"]
    fields = {f["id"]: f for f in nodes["notes.move"]["config_fields"]}
    assert [f["type"] for f in fields.values()] == ["string", "number", "string", "select", "boolean"]
    assert fields["way"]["options"] == ["up", "far down"] and fields["to"]["default"] == 1
    assert [p["type"] for p in nodes["notes.move"]["inputs"]] == ["text", "number", "json", "text", "boolean"]
    assert nodes["notes.move"]["label"] == "Move a note"
    assert "notes.list" in json.dumps(manifest["contributes"]["automations"]["templates"])
    assert manifest["contributes"]["agent.tools"] == {"plan_tools": ["notes_list"], "destructive_tools": ["notes_move"]}
    assert lint_draft(root, manifest, "notes") == []

    # An action that goes takes its node along; what a person wrote stays.
    manifest["contributes"]["automations"]["nodes"].insert(0, {"id": "notes.mine", "label": "Mine"})
    (root / "plugin.json").write_text(json.dumps(manifest), encoding="utf-8")
    (root / "backend" / "__init__.py").write_text(SOURCE.replace("    def move(", "    def shift("), encoding="utf-8")
    assert actions.sync_manifest(root, "notes") is True
    manifest = json.loads((root / "plugin.json").read_text(encoding="utf-8"))
    assert [n["id"] for n in manifest["contributes"]["automations"]["nodes"]] == ["notes.mine", "notes.list", "notes.shift"]


def test_a_plugin_without_actions_is_left_alone(tmp_path: Path) -> None:
    root = _draft(tmp_path, "def register(api):\n    pass\n", contributes={"automations": {"nodes": [{"id": "notes.run"}]}})
    before = (root / "plugin.json").read_text(encoding="utf-8")
    assert actions.sync_manifest(root, "notes") is False and actions.min_app(root, "notes") == ""
    assert (root / "plugin.json").read_text(encoding="utf-8") == before
    assert actions.min_app(_draft(tmp_path), "notes") == actions.ACTION_MIN_APP


def test_each_install_gives_a_panel_a_new_build(tmp_path: Path) -> None:
    import os

    from backend.uefn_plugins.plugin_host.ui_panels import merge_ui_panels

    root = _draft(tmp_path)
    (root / "ui").mkdir()
    (root / "ui" / "index.html").write_text("<!doctype html>", encoding="utf-8")
    panel = {"ui.panels": [{"id": "main", "entry": "ui/index.html"}]}
    first = merge_ui_panels(panel, "notes", root, version=1)[0]["build"]
    os.utime(root / "plugin.json", (1_000_000_000, 1_000_000_000))
    assert merge_ui_panels(panel, "notes", root, version=1)[0]["build"] == str(10**18) != first

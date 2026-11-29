"""The lean ``tools/list``, Rust's (``src/mcp/plugin_gate.rs``) against Python's
``backend.bridge.plugin_gate`` and ``shared_mcp._catalog_revision``: the same schemas, the
same hidden plugin tools, the same revision. No server runs: every row is given."""

from __future__ import annotations

import copy
from types import SimpleNamespace

import pytest

from backend.bridge import plugin_gate, shared_mcp

from .test_bridge import _rust_backend

SCHEMAS = [
    {"title": "xArguments", "type": "object", "required": ["pretty", "path"], "additionalProperties": True,
     "properties": {"path": {"title": "Path", "type": "string"}, "pretty": {"default": False, "type": "boolean"},
                    "n": {"anyOf": [{"type": "integer"}, {"type": "null"}], "default": None, "title": "N"},
                    "m": {"anyOf": [{"type": "integer"}, {"type": "string"}, {"type": "null"}], "default": None},
                    "keep": {"anyOf": [{"type": "integer"}, {"type": "null"}], "default": 3, "title": 7},
                    "map": {"additionalProperties": {"type": "string"}, "type": "object"}},
     "$defs": {"D": {"title": "D", "properties": {"z": {"anyOf": [{"$ref": "#/$defs/E"}, {"type": "null"}]}}}}},
    {"anyOf": [{"type": "string"}, {"type": "null"}], "title": "T"},
    [{"title": "a"}, 1, "s", None],
]
TOOLS = [
    {"name": "workspace_read_file", "description": "Read", "inputSchema": SCHEMAS[0]},
    {"name": "paint", "description": "plugin", "inputSchema": {"type": "object"}},
    {"name": "skill_search", "description": "kept: host disk", "inputSchema": {"type": "object", "title": "S"}},
    {"name": "spawn_actor", "description": "né", "inputSchema": {"type": "object"}, "_meta": {"k": True}},
]
PLUGIN_TOOLS = ["paint", "skill_search"]


@pytest.fixture
def rust(monkeypatch, tmp_path):
    backend = _rust_backend(monkeypatch, tmp_path)
    yield lambda **body: backend.request("/__rs/mcp/lean", body)[1]
    backend.close()


@pytest.mark.parametrize("schema", SCHEMAS)
@pytest.mark.parametrize("optional", [False, True])
def test_the_same_lean_schema(rust, schema, optional) -> None:
    assert rust(schema=schema, optional=optional)["schema"] == plugin_gate.lean_schema(copy.deepcopy(schema), optional=optional)


@pytest.mark.parametrize("strict", [False, True])
def test_the_same_list_and_revision(rust, monkeypatch, strict) -> None:
    import backend.uefn_plugins.plugin_host.tool_registry as tool_registry
    from backend.workspace import ai_ignore

    monkeypatch.setattr(tool_registry, "store_plugin_tool_names", lambda: frozenset(PLUGIN_TOOLS))
    kept = plugin_gate.lean_tool_list([SimpleNamespace(**t) for t in TOOLS])
    if strict:
        kept = [t for t in kept if t.name in ai_ignore.SAFE_TOOLS]
    rows = [{**{k: v for k, v in vars(t).items()}, "inputSchema": plugin_gate.lean_schema(copy.deepcopy(t.inputSchema))} for t in kept]
    out = rust(tools=TOOLS, plugin_tools=PLUGIN_TOOLS, strict=strict)["listed"]
    assert out["tools"] == rows
    assert out["_meta"]["revision"] == shared_mcp._catalog_revision(rows)


def test_registered_marks_core_tools_hides_on_demand_servers_and_adds_listener_commands(rust) -> None:
    from backend.agent.coding_agents.core_tools import ALWAYS_LOAD_META_KEY, CORE_TOOLS

    out = rust(
        plugin_rows=[{"name": "skill_search", "description": "dup"}, {"name": "paint", "description": "p"}],
        nested=[{"name": "blender__render", "description": "r"}, {"name": "unity__play", "description": "p"}],
        servers={"blender": {"url": "http://127.0.0.1:1/mcp"}, "unity": {"url": "http://127.0.0.1:2/mcp", "on_demand": False}},
        manifests=[{"id": "blender"}, {"id": "unity"}],
        manifest=[{"name": "spawn_actor", "doc": "built in"}, {"name": "brand_new_cmd", "doc": "New.", "params": [{"name": "a"}]}],
    )["registered"]
    by_name = {t["name"]: t for t in out}
    for name in CORE_TOOLS:
        if name in by_name:
            assert by_name[name]["_meta"][ALWAYS_LOAD_META_KEY] is True, name
    assert by_name["paint"]["description"] == "p" and by_name["skill_search"]["description"] != "dup"
    assert "unity__play" in by_name and "blender__render" not in by_name
    assert out[-1]["name"] == "brand_new_cmd" and "keys: a" in out[-1]["description"]

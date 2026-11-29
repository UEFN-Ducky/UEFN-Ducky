"""Nested servers' tools on the agents' MCP server, Rust's (``src/mcp/bridge_proxy.rs``,
``src/mcp/registry.rs``) against Python's ``backend.mcp_plugins.bridge_proxy`` and
``registry``. No nested server runs: the tool lists are given, the store is the test's own."""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from backend.mcp_plugins import bridge_proxy, registry

from .test_bridge import _rust_backend

SERVERS = {"unreal-mcp": {"url": "http://127.0.0.1:1/mcp"}, "blender": {"url": "http://127.0.0.1:2/mcp"},
           "unity": {"url": "http://127.0.0.1:3/mcp", "on_demand": False}}
MANIFESTS = [{"id": "unreal-mcp", "tool_prefix": "unreal"}, {"id": "blender"}, {"id": "unity"}]
TOOLS = [{"name": "unreal__call_tool", "description": "Epic"}, {"name": "blender__render", "description": "r"},
         {"name": "unity__play", "description": "  ", "annotations": {"readOnlyHint": True}}, {"name": "loose"}]


@pytest.fixture
def rust(monkeypatch, tmp_path):
    backend = _rust_backend(monkeypatch, tmp_path)
    yield lambda **body: backend.request("/__rs/mcp/proxy", {"servers": SERVERS, "manifests": MANIFESTS, "tools": TOOLS, **body})[1]
    backend.close()


def test_the_same_servers_wait_on_demand_and_the_same_tools_are_listed(rust, monkeypatch) -> None:
    import backend.mcp_plugins.store as store

    monkeypatch.setattr(store, "load_mcp_config", lambda: {"mcpServers": SERVERS})
    registry.rebuild_plugin_prefix_cache(MANIFESTS)
    try:
        py_hidden = bridge_proxy.on_demand_server_ids()
        py_listed = bridge_proxy._listed_tools([SimpleNamespace(**t) for t in TOOLS])
    finally:
        registry.clear_plugin_prefix_cache()
    out = rust()
    assert set(out["hidden"]) == py_hidden == {"blender"}
    assert [t["name"] for t in out["listed"]] == [t.name for t in py_listed]
    for row in out["listed"]:
        tool = next(t for t in TOOLS if t["name"] == row["name"])
        assert row["description"] == bridge_proxy._make_proxy(tool["name"], tool.get("description") or tool["name"]).__doc__
    assert next(r for r in out["listed"] if r["name"] == "unity__play")["annotations"] == {"readOnlyHint": True}


def test_names_parse_by_the_known_prefix(rust) -> None:
    registry.rebuild_plugin_prefix_cache(MANIFESTS)
    try:
        assert registry.parse_plugin_tool("unreal__call_tool") == ("unreal-mcp", "call_tool")
        assert registry.parse_plugin_tool("unreal-mcp__x") is None
    finally:
        registry.clear_plugin_prefix_cache()
    # The Rust side lists unreal__call_tool because its prefix names Epic's server, never hidden.
    assert "unreal__call_tool" in [t["name"] for t in rust()["listed"]]


def test_the_on_demand_switch_writes_the_servers_row(rust) -> None:
    missing = rust(set="Nobody Here", on_demand=False)
    assert missing["set"] == {"ok": False, "error": "unknown MCP server: nobody_here"}
    for sid in list(missing["stored"])[:1]:  # a seeded row, when the store has one
        listed = rust(set=sid, on_demand=False)
        assert listed["set"] == {"ok": True, "server_id": sid, "on_demand": False}
        assert listed["stored"][sid]["on_demand"] is False
        assert "on_demand" not in rust(set=sid, on_demand=True)["stored"][sid]
    assert rust(set="1bad")["set"] == {"ok": False, "error": "Invalid server id: '1bad'"}

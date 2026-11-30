"""The MCP tool catalog, Rust's (``src/mcp/catalog.rs``) against Python's
``frontend.ui_web.mcp_catalog``: parameters, redacted ids, the diagnostics report over the
same cached observations, the Settings rows and the permissions list. Nothing connects:
every tool and observation is given."""

from __future__ import annotations

import json
from types import SimpleNamespace

import pytest

from backend.agent.toolsets.tool_index import search_tool_catalog
from backend.mcp_plugins import registry
from frontend.ui_web import mcp_catalog

from .test_bridge import _rust_backend

SCHEMA = {"type": "object", "required": ["path"],
          "properties": {"pretty": {"type": "boolean", "default": False}, "path": {"type": "string", "description": " where "},
                         "count": {}, "junk": 3}}
TOOLS = [
    {"name": "workspace_read_file", "description": " Read ", "inputSchema": SCHEMA},
    {"name": "ducky_get_status", "description": "Status", "inputSchema": {"type": "object", "properties": {}}},
    {"name": "spawn_actor", "description": "", "inputSchema": SCHEMA},
    {"name": "blender__render", "description": "r", "inputSchema": {"properties": {"q": {"type": "string"}}},
     "annotations": {"readOnlyHint": True, "destructiveHint": False}},
    {"name": "mat_paint", "description": "paint", "inputSchema": {}},
    {"name": "made_up", "description": "x"},
]
MANIFESTS = [{"id": "blender"}]
GROUPS = [{"id": "materials", "label": "Material Tools", "tool_names": ["mat_paint", "mat_wipe"]}]
IDENTITIES = ["unreal-mcp", "a" * 128, "a" * 129, "http://127.0.0.1:9/mcp", "C:\\x\\y", "név", ""]


@pytest.fixture
def rust(monkeypatch, tmp_path):
    backend = _rust_backend(monkeypatch, tmp_path)
    yield lambda **body: backend.request("/__rs/mcp/catalog", body)[1]
    backend.close()


def _ns(rows):
    return [SimpleNamespace(**{"description": None, "inputSchema": None, "annotations": None, **r}) for r in rows]


def test_parameters_ids_and_host_only_match(rust) -> None:
    from backend.agent.tools import is_host_only_tool

    names = [t["name"] for t in TOOLS] + ["blender_x", "web_fetch", "project_memory_x"]
    out = rust(schema=SCHEMA, identities=IDENTITIES, host_only=names)
    assert out["parameters"] == mcp_catalog._schema_parameters(SCHEMA)
    assert out["identities"] == [mcp_catalog._diagnostic_identity(v) for v in IDENTITIES]
    assert out["host_only"] == [is_host_only_tool(n) for n in names]


OBSERVED = {
    "servers": [{"id": "builtin_ducky", "enabled": True, "kind": "builtin"}, {"id": "blender", "enabled": False},
                {"id": "unity", "enabled": True}, {"id": "http://evil/x", "enabled": True}, {"id": "off"}],
    "inventories": {"builtin_ducky": TOOLS[:3], "blender": [{"name": "render"}], "off": [{"name": f"t{i}"} for i in range(55)]},
    "failures": ["unity"], "http_failures": ["off"], "connected": ["builtin_ducky", "http://evil/x"], "complete": True,
}


@pytest.mark.parametrize("server_id", ["", "blender", "nobody", "builtin_ducky"])
@pytest.mark.parametrize("mode", ["agent", "ask", "plan"])
def test_the_diagnostics_report_matches(rust, monkeypatch, mode, server_id) -> None:
    observed = {**OBSERVED, "inventories": {k: _ns(v) for k, v in OBSERVED["inventories"].items()},
                "failures": set(OBSERVED["failures"]), "http_failures": set(OBSERVED["http_failures"]),
                "connected": set(OBSERVED["connected"])}
    monkeypatch.setattr(mcp_catalog, "_diagnostic_observations", lambda: observed)
    py = mcp_catalog.build_mcp_diagnostics(server_id, mode)
    rs = rust(observed=OBSERVED, mode=mode, server_id=server_id)["report"]
    assert len(rs.pop("correlation_id")) == len(py.pop("correlation_id")) == 32
    assert rs == py


def test_unreadable_observations_report_the_same(rust, monkeypatch) -> None:
    def broken():
        raise RuntimeError("token=secret")

    monkeypatch.setattr(mcp_catalog, "_diagnostic_observations", broken)
    py = mcp_catalog.build_mcp_diagnostics("x", "agent")
    rs = rust(mode="agent", server_id="x")["report"]
    rs.pop("correlation_id"), py.pop("correlation_id")
    assert rs == py and "secret" not in json.dumps(rs)


def test_the_settings_rows_and_permissions_list_match(rust, monkeypatch) -> None:
    import backend.uefn_plugins.plugin_host.tool_registry as tool_registry
    from backend.agent.toolsets import plan_safe

    # The real plugin lookups reload the installed plugins' prefixes, dropping MANIFESTS' mid-build.
    monkeypatch.setattr(plan_safe, "_plugin_declared_plan_tools", lambda: frozenset())
    monkeypatch.setattr(mcp_catalog, "is_plugin_tool", lambda name: name.split("__", 1)[0] == "blender" and "__" in name)
    monkeypatch.setattr(mcp_catalog, "plugin_destructive_tool_names", lambda: {"blender__render"})
    monkeypatch.setattr(tool_registry, "uefn_agent_tool_rows", lambda: [])
    monkeypatch.setattr(tool_registry, "uefn_plugin_tool_group_rows", lambda: GROUPS)
    registry.rebuild_plugin_prefix_cache(MANIFESTS)
    try:
        tools = _ns(TOOLS)
        page = json.loads(json.dumps(search_tool_catalog(tools, "")))
        py = mcp_catalog._catalog_from_tools(tools)
        full = json.loads(json.dumps(py))
        py_caps = json.loads(json.dumps(full))
        mcp_catalog._merge_installed_plugin_tools(py_caps)
        py_caps = {"categories": [{"id": str(c.get("id") or ""), "label": str(c.get("label") or c.get("id") or ""),
                                   "tools": [{"name": str(t["name"]), "description": str(t.get("description") or ""),
                                              "destructive": bool(t.get("destructive"))} for t in c.get("tools") or []]}
                                  for c in py_caps["categories"]]}
        out = rust(page=page, tools={t["name"]: t for t in TOOLS}, manifests=MANIFESTS,
                   plugins={"destructive": ["blender__render"], "groups": GROUPS}, full=full, installed=GROUPS)
    finally:
        registry.clear_plugin_prefix_cache()
    assert out["catalog"] == json.loads(json.dumps(py))
    assert [c["id"] for c in out["catalog"]["categories"]][-2:] == ["uefn_plugin_material_tools", "plugin_blender"]
    assert out["caps"] == py_caps

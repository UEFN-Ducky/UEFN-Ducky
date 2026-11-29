"""Tool prompt blocks: both backends write the same desktop-plugin, nested-MCP and tool
index blocks, and build the same catalog rows, revision and search pages."""

from __future__ import annotations

from types import SimpleNamespace

from backend.agent.toolsets import desktop_plugins, mcp_plugins, tool_index
from backend.uefn_plugins.plugin_host import tool_registry
from frontend.ui_web import plugin_host_api

_TOOLS = [
    {"name": "workspace_read_file", "description": "Read  one\n file " + "long " * 60, "inputSchema": {"type": "object", "b": 1.5, "a": [1e-07]}},
    {"name": "spawn_actor", "description": "Place an actor", "aliases": ["place", 3], "provider": "uefn"},
    {"name": "blender__make", "parameters": {"x": 1}, "_meta": {"ducky_availability": {"state": "offline", "reason": "no socket"}}},
    {"name": "make_card", "meta": {"ducky_availability": "bad"}, "connection_state": "ready", "revision": 4},
    {"name": "ducky_get_tools", "description": "meta"},
    {"name": "list_verse_errors", "description": "Verse errors ✓", "annotations": {"readOnlyHint": True}},
    {"name": "tester_run", "description": ""},
    {"name": "device_graph_scan"},
    {"name": "ducky_plan_update_node", "description": "plan"},
    {"description": "nameless"},
]
_OWNERS = {"make_card": "brainrot"}
_SEARCHES = [["", 0, 50], ["spawn_actor", 0, 50], ["place", 0, 50], ["read file", 0, 50], ["verse", 0, None],
             ["", 2, 3], ["", -4, 0], ["mcp__uefn__spawn_actor", 0, 50], ["nothing here", 0, 50], ["", 0, 900]]
_TRUNCS = [["", 10], ["  a \n\t b ", 200], ["x" * 30, 20], ["abcdef", 3], ["é" * 300, 70], ["word " * 50, 0]]
_GROUPS = ["a__b", "make_card", "blender_x", "discord_y", "workspace_z", "code_q", "ducky_w", "get_verse_x", "tester_a", "device_graph_b", "other"]
_INDEX = [{"tools": _TOOLS, "exclude": [], "desc_max": 200}, {"tools": _TOOLS, "exclude": [], "desc_max": 70},
          {"tools": _TOOLS, "exclude": ["spawn_actor"], "desc_max": 0}, {"tools": [], "exclude": [], "desc_max": -5}]
_CACHED = [[None, 200], [_TOOLS, 200], [None, 200], [_TOOLS[:2], 200], [_TOOLS[:2], 70], [None, 70]]
_MCP = [[], [{"id": "fab", "label": "Fab", "tool_prefix": "fb", "description": "  Store  ", "destructive_tools": ["wipe", "fb__drop", ""], "plan_tools": ["look", "x__y"]},
             {"id": "nolabel", "description": "d", "destructive_tools": "no", "plan_tools": [" keep "]}]]
_ENDPOINTS = [{}, {"host": " h ", "port": "x"}, {"port": 80}, {"host": "", "port": " 81 "}, {"host": "box", "port": 0}]
_ROWS = [{"id": "blender", "label": "Blender", "tool_names": [f"blender_t{i}" for i in range(8)]},
         {"id": " discord ", "tool_names": ["discord_send", " "]}, {"id": "", "label": "skip"}, {"id": "empty", "tool_names": None}]
_DESKTOP = [{"rows": [], "blender_open": True}, {"rows": _ROWS, "blender_open": True}, {"rows": _ROWS, "blender_open": False}]


def test_tool_blocks_match(rust_store, monkeypatch) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/blocks", {
        "rows": _TOOLS, "revisions": [_TOOLS, _TOOLS[:3], []], "catalog": _TOOLS, "searches": _SEARCHES,
        "truncs": _TRUNCS, "owners": _OWNERS, "groups": _GROUPS, "index": _INDEX, "cached": _CACHED,
        "mcp": _MCP, "endpoints": _ENDPOINTS, "desktop": _DESKTOP,
    })
    assert status == 200, ours
    assert ours["rows"] == [tool_index.tool_catalog_row(t) for t in _TOOLS]
    assert ours["revisions"] == [tool_index.catalog_revision(s) for s in [_TOOLS, _TOOLS[:3], []]]
    assert ours["searches"] == [tool_index.search_tool_catalog(_TOOLS, q, offset=o, limit=l) for q, o, l in _SEARCHES]
    assert ours["truncs"] == [tool_index.truncate_desc(t, n) for t, n in _TRUNCS]

    monkeypatch.setattr(tool_index, "_plugin_owner", lambda name: _OWNERS.get(name, "ducky"))
    assert ours["groups"] == [tool_index.tool_group(n) for n in _GROUPS]

    def objects(tools):
        return [SimpleNamespace(name=t.get("name", ""), description=t.get("description", "")) for t in tools]

    assert ours["index"] == [
        tool_index.build_tool_index_text(objects(i["tools"]), exclude=frozenset(i["exclude"]), desc_max=i["desc_max"]) for i in _INDEX
    ]

    cached = []
    tool_index.clear_tool_index_cache()
    try:
        for tools, desc_max in _CACHED:
            def listed(t=tools):
                if t is None:
                    raise RuntimeError("listing failed")
                return objects(t)
            monkeypatch.setattr(tool_index, "_list_tools_blocking", listed)
            cached.append(tool_index.tool_index_prompt_block_sync(desc_max=desc_max))
    finally:
        tool_index.clear_tool_index_cache()
    assert ours["cached"] == cached

    mcp = []
    for manifests in _MCP:
        monkeypatch.setattr(mcp_plugins, "_enabled_manifests", lambda m=manifests: m)
        mcp.append({
            "block": mcp_plugins.enabled_mcp_plugins_prompt_block(),
            "destructive": sorted(mcp_plugins.plugin_destructive_tool_names()),
            "plan": sorted(mcp_plugins.nested_mcp_plan_tool_names()),
        })
    assert ours["mcp"] == mcp

    endpoints = []
    for prefs in _ENDPOINTS:
        seen = []
        monkeypatch.setattr(plugin_host_api, "prefs_plugin_get", lambda pid, p=prefs: p)
        monkeypatch.setattr(desktop_plugins, "_tcp_open", lambda host, port, **_: seen.append([host, port]) or False)
        desktop_plugins._blender_live_line()
        endpoints.append(seen[0])
    assert ours["endpoints"] == endpoints

    desktop = []
    monkeypatch.setattr(plugin_host_api, "prefs_plugin_get", lambda pid: {})
    for case in _DESKTOP:
        monkeypatch.setattr(tool_registry, "uefn_agent_tool_rows", lambda r=case["rows"]: r)
        monkeypatch.setattr(desktop_plugins, "_tcp_open", lambda host, port, o=case["blender_open"], **_: o)
        desktop.append(desktop_plugins.enabled_desktop_plugins_prompt_block())
    assert ours["desktop"] == desktop

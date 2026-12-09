"""Epic names come from the live catalog only: made-up names here, no real Epic toolset."""

from __future__ import annotations

import asyncio
import json
from types import SimpleNamespace

from backend.mcp_plugins import epic
from backend.mcp_plugins.client_pool import PluginClientPool
from backend.mcp_plugins.epic import EPIC_MCP_SERVER_ID
from backend.mcp_plugins.epic_catalog import (
    fill_toolset,
    normalize_call,
    read_catalog,
    resolve,
    tools_of,
    toolset_names,
)
from backend.mcp_plugins.registry import rebuild_plugin_prefix_cache

LISTED = json.dumps({"returnValue": json.dumps({"toolsets": [
    {"name": "NewSet.Files", "description": "Reads files. Also see Old.Thing"},
    {"name": "Other.Devices", "description": "Devices"},
]})})
DESCRIBED = json.dumps({"toolsets": [
    {"name": "NewSet.Files", "tools": [
        {"name": "SearchText", "inputSchema": {"properties": {"Pattern": {}, "DestinationPath": {}}}},
        {"name": "Copy", "inputSchema": {"properties": {"SourcePath": {}}}},
    ]},
    {"name": "Other.Devices", "tools": [{"name": "Other.Devices.ListAssets", "inputSchema": {"properties": {}}}]},
]})
CATALOG = {"NewSet.Files.SearchText": ["Pattern", "DestinationPath"], "NewSet.Files.Copy": ["SourcePath"],
           "Other.Devices.ListAssets": []}


def test_toolsets_and_tools_are_read_from_the_live_answers() -> None:
    assert toolset_names(LISTED) == ["NewSet.Files", "Other.Devices"]  # a description's names are not toolsets
    # UEFN 44: text lines, a description that mentions other dotted names.
    lines = "- Seq.ToolsLibrary: helpers via Python. See Other.Thing for more.\nA second line.\n- Edit.AppToolset: editor state."
    assert toolset_names(lines) == ["Seq.ToolsLibrary", "Edit.AppToolset"]
    assert tools_of(DESCRIBED, ["NewSet.Files", "Other.Devices"]) == CATALOG


def test_a_tool_that_moved_toolset_is_sent_where_it_lives_now() -> None:
    fixed, close = resolve(CATALOG, {"toolset_name": "OldSet.Devices", "tool_name": "ListAssets", "arguments": "{}"})
    assert fixed == {"toolset_name": "Other.Devices", "tool_name": "ListAssets", "arguments": {}}
    assert close == ["Other.Devices.ListAssets"]


def test_argument_keys_and_case_fold_to_the_live_schema() -> None:
    fixed, _ = resolve(CATALOG, {"tool_name": "NewSet.Files.search_text",
                                 "arguments": {"pattern": "x", "destination_path": "/a", "Extra": 1}})
    assert fixed["tool_name"] == "SearchText"
    assert fixed["arguments"] == {"Pattern": "x", "DestinationPath": "/a", "Extra": 1}


def test_an_unknown_name_gets_the_closest_live_names_and_no_retry() -> None:
    fixed, close = resolve(CATALOG, {"toolset_name": "NewSet.Files", "tool_name": "SearchTex"})
    assert fixed is None and close[0] == "NewSet.Files.SearchText"
    assert resolve({}, {"tool_name": "X"}) == (None, [])


def test_the_same_call_is_never_retried() -> None:
    assert resolve(CATALOG, {"toolset_name": "NewSet.Files", "tool_name": "Copy"}) == (None, ["NewSet.Files.Copy"])


def test_the_call_goes_out_short_with_an_object_and_no_name_changed() -> None:
    assert normalize_call({"tool_name": "A.B.Tool", "arguments": '{"k": 1}'}) == {
        "toolset_name": "A.B", "tool_name": "Tool", "arguments": {"k": 1}}
    plain = {"tool_name": "list_toolsets", "arguments": "not json"}
    assert normalize_call(plain) is plain


def test_ducky_names_the_tool_and_the_live_toolset_is_filled_in() -> None:
    assert fill_toolset(CATALOG, {"tool_name": "Copy", "ducky_with": ["SearchText"], "arguments": {}}) == {
        "tool_name": "Copy", "arguments": {}, "toolset_name": "NewSet.Files"}
    assert fill_toolset(CATALOG, {"tool_name": "Copy", "ducky_with": ["ListAssets"]}) == {"tool_name": "Copy"}
    assert fill_toolset(CATALOG, {"toolset_name": "A.B", "tool_name": "Copy", "ducky_with": []}) == {
        "toolset_name": "A.B", "tool_name": "Copy"}


def test_a_call_with_no_toolset_goes_to_the_live_one(monkeypatch) -> None:
    session = _Epic()
    pool = _pool(monkeypatch, [session])
    assert asyncio.run(pool.call_tool("unreal__call_tool", {"tool_name": "ListAssets", "ducky_with": []})) == "done"
    calls = [a for n, a in session.sent if n == "call_tool"]
    assert calls == [{"tool_name": "ListAssets", "toolset_name": "Other.Devices"}]


def test_the_describe_tool_and_its_arguments_come_from_tools_list() -> None:
    sent: list[tuple[str, dict]] = []

    async def call(name, arguments):
        sent.append((name, arguments))
        return LISTED if name == "list_toolsets" else DESCRIBED

    many = SimpleNamespace(name="describe_toolsets", inputSchema={"properties": {
        "toolset_names": {"type": "array"}, "include_schemas": {"type": "boolean"}}})
    assert asyncio.run(read_catalog([many], call)) == CATALOG
    assert sent[1] == ("describe_toolsets", {"toolset_names": ["NewSet.Files", "Other.Devices"],
                                             "include_schemas": True})
    sent.clear()
    one = SimpleNamespace(name="describe_toolset", inputSchema={"properties": {"toolset_name": {"type": "string"}}})
    asyncio.run(read_catalog([one], call))
    assert [a for _, a in sent[1:]] == [{"toolset_name": n} for n in ("NewSet.Files", "Other.Devices")]
    assert asyncio.run(read_catalog([], call)) == {}


def test_what_a_tool_does_comes_from_the_words_of_its_name() -> None:
    from backend.workspace import tool_record

    call = lambda toolset, tool: {"toolset_name": toolset, "tool_name": tool}  # noqa: E731
    assert not epic.epic_tool_mutating("describe_toolsets", {})
    assert not epic.epic_tool_mutating("call_tool", call("Gen.Canvas", "ExportGraph"))
    assert epic.epic_tool_mutating("call_tool", call("Gen.Cards", "RunCard"))
    assert epic.is_canvas_billed_run("call_tool", call("Gen.CanvasTools", "Run"))
    assert not epic.is_canvas_billed_run("call_tool", call("Other.Tools", "Run"))
    assert not epic.is_canvas_billed_run("call_tool", call("Gen.Cards", "SaveCardToContent"))
    assert tool_record._places("AddToSceneFromClass") and tool_record._spawns_actor("Lvl.SpawnActor")
    assert tool_record._places("CreateEntity") and not tool_record._spawns_actor("CreateEntity")
    assert not tool_record._places("CreateLevel") and tool_record._runs_script("execute_python")


def _pool(monkeypatch, sessions: list) -> PluginClientPool:
    import backend.mcp_plugins.client_pool as cp

    rebuild_plugin_prefix_cache([{"id": EPIC_MCP_SERVER_ID, "tool_prefix": "unreal"}])
    monkeypatch.setattr(cp, "ensure_plugin_prefix_cache", lambda: None)
    monkeypatch.setattr(epic, "probe_epic_mcp", lambda **_k: {"epic_mcp_online": True, "epic_mcp_editor": "unreal"})
    pool = PluginClientPool()
    conn = cp.PluginConnection(plugin_id=EPIC_MCP_SERVER_ID, manifest={})

    async def _conn(_pid):
        return conn

    async def _session(_conn):
        return sessions[0]

    monkeypatch.setattr(pool, "_get_or_create", _conn)
    monkeypatch.setattr(pool, "_ensure_session", _session)
    return pool


class _Epic:
    """A fake Epic session: knows CATALOG, answers 'not found' for anything else."""

    def __init__(self) -> None:
        self.sent: list[tuple[str, dict]] = []

    async def list_tools(self):
        return SimpleNamespace(tools=[SimpleNamespace(name="describe_toolsets", inputSchema={"properties": {
            "toolset_names": {"type": "array"}}})])

    async def call_tool(self, name, args):
        self.sent.append((name, args))
        if name == "list_toolsets":
            return LISTED
        if name == "describe_toolsets":
            return DESCRIBED
        qualified = f"{args.get('toolset_name')}.{args.get('tool_name')}"
        return "done" if qualified in CATALOG else f"Toolset '{args.get('toolset_name')}' not found"


def test_a_not_found_call_runs_once_more_under_its_live_name(monkeypatch) -> None:
    session = _Epic()
    pool = _pool(monkeypatch, [session])
    text = asyncio.run(pool.call_tool("unreal__call_tool", {"toolset_name": "OldSet.Devices", "tool_name": "ListAssets"}))
    # Word for word what Rust says (tests/parity/test_bridge.py).
    assert text == "[Ducky: OldSet.Devices.ListAssets is not in this editor; called Other.Devices.ListAssets, its live name.]\ndone"
    calls = [a for n, a in session.sent if n == "call_tool"]
    assert len(calls) == 2 and calls[1]["toolset_name"] == "Other.Devices"


def test_an_unknown_call_fails_with_the_closest_live_names(monkeypatch) -> None:
    import pytest

    pool = _pool(monkeypatch, [_Epic()])
    with pytest.raises(RuntimeError) as failed:
        asyncio.run(pool.call_tool("unreal__call_tool", {"toolset_name": "NewSet.Files", "tool_name": "SearchTex"}))
    assert str(failed.value) == "Epic MCP: Toolset 'NewSet.Files' not found\nHint: Closest live tools: NewSet.Files.SearchText, NewSet.Files.Copy."


def test_a_new_session_reads_the_catalog_again(monkeypatch) -> None:
    first, second = _Epic(), _Epic()
    sessions = [first]
    pool = _pool(monkeypatch, sessions)
    moved = {"toolset_name": "OldSet.Devices", "tool_name": "ListAssets"}
    asyncio.run(pool.call_tool("unreal__call_tool", moved))
    asyncio.run(pool.call_tool("unreal__call_tool", moved))
    assert [n for n, _ in first.sent].count("list_toolsets") == 1  # cached for the session
    sessions[0] = second
    asyncio.run(pool.call_tool("unreal__call_tool", moved))
    assert [n for n, _ in second.sent].count("list_toolsets") == 1

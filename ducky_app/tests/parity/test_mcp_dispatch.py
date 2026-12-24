"""``ducky_get_tools`` and ``ducky_call_tool`` in Rust (``src/mcp/dispatch.rs``), answered as
Python's (``backend/tools/panel/ducky_panel.py``) answers them.

Only stand-ins: a fake nested MCP server on 127.0.0.1 and a temp app-data folder.
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import pytest

from .test_bridge import _rust_backend

TOOLS = [
    {"name": "get_thing", "description": "Reads one thing", "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}},
     "annotations": {"readOnlyHint": True, "destructiveHint": False}},
    {"name": "echo", "description": "Says the arguments back", "inputSchema": {"type": "object", "properties": {}}},
    {"name": "err", "description": "Always fails", "inputSchema": {"type": "object", "properties": {}}},
]


class FakeServer:
    """A nested MCP server that lists ``TOOLS`` and echoes each call's arguments."""

    def __init__(self, auth: str = "") -> None:
        self.calls: list[dict[str, Any]] = []
        fake = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:  # noqa: N802
                msg = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)) or b"{}")
                if auth and self.headers.get("Authorization") != auth:
                    self.send_response(401)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                if "id" not in msg:
                    self.send_response(202)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                method, params = msg.get("method"), msg.get("params") or {}
                result: Any = {}
                if method == "initialize":
                    result = {"protocolVersion": params.get("protocolVersion"), "capabilities": {"tools": {}},
                              "serverInfo": {"name": "fake", "version": "1"}}
                elif method == "tools/list":
                    result = {"tools": TOOLS}
                elif method == "tools/call":
                    fake.calls.append(params)
                    failing = params.get("name") == "err"
                    text = "bad input" if failing else json.dumps(params.get("arguments"))
                    result = {"content": [{"type": "text", "text": text}], "isError": failing}
                raw = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Mcp-Session-Id", "s-1")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def log_message(self, *args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}/mcp"
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


@pytest.fixture
def rig(monkeypatch, tmp_path):
    fake = FakeServer()
    backend = _rust_backend(monkeypatch, tmp_path)
    servers = {"fake": {"url": fake.url, "tool_prefix": "fk"}, "off": {"url": "http://127.0.0.1:9/mcp", "disabled": True}}

    def run(tool: str, /, identity: dict | None = None, **args: Any) -> dict:
        body = {"name": tool, "args": args, "identity": identity or {}, "servers": servers}
        status, reply = backend.request("/__rs/mcp/dispatch", body)
        assert status == 200, reply
        return reply

    def answer(tool: str, /, **args: Any) -> Any:
        reply = run(tool, **args)
        assert reply["isError"] is False, reply
        return json.loads(reply["content"][0]["text"])

    yield run, answer, fake, tmp_path
    backend.close()
    fake.close()


def test_an_empty_ask_counts_the_catalog(rig) -> None:
    _, answer, _, _ = rig
    out = answer("ducky_get_tools")
    assert set(out) == {"count", "total", "revision", "hint"}
    assert out["count"] == out["total"] > 100 and len(out["revision"]) == 64
    assert out["hint"] == "Pass name= or pattern= ? empty catalog dumps stall the IDE. Then invoke only if allowed in the current mode."


def test_a_name_finds_its_schema_built_in_or_nested(rig) -> None:
    _, answer, _, _ = rig
    contract = json.loads((Path(__file__).parents[2] / "backend/tools/tool_contract.json").read_text(encoding="utf-8"))
    row = answer("ducky_get_tools", name="workspace_read_file")
    # The schema as tools/list sends it: every argument, no titles, no `pretty`.
    want = contract["workspace_read_file"]["input"]
    assert row["name"] == "workspace_read_file" and set(row["inputSchema"]["properties"]) == set(want["properties"]) - {"pretty"}
    assert "title" not in json.dumps(row["inputSchema"])
    both = answer("ducky_get_tools", name="workspace_read_file, workspace_find, zzqx_none")["tools"]
    assert [t["name"] for t in both] == ["workspace_read_file", "workspace_find", "zzqx_none"] and both[2]["found"] is False
    assert row["hint"] == "Call with ducky_call_tool(name, arguments). Always pass arguments."
    assert row["connection_state"] == "unknown" and "revision" in row
    assert answer("ducky_get_tools", name="mcp__uefn__workspace_read_file")["name"] == "workspace_read_file"
    nested = answer("ducky_get_tools", name="fk__get_thing")
    assert nested["description"] == "Reads one thing" and nested["annotations"] == TOOLS[0]["annotations"]


def test_a_missing_name_is_an_answer_with_close_matches(rig) -> None:
    _, answer, _, _ = rig
    out = answer("ducky_get_tools", name="workspace_read_thing_file")
    assert out["found"] is False and out["note"] == "tool not found in current catalog: workspace_read_thing_file"
    assert "workspace_read_file" in out["close_matches"] and len(out["close_matches"]) <= 10
    assert out["hint"].startswith("Pick one of close_matches, or search with pattern= instead. No match in the current catalog")
    assert "connection_status" in out


def test_a_pattern_pages_with_next_offset(rig) -> None:
    _, answer, _, _ = rig
    first = answer("ducky_get_tools", pattern="workspace file", limit=2)
    assert first["count"] == 2 and first["offset"] == 0 and first["next_offset"] == 2 and first["total"] > 2
    second = answer("ducky_get_tools", pattern="workspace file", limit=2, offset=2)
    assert {m["name"] for m in first["matches"]}.isdisjoint(m["name"] for m in second["matches"])
    assert first["hint"].startswith("Call one with ducky_call_tool(name, arguments)")
    # A search row is short: the full schema comes by name.
    assert set(first["matches"][0]) == {"name", "description", "arguments"}
    drafts = answer("ducky_get_tools", pattern="ducky_plugin", limit=30)
    assert [m["name"] for m in drafts["matches"][:18]] == sorted(m["name"] for m in drafts["matches"][:18])
    assert drafts["matches"][0]["name"] == "ducky_plugin_apply" and drafts["matches"][0]["arguments"].startswith("id: string, ")
    assert len(json.dumps(drafts)) < 16_000
    none = answer("ducky_get_tools", pattern="zzqx nothing matches this")
    assert none["total"] == 0 and none["next_offset"] is None and none["hint"].startswith("No match in the current catalog")
    assert answer("ducky_get_tools", pattern="thing")["matches"][0]["name"] == "fk__get_thing"


def test_a_nested_tool_runs_on_its_server(rig) -> None:
    _, answer, fake, _ = rig
    assert answer("ducky_call_tool", name="fk__echo", arguments={"a": 1}) == {"a": 1}
    assert fake.calls[-1] == {"name": "echo", "arguments": {"a": 1}}
    # Wrapped twice, and spelled {"tool", "args"}: the inner tool runs.
    assert answer("ducky_call_tool", name="ducky_call_tool", arguments={"tool": "fk__echo", "args": {"b": 2}}) == {"b": 2}
    failed = answer("ducky_call_tool", name="fk__err", arguments={})
    assert failed["ok"] is False and failed["tool"] == "fk__err" and failed["hint"] == ""
    assert "bad input" in failed["error"]


def test_a_rust_tool_runs_here_and_a_guessed_name_is_noted(rig) -> None:
    _, answer, _, tmp_path = rig
    (tmp_path / "a.txt").write_text("hello there\n", encoding="utf-8")
    identity = {"project_root": str(tmp_path)}
    out = answer("ducky_call_tool", identity=identity, name="ducky_read_file", arguments={"path": "a.txt"})
    assert out["tool"] == "workspace_read_file" and "hello there" in json.dumps(out)
    assert out["tool_note"] == "ducky_read_file is not a tool: this ran workspace_read_file. Use that name."


def test_meta_names_are_answered_and_wrong_ones_refused(rig) -> None:
    run, answer, _, _ = rig
    assert answer("ducky_call_tool", name="ducky_get_tools", arguments={"query": "workspace"})["pattern"] == "workspace"
    assert answer("ducky_call_tool", name="ducky_find_tools", arguments={"query": "workspace"})["pattern"] == "workspace"

    def refusal(**args: Any) -> str:
        reply = run("ducky_call_tool", **args)
        assert reply["isError"] is True, reply
        return reply["content"][0]["text"]

    assert refusal(name="") == "Error executing tool ducky_call_tool: name must be a tool's name; it was empty"
    assert refusal(name="ducky_call_tool", arguments={}) == (
        'Error executing tool ducky_call_tool: Invalid call: ducky_call_tool takes the tool itself: ducky_call_tool(name="set_workflow_folder", '
        'arguments={"workflow_id": "…", "folder": "…"})')
    assert refusal(name="shutdown") == "Error executing tool ducky_call_tool: tool excluded: shutdown is not allowed through ducky_call_tool"
    unknown = answer("ducky_call_tool", name="zzqx_frobnicate", arguments={})
    assert unknown == {"ok": False, "tool": "zzqx_frobnicate", "error": "Unknown tool: zzqx_frobnicate", "hint": "", "fail": "not_found"}


def test_a_hyphenated_server_that_needs_its_headers_runs_through_call_tool(monkeypatch, tmp_path) -> None:
    """duckyos.org's MCP answers 401 without its Authorization header: its tools were never
    listed, so ``duckyos-site__site_brand_get`` read "Unknown tool"."""
    site = FakeServer(auth="Bearer t-1")
    backend = _rust_backend(monkeypatch, tmp_path)
    servers = {"duckyos-site": {"type": "http", "url": site.url, "headers": {"Authorization": "Bearer t-1"}}}
    try:
        body = {"name": "ducky_call_tool", "args": {"name": "duckyos-site__echo", "arguments": {"a": 1}},
                "identity": {}, "servers": servers}
        status, reply = backend.request("/__rs/mcp/dispatch", body)
        assert status == 200 and reply["isError"] is False, reply
        assert json.loads(reply["content"][0]["text"]) == {"a": 1}
        assert site.calls[-1] == {"name": "echo", "arguments": {"a": 1}}
    finally:
        backend.close()
        site.close()


def test_a_disabled_server_is_never_listed(rig) -> None:
    """``build_mcp_diagnostics`` rows carry ``server_id``; a disabled one reads disabled, never live."""
    _, answer, _, _ = rig
    diag = answer("ducky_get_tools", diagnostics=True)
    assert diag["mode"] == "agent" and all(s["status"] == "disabled" for s in diag["servers"] if s["server_id"] == "off")

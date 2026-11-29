"""Epic's MCP probe and the stdio servers, Rust's (``src/mcp/epic.rs``, ``src/mcp/stdio.rs``)
against Python's ``backend.mcp_plugins.epic`` and ``client_pool``: which editor holds the
port, the reasons and setup steps, the read-only Epic calls, and a stand-in stdio server
(a Python script in a temp folder) listed, called, saved and stopped. Only stand-ins on
this PC are started; no editor or network is reached."""

from __future__ import annotations

import itertools
import json
import sys
from pathlib import Path

import pytest

from backend.mcp_plugins import client_pool, epic
from backend.mcp_plugins.registry import namespace_tool_name
from backend.mcp_plugins.store import resolve_server_block

from .test_bridge import _rust_backend

UEFN = "http://127.0.0.1:8000/mcp"
UNREAL = "http://127.0.0.1:8001/mcp"
REMOTE = "http://10.0.0.5:8000/mcp"
OWNERS = [None, "UnrealEditorFortnite-Win64-Shipping.exe", "UnrealEditor.exe", "python.exe", ""]
URLS = [UEFN, UNREAL, REMOTE, "https://Example.com/x", "http://u:p@LocalHost:8001/mcp?a=1#f", "http://[::1]:8000/mcp", "http://h:0/"]
TOOLS = [("list_toolsets", {}), ("call_tool", {"tool_name": "EditorToolset.LevelToolset.GetActors"}), ("call_tool", {"tool_name": "AddToSceneFromClass"}),
         ("call_tool", {"tool_name": "a/b:isReady"}), ("call_tool", {"tool_name": ""}), ("call_tool", {}), ("describe_toolset", {}), ("find2Things", {}),
         ("call_tool", {"tool_name": "Foo.has_bar"}), ("call_tool", {"tool_name": "_get"}), ("SetProperties", {}), ("query", {})]


@pytest.fixture
def rust(monkeypatch, tmp_path):
    backend = _rust_backend(monkeypatch, tmp_path)
    yield lambda path, **body: backend.request(path, body)[1]
    backend.close()


def _python_probe(monkeypatch, expected: str, uefn: str, enabled: bool, answers: dict) -> dict:
    monkeypatch.setattr(epic, "expected_editor", lambda _root: expected)
    monkeypatch.setattr(epic, "epic_mcp_url", lambda: uefn)
    monkeypatch.setattr(epic, "epic_mcp_enabled", lambda: enabled)
    monkeypatch.setattr(epic, "_editor_may_listen", lambda _host: True)
    monkeypatch.setattr(epic, "tcp_probe_url", lambda url, **_k: answers.get(url) is not None)
    by_port = {epic._host_port(url)[1]: name for url, name in answers.items()}
    monkeypatch.setattr(epic, "_port_owner", lambda port: by_port.get(port) or "")
    monkeypatch.setattr("frontend.uefn_events.epic_status", lambda *_a, **_k: None, raising=False)
    return epic.probe_epic_mcp(project_root="x", ttl_sec=0)


def test_probe_decisions_match(rust, monkeypatch):
    cases, expected_out = [], []
    for expected, enabled, (uefn, unreal) in itertools.product(["uefn", "unreal", ""], [True, False], [(UEFN, UNREAL), (REMOTE, "http://10.0.0.5:8001/mcp")]):
        for first, second in itertools.product(OWNERS, OWNERS):
            answers = {uefn: first, unreal: second}
            expected_out.append(_python_probe(monkeypatch, expected, uefn, enabled, answers))
            local = "127.0.0.1" in uefn
            # Rust's answer: the owner's name on this PC, "" elsewhere, None when closed.
            cases.append({"expected": expected, "uefn": uefn, "enabled": enabled,
                          "answers": {u: (None if a is None else (a if local else "")) for u, a in answers.items()}})
    assert rust("/__rs/mcp/epic", decide=cases)["decided"] == expected_out


def test_words_match(rust, monkeypatch, tmp_path):
    steps = [list(a) for a in itertools.product(["port_taken", "other_editor"], ["uefn", "unreal", ""], ["uefn", "unreal", ""], [8000, 8001], ["python.exe"])]
    island, unreal, plain = tmp_path / "island", tmp_path / "ue", tmp_path / "plain"
    for folder, name in ((island, "A.uefnproject"), (unreal, "B.uproject"), (plain, "readme.txt")):
        folder.mkdir()
        (folder / name).write_text("{}", encoding="utf-8")
    roots = [str(island), str(unreal), str(plain), str(tmp_path / "missing"), "", "  "]
    processes = [p or "" for p in OWNERS] + ["  unrealeditorfortnite  ", "unreal"]
    out = rust("/__rs/mcp/epic", steps=steps, processes=processes, urls=URLS, tools=[list(t) for t in TOOLS], roots=roots)

    assert out["steps"] == [epic._blocked_steps(r, expected=e, editor=d, port=p, process=n) for r, e, d, p, n in steps]
    assert out["editors"] == [epic.editor_of_process(p) for p in processes]
    assert out["labels"] == [epic.editor_label(p) for p in processes]
    assert out["host_ports"] == [list(epic._host_port(u)) for u in URLS]
    assert out["with_port"] == [epic.with_port(u, 8001) for u in URLS]
    assert out["mutating"] == [epic.epic_tool_mutating(n, a) for n, a in TOOLS]
    assert out["expected"] == [epic.expected_editor(r) for r in roots]
    for url, got in zip(URLS, out["uefn_urls"]):
        monkeypatch.setattr("backend.mcp_plugins.store.load_plugin_manifest", lambda _pid, u=url: {"id": "unreal-mcp", "server": {"type": "http", "url": u}})
        assert got == epic.epic_mcp_url(), url


FAKE_SERVER = r'''
import json, pathlib, sys
count = pathlib.Path(sys.argv[1])
count.write_text(str(int(count.read_text()) + 1 if count.exists() else 1))
for line in sys.stdin:
    msg = json.loads(line)
    if "id" not in msg:
        continue
    method, params = msg["method"], msg.get("params") or {}
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "echo", "description": "Echo it", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": True, "title": None}},
                            {"name": "bare", "inputSchema": {"type": "object", "properties": {}}}]}
    elif params.get("name") == "boom":
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -1, "message": "no"}}), flush=True)
        continue
    else:
        said = (params.get("arguments") or {}).get("text", "")
        result = {"content": [{"type": "text", "text": f"said {said}"}], "isError": params.get("name") == "bad"}
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
'''


def _python_rows(manifest: dict) -> list[dict]:
    from mcp.types import Tool

    listed = [Tool(name="echo", description="Echo it", inputSchema={"type": "object"}, annotations={"readOnlyHint": True, "title": None}),
              Tool(name="bare", inputSchema={"type": "object", "properties": {}})]
    return [Tool(name=namespace_tool_name(manifest, t.name), description=t.description or t.name, inputSchema=t.inputSchema,
                 annotations=t.annotations, outputSchema=t.outputSchema).model_dump(mode="json", exclude_none=True) for t in listed]


def test_stdio_server_lists_calls_saves_and_stops(rust, tmp_path):
    script, count = tmp_path / "fake_mcp.py", tmp_path / "starts.txt"
    script.write_text(FAKE_SERVER, encoding="utf-8")
    manifest = {"id": "srv", "label": "Srv", "tool_prefix": "srv", "server": {"type": "stdio", "command": sys.executable, "args": [str(script), str(count)]}}
    block = resolve_server_block(manifest)

    def run(op, **body):
        return rust("/__rs/mcp/stdio", op=op, server="srv", manifest=manifest, block=block, **body)

    rows = _python_rows(manifest)
    first = run("list")
    assert first["out"] == {"ok": rows}
    assert count.read_text() == "1"
    path, digest = first["file"]
    py_path, py_digest = client_pool._inventory_file("srv", manifest)
    assert (Path(path).name, digest) == (py_path.name, py_digest)
    assert json.loads(Path(path).read_text(encoding="utf-8")) == {"settings": py_digest, "tools": rows}

    assert run("call", tool="echo", arguments={"text": "hi"})["out"] == {"ok": "said hi"}
    assert run("call", tool="bad", arguments={})["out"] == {"error": "srv bad failed: said"}
    assert run("call", tool="boom", arguments={})["out"] == {
        "error": "Nested MCP 'srv' tool 'boom' connection failed; execution may have occurred. Check the result before retrying."}
    # Stopped after the broken call: listing serves the kept list and starts nothing.
    assert run("list")["out"] == {"ok": rows}
    assert count.read_text() == "1"

    tested = run("test")["out"]
    assert tested == {"ok": True, "tool_count": 2, "stages": [{"stage": "list_tools", "ok": True, "tool_count": 2}], "tools": ["srv__echo", "srv__bare"]}
    assert count.read_text() == "2"
    assert run("evict", max_idle=0)["out"] == 1

    missing = {**block, "command": str(tmp_path / "no-such-program")}
    gone = rust("/__rs/mcp/stdio", op="call", server="gone", manifest=manifest, block=missing, tool="echo", arguments={})["out"]["error"]
    assert gone.startswith("Nested MCP 'gone' session unavailable for tool 'echo': ")
    assert gone.endswith("use the Ducky fallback tool for this step; " + client_pool._TOGGLE_HINT)


def test_connect_hints_match(rust):
    messages = ["HTTP 401", "403 forbidden", "404 Not Found", "timed out", "getaddrinfo failed", "Connection refused", "SSL error",
                "bad content-type", "weird", "ENOENT", "file not found", "connection lost on 9876", ""]
    pairs = [[m, t] for m in messages for t in ("http", "sse", "stdio")]
    assert rust("/__rs/mcp/stdio", hints=pairs)["hints"] == [client_pool._hint_for_connect_error(m, t) for m, t in pairs]

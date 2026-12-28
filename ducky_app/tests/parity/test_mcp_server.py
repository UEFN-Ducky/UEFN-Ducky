"""The MCP server agents connect to, Python's (the stdio adapter, ``frontend.shared_mcp_adapter``)
and Rust's (``POST /mcp`` on Ducky-Backend), in front of the same tool server.

The tool server is a stand-in speaking ``backend.bridge.shared_mcp``'s frames on 127.0.0.1:
both MCP servers pass every call through to it, so an agent must see the same tools, the
same results and the same refusals from either. (Rust runs the tools in its own table
itself: ``test_mcp_rust_tools.py``; the calls here are tools that are not in it.)
"""

from __future__ import annotations

import json
import os
import secrets
import socket
import subprocess
import sys
import threading
import time
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

import pytest

from .parity_harness import RustBackend, backend_exe

APP = Path(__file__).resolve().parents[2]
CONTRACT = APP / "backend" / "tools" / "tool_contract.json"
KEY = {"version": "", "port": "4200", "project": ""}


def _rows() -> list[dict[str, Any]]:
    """The first 30 built-in tools as Python lists them (lean schemas)."""
    from backend.bridge.plugin_gate import lean_schema

    tools = json.loads(CONTRACT.read_text(encoding="utf-8"))
    return [{"name": name, "description": tool["description"], "inputSchema": lean_schema(tool["input"])}
            for name, tool in sorted(tools.items())[:30]]


class FakeToolServer:
    """``shared_mcp``'s daemon: hello, tools/list, tools/call (``hang`` never answers)."""

    def __init__(self, data_dir: Path) -> None:
        self.token = secrets.token_hex(8)
        self.rows = _rows()
        self.hellos: list[dict[str, Any]] = []
        self.release = threading.Event()
        self.answering: list[threading.Thread] = []  # one thread a request, as the daemon has
        self.sock = socket.create_server(("127.0.0.1", 0))
        port = self.sock.getsockname()[1]
        data_dir.mkdir(parents=True, exist_ok=True)
        (data_dir / "shared_mcp.json").write_text(json.dumps(
            {"host": "127.0.0.1", "port": port, "token": self.token, "key": KEY, "pid": os.getpid()}), encoding="utf-8")
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self) -> None:
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self._client, args=(conn,), daemon=True).start()

    def _client(self, conn: socket.socket) -> None:
        from backend.bridge.shared_mcp import read_frame, write_frame

        lock = threading.Lock()
        mine: list[threading.Thread] = []

        def send(payload: dict[str, Any]) -> None:
            with lock:
                write_frame(conn, payload)

        def answer(msg: dict[str, Any]) -> None:
            try:
                send(self._answer(msg))
            except OSError:
                pass  # the client hung up before its answer: nobody left to tell

        try:
            hello = read_frame(conn)
            if hello.get("token") != self.token:
                send({"op": "hello_reject", "reason": "auth"})
                return
            self.hellos.append(hello)
            send({"op": "hello_ok"})
            while True:
                msg = read_frame(conn)
                if msg.get("op") == "bye":
                    return
                if msg.get("op") == "mcp":
                    thread = threading.Thread(target=answer, args=(msg,), daemon=True)
                    thread.start()
                    mine.append(thread)
                    self.answering.append(thread)
        except (OSError, EOFError, ValueError):
            return
        finally:
            for thread in mine:
                thread.join()  # never close under an answer on its way
            conn.close()

    def _answer(self, msg: dict[str, Any]) -> dict[str, Any]:
        method, params = msg.get("method"), msg.get("params") or {}
        if method == "initialize":
            result: Any = {"protocolVersion": params.get("protocolVersion") or "2025-11-25",
                           "capabilities": {"tools": {"listChanged": True}},
                           "serverInfo": {"name": "uefn-ducky", "version": "test"}, "instructions": "Ducky."}
        elif method == "tools/list":
            result = {"tools": self.rows, "_meta": {"revision": "r1"}}
        elif method == "tools/call":
            if params.get("name") == "hang":
                self.release.wait(60)
                time.sleep(0.2)  # a busy PC wakes this thread late: its answer still has to find the link open
            if params.get("name") == "broken":
                return {"op": "mcp", "id": msg.get("id"), "error": {"code": -32000, "message": "broken tool"}}
            text = json.dumps({"name": params.get("name"), "arguments": params.get("arguments")}, sort_keys=True)
            result = {"content": [{"type": "text", "text": text}], "isError": False}
        else:
            result = {}
        return {"op": "mcp", "id": msg.get("id"), "result": result}

    def finish_calls(self) -> None:
        """Let the hung calls go and wait until every answer is out, while the client still listens."""
        self.release.set()
        for thread in list(self.answering):
            thread.join(10)
            assert not thread.is_alive(), "a call got no answer out"

    def close(self) -> None:
        self.release.set()
        self.sock.close()


class StdioClient:
    """Python's MCP server: the stdio adapter as an agent starts it."""

    def __init__(self, env: dict[str, str]) -> None:
        code = "import sys\nfrom frontend import shared_mcp_adapter as a\nsys.exit(0 if a.run([]) else 3)\n"
        self.proc = subprocess.Popen([sys.executable, "-c", code], cwd=APP, env=env, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, text=True, encoding="utf-8")
        self.answers: dict[Any, dict[str, Any]] = {}
        self.cond = threading.Condition()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self) -> None:
        assert self.proc.stdout is not None
        for line in self.proc.stdout:
            msg = json.loads(line)
            if "id" in msg:
                with self.cond:
                    self.answers[msg["id"]] = msg
                    self.cond.notify_all()

    def send(self, msgs: list[dict[str, Any]], wait_for: list[Any], timeout: float = 30) -> dict[Any, dict[str, Any]]:
        assert self.proc.stdin is not None
        for msg in msgs:
            self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", **msg}) + "\n")
        self.proc.stdin.flush()
        with self.cond:
            assert self.cond.wait_for(lambda: all(i in self.answers for i in wait_for), timeout), f"no answer to {wait_for}"
            return {i: self.answers[i] for i in wait_for}

    def close(self) -> None:
        if self.proc.stdin is not None:
            self.proc.stdin.close()
        self.proc.wait(timeout=10)
        if self.proc.stdout is not None:
            self.proc.stdout.close()


class HttpClient:
    """Rust's MCP server: ``POST /mcp`` with the session id initialize gave."""

    def __init__(self, backend: RustBackend) -> None:
        self.url = backend.origin + "/mcp"
        self.token = backend.mcp_token
        self.session = ""
        self.pool = ThreadPoolExecutor(8)

    def _post(self, msg: dict[str, Any]) -> dict[str, Any] | None:
        headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream",
                   "X-Ducky-Mcp-Token": self.token}
        if self.session:
            headers["Mcp-Session-Id"] = self.session
        req = urllib.request.Request(self.url, data=json.dumps({"jsonrpc": "2.0", **msg}).encode(), headers=headers)
        with urllib.request.urlopen(req, timeout=60) as resp:
            self.session = resp.headers.get("Mcp-Session-Id") or self.session
            raw = resp.read()
        return json.loads(raw) if raw else None

    def send(self, msgs: list[dict[str, Any]], wait_for: list[Any], timeout: float = 30) -> dict[Any, dict[str, Any]]:
        if msgs and msgs[0].get("method") == "initialize":  # the session first, then the rest
            first = self._post(msgs[0])
            futures = [self.pool.submit(self._post, m) for m in msgs[1:]]
            answers = [first] + [f.result(timeout) if m.get("id") in wait_for else None for f, m in zip(futures, msgs[1:])]
        else:
            futures = [self.pool.submit(self._post, m) for m in msgs]
            answers = [f.result(timeout) if m.get("id") in wait_for else None for f, m in zip(futures, msgs)]
        got = {a["id"]: a for a in answers if a}
        return {i: got[i] for i in wait_for}

    def close(self) -> None:
        self.pool.shutdown(wait=False, cancel_futures=True)


@pytest.fixture
def tool_server(tmp_path, monkeypatch):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    for name in ("UEFN_DUCKY_SHARED_MCP_SLOT", "UEFN_DUCKY_APP_VERSION", "DUCKY_CONV_ID"):
        monkeypatch.delenv(name, raising=False)
    server = FakeToolServer(tmp_path / "UEFN-Ducky")
    yield server
    server.close()


@pytest.fixture(params=["python", "rust"])
def client(request, tool_server, monkeypatch):
    monkeypatch.setenv("DUCKY_CONV_ID", "chat-1")
    if request.param == "python":
        made: Any = StdioClient(dict(os.environ))
    else:
        exe = backend_exe()
        if exe is None:
            pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
        backend = RustBackend(exe)
        request.addfinalizer(backend.close)
        made = HttpClient(backend)
    init = {"id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                                                         "clientInfo": {"name": "test", "version": "1"}}}
    made.initialized = made.send([init], [0])[0]
    yield made
    made.close()


def test_lists_the_tool_servers_tools(client, tool_server) -> None:
    assert client.initialized["result"]["serverInfo"]["name"] == "uefn-ducky"
    assert client.initialized["result"]["protocolVersion"] == "2025-06-18"
    for n in (1, 2):  # the second one may come from the kept list: the same rows
        listed = client.send([{"id": n, "method": "tools/list", "params": {}}], [n])[n]["result"]
        if isinstance(client, StdioClient):
            assert listed["tools"] == tool_server.rows
        else:  # the app's Rust builds its list from the contract (plugin_gate::tools_list), not the stand-in's 30
            assert {t["name"] for t in tool_server.rows} <= {t["name"] for t in listed["tools"]}
    assert tool_server.hellos[0]["identity"].get("conv_id") == "chat-1"


# Not in Rust's table: Rust passes them through (skill_search and ducky_call_tool run in Rust now).
CALLS = [("blender_scene_info", {"query": f"verse {i}"}) for i in range(10)] + [
    ("blender_render", {"frame": i}) for i in range(10)]


def test_twenty_calls_pass_through(client) -> None:
    msgs = [{"id": 100 + i, "method": "tools/call", "params": {"name": n, "arguments": a}} for i, (n, a) in enumerate(CALLS)]
    answers = client.send(msgs, [m["id"] for m in msgs])
    for msg in msgs:
        text = json.dumps({"name": msg["params"]["name"], "arguments": msg["params"]["arguments"]}, sort_keys=True)
        assert answers[msg["id"]]["result"] == {"content": [{"type": "text", "text": text}], "isError": False}


def test_a_hung_call_holds_no_other(client, tool_server) -> None:
    hang = {"id": 200, "method": "tools/call", "params": {"name": "hang", "arguments": {}}}
    quick = {"id": 201, "method": "tools/call", "params": {"name": "skill_search", "arguments": {}}}
    try:
        answers = client.send([hang, quick], [201], timeout=10)
        assert answers[201]["result"]["isError"] is False
    finally:
        tool_server.finish_calls()  # the backend ends only once its requests have


def test_a_tool_server_error(client) -> None:
    answer = client.send([{"id": 300, "method": "tools/call", "params": {"name": "broken", "arguments": {}}}], [300])[300]
    assert "broken tool" in json.dumps(answer)


@pytest.mark.parametrize(("name", "arguments"), [
    ("workspace_read_file", {}), ("skill_search", {}), ("execute_python", {}), ("unreal__call_tool", {}),
    ("ducky_call_tool", {"name": "blender_render"}), ("ducky_call_tool", {"name": "ducky_ask_user"}),
    ("ducky_ask_user", {}), ("workspace_find", {}), ("workspace_compile_verse", {}),
    ("ducky_call_tool", {"name": "workspace_push_verse_changes"}),
])
def test_limits_and_refusals_match(name, arguments, tool_server) -> None:
    """A call past its limit hears the same words from both (Python's own deadline answers
    first; Rust's backstop uses its limit and words)."""
    from backend.bridge import call_limits
    from backend.mcp_plugins import epic

    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
    # The fresh Rust backend has probed no editor; an Unreal Editor probe another test left in
    # this worker's cache would give Python's unreal__ calls no limit.
    epic.invalidate_epic_mcp_probe()
    inner = arguments.get("name") if name == "ducky_call_tool" else name
    limit = call_limits.call_limit(name, inner)
    backend = RustBackend(exe)
    try:
        status, reply = backend.request("/__rs/mcp/limit", {"name": name, "arguments": arguments})
    finally:
        backend.close()
    assert status == 200
    assert (reply["inner"], reply["limit"]) == (inner, limit)
    if limit is None:
        assert reply["message"] is None
    elif inner == "execute_python" or inner.startswith("unreal__"):
        assert reply["message"] == call_limits._no_answer(inner, limit)["message"]
    else:
        assert reply["message"] == call_limits.timed_out_message(inner, limit)

"""The UEFN listener bridge and nested MCP servers, Python's (``backend.bridge.client``,
``editor_gateway``, ``mcp_plugins.client_pool``) and Rust's (``src/bridge``, ``src/mcp/nested``).

Everything here talks to stand-ins on 127.0.0.1: a fake listener and a fake nested MCP
server, never a running UEFN or its windows.
"""

from __future__ import annotations

import contextlib
import json
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

from .parity_harness import RustBackend, backend_exe


class FakeListener:
    """The UEFN listener: ``GET /`` health, ``POST /`` one command."""

    def __init__(self) -> None:
        self.calls: list[dict[str, Any]] = []
        self.answers: dict[str, Any] = {}  # a command's own result, for a test that needs one
        self.current = ""
        self.release = threading.Event()
        fake = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def _send(self, status: int, body: Any) -> None:
                raw = json.dumps(body).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:  # noqa: N802
                self._send(200, {"status": "ok", "busy": bool(fake.current), "current_command": fake.current})

            def do_POST(self) -> None:  # noqa: N802
                msg = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)) or b"{}")
                fake.calls.append({**msg, "listener_header": self.headers.get("X-Ducky-Listener")})
                command, params = msg.get("command"), msg.get("params") or {}
                if command == "busy_cmd":
                    return self._send(503, {"error": "Listener busy"})
                if command == "hang":
                    fake.release.wait(15)
                if command == "fail_cmd":
                    return self._send(200, {"success": False, "error": "boom", "traceback": "Traceback: line 1"})
                count = sum(1 for c in fake.calls if c.get("command") == command)
                said = fake.answers.get(command, {"command": command, "params": params, "count": count})
                self._send(200, {"success": True, "result": said})

            def log_message(self, *args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.release.set()
        self.server.shutdown()
        self.server.server_close()


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class PythonBridge:
    name = "python"

    def __init__(self, monkeypatch) -> None:
        from backend.bridge import bridge_version, client, editor_gateway
        from backend.tools.core import uefn_modal, uefn_popups

        self.client = client
        # A UEFN process is "running" (the stand-in answers for it); no window looks, no logs.
        monkeypatch.setattr(client, "_uefn_closed", lambda: False)
        monkeypatch.setattr(client, "_record_editor_change", lambda *a, **k: None)
        monkeypatch.setattr(client, "_record_bridge_error", lambda *a, **k: None)
        monkeypatch.setattr(client, "_island_lock_refusal", lambda *a, **k: "")
        # Never presses a real window on this PC.
        monkeypatch.setattr(client, "_auto_dismiss_save_modal", lambda *a: False)
        monkeypatch.setattr(bridge_version, "ensure_current", lambda: None)
        monkeypatch.setattr(uefn_modal, "save_modal_watchdog", lambda *a, **k: contextlib.nullcontext([]))
        monkeypatch.setattr(uefn_modal, "find_uefn_save_dialog", lambda: None)
        monkeypatch.setattr(uefn_popups, "blocked_call_hint", lambda: "")
        monkeypatch.setattr(editor_gateway, "_note_heavy", lambda *a: None)
        monkeypatch.setattr(editor_gateway, "_after_heavy", lambda *a: None)
        client._invalidate_cache()
        self.gateway = editor_gateway

    def send(self, port: int, command: str, params: dict | None = None, timeout: float = 30.0, chat: str = "") -> dict:
        self.client.set_port_override(port)
        try:
            return {"ok": True, "result": self.client.send_command(command, params, timeout)}
        except TimeoutError as e:
            return {"ok": False, "kind": "TimeoutError", "error": str(e).rstrip()}
        except ConnectionError as e:
            return {"ok": False, "kind": "ConnectionError", "error": str(e).rstrip()}
        except RuntimeError as e:
            return {"ok": False, "kind": "RuntimeError", "error": str(e).rstrip()}

    def health(self, port: int) -> Any:
        return self.client.listener_get_health(port, timeout=1.0)

    def lease(self, chat: str, op: str) -> bool:
        return self.gateway.try_lease(chat, op)

    def close(self) -> None:
        self.client.set_port_override(None)
        self.client._invalidate_cache()


class RustBridge:
    name = "rust"

    def __init__(self, backend: RustBackend) -> None:
        self.backend = backend

    def send(self, port: int, command: str, params: dict | None = None, timeout: float = 30.0, chat: str = "") -> dict:
        status, reply = self.backend.request("/__rs/bridge/send", {"port": port, "command": command, "params": params or {},
                                                                   "timeout": timeout, "chat": chat})
        assert status == 200, reply
        return reply

    def health(self, port: int) -> Any:
        return self.backend.request("/__rs/bridge/health", {"port": port, "timeout": 1.0})[1]["health"]

    def lease(self, chat: str, op: str) -> bool:
        return self.backend.request("/__rs/bridge/lease", {"chat": chat, "op": op})[1]["taken"]

    def close(self) -> None:
        self.backend.close()


def _rust_backend(monkeypatch, tmp_path) -> RustBackend:
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    return RustBackend(exe)


@pytest.fixture
def listener():
    fake = FakeListener()
    yield fake
    fake.close()


@pytest.fixture(params=["python", "rust"])
def bridge(request, monkeypatch, tmp_path, listener):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    made = PythonBridge(monkeypatch) if request.param == "python" else RustBridge(_rust_backend(monkeypatch, tmp_path))
    yield made
    listener.release.set()  # the backend ends only once its requests have
    made.close()


def test_a_command_and_its_result(bridge, listener) -> None:
    out = bridge.send(listener.port, "spawn_actor", {"b": 1, "a": "x"})
    assert out == {"ok": True, "result": {"command": "spawn_actor", "params": {"b": 1, "a": "x"}, "count": 1}}
    assert listener.calls[-1]["listener_header"] == "1"


def test_reads_are_cached_and_a_write_drops_them(bridge, listener) -> None:
    first = bridge.send(listener.port, "get_level_info", {"x": 1})
    assert bridge.send(listener.port, "get_level_info", {"x": 1}) == first  # from the cache
    bridge.send(listener.port, "spawn_actor", {})
    assert bridge.send(listener.port, "get_level_info", {"x": 1})["result"]["count"] == 2


def test_a_failed_command(bridge, listener) -> None:
    assert bridge.send(listener.port, "fail_cmd") == {
        "ok": False, "kind": "RuntimeError", "error": "UEFN command 'fail_cmd' failed: boom\nTraceback: line 1"}


def test_uefn_closed_is_the_offline_answer(bridge) -> None:
    from backend.bridge import client

    port = _free_port()
    out = bridge.send(port, "get_level_info")
    assert out == {"ok": False, "kind": "ConnectionError", "error": str(client._offline_error(port))}


def test_a_busy_listener_fails_fast_with_the_same_words(bridge, listener) -> None:
    from backend.bridge.serial import BUSY_HINT

    listener.current = "get_level_info"  # not a save command: no Save-prompt words
    out = bridge.send(listener.port, "busy_cmd", timeout=30.0)
    assert out == {"ok": False, "kind": "RuntimeError", "error": (
        "Editor busy running `get_level_info` — do not re-issue `busy_cmd`, wait for the current command to "
        f"finish. {BUSY_HINT}")}


def test_a_hung_command_times_out_and_holds_no_health_read(bridge, listener) -> None:
    answers: dict[str, Any] = {}
    worker = threading.Thread(target=lambda: answers.update(out=bridge.send(listener.port, "hang", timeout=2.0)))
    worker.start()
    time.sleep(0.3)
    began = time.monotonic()
    assert bridge.health(listener.port)["status"] == "ok"  # not behind the listener lock
    assert time.monotonic() - began < 1.5
    worker.join(20)
    assert answers["out"] == {"ok": False, "kind": "TimeoutError", "error": "Command 'hang' timed out after 2.0s."}


def test_the_editor_lease_is_one_file_for_both(monkeypatch, tmp_path) -> None:
    """A lease Python takes holds Rust's write for another chat, and the other way round."""
    python = PythonBridge(monkeypatch)
    rust = RustBridge(_rust_backend(monkeypatch, tmp_path))
    try:
        assert python.lease("chat-a", "spawn_actor")
        assert not rust.lease("chat-b", "spawn_actor")
        assert rust.lease("chat-a", "set_actor")  # the holder renews it
        python.gateway.release_lease("chat-a")
        assert rust.lease("chat-b", "spawn_actor")
        assert not python.lease("chat-a", "spawn_actor")
    finally:
        rust.close()


class FakeNested:
    """A nested MCP server over streamable HTTP (JSON answers, one session id)."""

    def __init__(self) -> None:
        self.release = threading.Event()
        fake = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self) -> None:  # noqa: N802
                msg = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)) or b"{}")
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
                    result = {"tools": [{"name": "describe_toolsets", "inputSchema": {"properties": {"toolset_names": {"type": "array"}}}}]}
                elif method == "tools/call" and params.get("name") in ("list_toolsets", "describe_toolsets", "call_tool"):
                    # Epic's live catalog (made-up names): one toolset, one tool.
                    args = params.get("arguments") or {}
                    text = {"list_toolsets": "Other.Devices",
                            "describe_toolsets": json.dumps({"toolsets": [{"name": "Other.Devices", "tools": [{"name": "ListAssets"}]}]})
                            }.get(params["name"]) or ("done" if (args.get("toolset_name"), args.get("tool_name")) == ("Other.Devices", "ListAssets")
                                                      else f"Toolset '{args.get('toolset_name')}' not found")
                    result = {"content": [{"type": "text", "text": text}]}
                elif method == "tools/call":
                    name = params.get("name")
                    if name == "slow":
                        fake.release.wait(10)
                    text = {"missing": "Unknown tool missing", "err": "bad input"}.get(name, json.dumps(params.get("arguments")))
                    result = {"content": [{"type": "text", "text": text}], "isError": name == "err"}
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
        self.release.set()
        self.server.shutdown()
        self.server.server_close()


def test_nested_calls_say_what_python_says(monkeypatch, tmp_path) -> None:
    from backend.bridge.call_limits import _no_answer
    from backend.mcp_plugins.client_pool import _TOGGLE_HINT

    nested = FakeNested()
    backend = _rust_backend(monkeypatch, tmp_path)

    def call(tool: str, server: str = "blender", **extra: Any) -> dict:
        body = {"server": server, "url": nested.url, "tool": tool, "arguments": {"x": 1}, **extra}
        return backend.request("/__rs/mcp/nested", body)[1]

    try:
        assert call("echo") == {"ok": True, "text": json.dumps({"x": 1})}
        assert call("err") == {"ok": False, "error": "blender err failed: bad input"}
        assert call("missing", server="unreal-mcp") == {"ok": False, "error": "Epic MCP: Unknown tool missing"}
        # A name Epic does not have goes out once more under its live name, or fails naming the closest.
        moved = call("call_tool", server="unreal-mcp", arguments={"toolset_name": "OldSet.Devices", "tool_name": "ListAssets"})
        assert moved == {"ok": True, "text": "[Ducky: OldSet.Devices.ListAssets is not in this editor; called Other.Devices.ListAssets, its live name.]\ndone"}
        unknown = call("call_tool", server="unreal-mcp", arguments={"toolset_name": "Other.Devices", "tool_name": "ListAsset"})
        assert unknown == {"ok": False, "error": "Epic MCP: Toolset 'Other.Devices' not found\nHint: Closest live tools: Other.Devices.ListAssets."}
        late = call("slow", deadline=1.0)
        assert late == {"ok": False, "error": (
            "Nested MCP 'blender' tool 'slow' timed out after 1s — server reachable but unresponsive. If the app this "
            "server drives shows a dialog, ducky_app_popups(app=...) shows it and ducky_app_popup_press answers it. "
            f"Else use the Ducky fallback tool for this step; {_TOGGLE_HINT}")}
        epic_late = call("slow", server="unreal-mcp", uefn=True, deadline=1.0)
        assert epic_late == {"ok": False, "error": json.dumps(_no_answer("unreal__slow", 1.0))}
        nested.close()
        gone = call("echo", server="other")
        assert gone["ok"] is False and gone["error"].startswith("Nested MCP 'other' session unavailable for tool 'echo': ")
        assert gone["error"].endswith(_TOGGLE_HINT)
    finally:
        nested.close()
        backend.close()

"""The listener refuses browsers and DNS rebinding: only Ducky's own client may run commands."""

from __future__ import annotations

import json
import socket
import sys
import types
import urllib.error
import urllib.request
from pathlib import Path

import pytest

_LISTENER_ROOT = Path(__file__).resolve().parents[1]


@pytest.fixture
def runtime(monkeypatch):
    unreal = types.ModuleType("unreal")
    unreal.log = unreal.log_warning = unreal.log_error = lambda *_a, **_k: None
    unreal.register_slate_post_tick_callback = lambda _fn: object()
    unreal.unregister_slate_post_tick_callback = lambda _h: None
    monkeypatch.setitem(sys.modules, "unreal", unreal)
    for name in [m for m in sys.modules if m == "listener" or m.startswith("listener.")]:
        monkeypatch.delitem(sys.modules, name)
    tick = types.ModuleType("listener.tick")
    tick.tick_handler = lambda _dt: None
    status_window = types.ModuleType("listener.status_window")
    status_window.MCPStatusWindow = object
    monkeypatch.setitem(sys.modules, "listener.tick", tick)
    monkeypatch.setitem(sys.modules, "listener.status_window", status_window)
    monkeypatch.setattr(sys, "path", [str(_LISTENER_ROOT), *sys.path])
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    monkeypatch.setenv("UEFN_DUCKY_LISTENER_PORT", str(port))

    import listener.runtime as rt

    rt.start_listener(show_status=False)
    yield port
    if unreal._mcp_server is not None:
        rt.stop_listener()


def _status(port: int, method: str, headers: dict[str, str]) -> int:
    body = json.dumps({"command": "execute_python", "params": {"code": "x=1"}}).encode() if method == "POST" else None
    req = urllib.request.Request(f"http://127.0.0.1:{port}/", data=body, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=3) as resp:
            return resp.status
    except urllib.error.HTTPError as e:
        return e.code


def test_request_trusted_rules(runtime):
    from listener.http import request_trusted

    ok = {"Host": "127.0.0.1:4200", "X-Ducky-Listener": "1"}
    assert request_trusted(ok, post=True)
    assert request_trusted({"Host": "localhost:4200"}, post=False)
    assert request_trusted({"Host": "[::1]:4200", "X-Ducky-Listener": "1"}, post=True)
    assert not request_trusted({"Host": "127.0.0.1:4200"}, post=True)  # no header
    assert not request_trusted({**ok, "Origin": "https://evil.example"}, post=True)
    assert not request_trusted({**ok, "Origin": "null"}, post=True)
    assert not request_trusted({**ok, "Host": "evil.example:4200"}, post=True)  # DNS rebinding
    assert not request_trusted({**ok, "Host": "127.0.0.1.evil.example"}, post=True)
    assert not request_trusted({"X-Ducky-Listener": "1"}, post=True)  # no Host


def _health(port: int) -> dict:
    with urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=3) as resp:
        return json.loads(resp.read())


def test_health_names_the_running_command_and_the_window_that_holds_it(runtime):
    """Nov 13 2026: create_physics_asset_for_mesh sat 7 minutes behind UEFN's "Message" [OK]
    box. Health said busy and named get_skeletal_mesh_info, the command that ran before it."""
    import time

    unreal = sys.modules["unreal"]
    from listener.state import metrics

    port = runtime
    metrics["last_command"] = "get_skeletal_mesh_info"
    unreal._mcp_in_flight = True
    unreal._mcp_in_flight_since = time.time() - 426
    unreal._mcp_dispatching = True
    unreal._mcp_current_command = "create_physics_asset_for_mesh"
    health = _health(port)
    assert health["current_command"] == "create_physics_asset_for_mesh"
    assert health["in_window_sec"] == 0  # working: no tick has run inside it

    unreal._mcp_nested_since = time.time() - 400  # the editor has ticked inside it for 400 s
    unreal._mcp_nested_last = time.time()
    assert 399 <= _health(port)["in_window_sec"] <= 402

    unreal._mcp_nested_last = time.time() - 30  # no tick inside it since: the window closed
    assert _health(port)["in_window_sec"] == 0
    unreal._mcp_in_flight = unreal._mcp_dispatching = False
    assert _health(port)["current_command"] == ""


def test_a_command_during_a_reload_is_refused_until_the_swap(runtime):
    """Between restart_listener and _swap_tick a command would run on the old dispatch
    table: it is told busy (503) instead, and the reload's claim survives the restart."""
    unreal = sys.modules["unreal"]
    from listener.runtime import abort_pending_commands

    port = runtime
    trusted = {"Content-Type": "application/json", "X-Ducky-Listener": "1"}
    unreal._mcp_reload_in_progress = True
    unreal._mcp_in_flight = True  # the reload's claim
    abort_pending_commands("listener restarting")  # what stop_listener runs
    assert unreal._mcp_in_flight, "the reload keeps its claim across the restart"
    unreal._mcp_in_flight = False  # even with no claim, the reload flag alone refuses
    assert _status(port, "POST", trusted) == 503
    unreal._mcp_reload_in_progress = False
    abort_pending_commands("listener restarting")
    assert not unreal._mcp_in_flight


@pytest.mark.skipif(sys.platform != "win32", reason="SO_REUSEADDR only shares a listening port on Windows")
def test_a_second_listener_cannot_take_the_same_port(runtime, monkeypatch):
    import listener.runtime as rt
    from listener.http import MCPHTTPServer, MCPRequestHandler

    port = runtime
    with pytest.raises(OSError):
        MCPHTTPServer(("127.0.0.1", port), MCPRequestHandler)
    monkeypatch.setattr(rt, "listener_bind_port_range", lambda: (port, port))
    with pytest.raises(RuntimeError, match="No free port"):
        rt._find_free_port()


def test_with_a_secret_file_a_post_must_carry_it(runtime, tmp_path, monkeypatch):
    from listener.http import SECRET_HEADER, secret_ok

    port = runtime
    assert secret_ok({})  # no secret file: an older Ducky, the header rule alone
    secret = tmp_path / "local_secret"
    secret.write_text("abc123\n", encoding="utf-8")
    monkeypatch.setenv("UEFN_DUCKY_LOCAL_SECRET_FILE", str(secret))
    assert not secret_ok({})
    assert not secret_ok({SECRET_HEADER: "wrong"})
    assert secret_ok({SECRET_HEADER: "abc123"})
    trusted = {"Content-Type": "application/json", "X-Ducky-Listener": "1"}
    assert _status(port, "POST", trusted) == 403
    secret.write_text("def456", encoding="utf-8")  # a relaunch writes a new one
    assert not secret_ok({SECRET_HEADER: "abc123"})


def _raw_post(port: int, body: bytes, length: str) -> int:
    with socket.create_connection(("127.0.0.1", port), timeout=3) as s:
        head = (
            f"POST / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Ducky-Listener: 1\r\n"
            f"Content-Type: application/json\r\nContent-Length: {length}\r\n\r\n"
        )
        s.sendall(head.encode() + body)
        return int(s.recv(64).split(b" ", 2)[1])


def test_a_negative_length_or_a_non_object_body_gets_400(runtime):
    port = runtime
    assert _raw_post(port, b"", "-1") == 400  # answered at once, never a read to EOF
    for body in (b"[]", b'"x"', b"3"):
        assert _raw_post(port, body, str(len(body))) == 400


def test_only_an_import_may_answer_after_the_short_wait(runtime, monkeypatch, tmp_path):
    """A big model imports for minutes; anything else that slow sits behind a popup."""
    import threading
    import time

    from listener import http
    from listener.state import command_queue, response_events, responses

    port, unreal = runtime, sys.modules["unreal"]
    monkeypatch.setenv("UEFN_DUCKY_LOCAL_SECRET_FILE", str(tmp_path / "none"))
    monkeypatch.setattr(http, "HTTP_TIMEOUT_SEC", 0.1)

    def slow_editor():
        for _ in range(2):
            req_id, _command, _params = command_queue.get(timeout=5)
            time.sleep(0.5)
            responses[req_id] = {"success": True, "result": {}}
            unreal._mcp_in_flight = False
            waiting = response_events.pop(req_id, None)
            if waiting is not None:
                waiting.set()

    editor = threading.Thread(target=slow_editor)
    editor.start()
    for command, answer in (("import_asset", 200), ("get_level_info", 504)):
        body = json.dumps({"command": command}).encode()
        assert _raw_post(port, body, str(len(body))) == answer, command
    editor.join()


def test_errors_file_rotates_past_its_cap(tmp_path, monkeypatch):
    from listener import error_file

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setattr(error_file, "MAX_BYTES", 100)
    monkeypatch.setattr(error_file, "_last_message", None)
    for i in range(10):
        error_file.record_error("editor", f"error number {i} " + "x" * 30)
    path = tmp_path / "UEFN-Ducky" / "errors.jsonl"
    assert path.stat().st_size <= 100 + 200
    assert (tmp_path / "UEFN-Ducky" / "errors.jsonl.1").is_file()


def test_server_refuses_untrusted_requests(runtime):
    port = runtime
    assert _status(port, "GET", {}) == 200
    assert _status(port, "GET", {"Origin": "https://evil.example"}) == 403
    assert _status(port, "GET", {"Host": "evil.example"}) == 403
    # A browser no-cors POST: text/plain, an Origin, no custom header.
    assert _status(port, "POST", {"Content-Type": "text/plain", "Origin": "https://evil.example"}) == 403
    assert _status(port, "POST", {"Content-Type": "application/json"}) == 403

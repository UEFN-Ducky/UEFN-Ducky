"""Restart listener (``src/bridge/revive.rs``). Everything talks to stand-ins on 127.0.0.1: a listener whose health a test turns on
and a nested Epic MCP that answers ``call_tool``."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

from .test_bridge import _free_port, _rust_backend

_LAUNCH_HINT = (
    "In UEFN: Tools → Execute Python Script → %LOCALAPPDATA%/UEFN-Ducky/listener/launch_listener.py, "
    "or restart UEFN."
)


class _Server:
    def __init__(self, handler: type[BaseHTTPRequestHandler], port: int = 0) -> None:
        self.server = ThreadingHTTPServer(("127.0.0.1", port), handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


def _answer(handler: BaseHTTPRequestHandler, status: int, body: Any, headers: dict | None = None) -> None:
    raw = json.dumps(body).encode()
    handler.send_response(status)
    handler.send_header("Content-Type", "application/json")
    for k, v in (headers or {}).items():
        handler.send_header(k, v)
    handler.send_header("Content-Length", str(len(raw)))
    handler.end_headers()
    handler.wfile.write(raw)


class Listener(_Server):
    """``GET /`` health (``up`` or not), ``POST /`` one command."""

    def __init__(self) -> None:
        self.up = False
        self.commands: list[str] = []
        fake = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:  # noqa: N802
                _answer(self, 200 if fake.up else 503, {"status": "ok" if fake.up else "starting"})

            def do_POST(self) -> None:  # noqa: N802
                msg = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)) or b"{}")
                fake.commands.append(msg.get("command"))
                _answer(self, 200, {"success": True, "result": {}})

            def log_message(self, *args: Any) -> None:
                pass

        super().__init__(Handler)


class Epic(_Server):
    """Epic MCP's ``call_tool``: ``python`` says what IsPythonReadyForMainProject answers,
    ``boots`` whether the boot script brings the listener up."""

    def __init__(self, listener: Listener) -> None:
        self.calls: list[str] = []
        self.state: dict[str, Any] = {"python": "false"}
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
                params = msg.get("params") or {}
                result: Any = {}
                if msg.get("method") == "initialize":
                    result = {"protocolVersion": params.get("protocolVersion"), "capabilities": {"tools": {}},
                              "serverInfo": {"name": "fake-epic", "version": "1"}}
                elif msg.get("method") == "tools/call":
                    result = fake.call(params.get("arguments") or {})
                _answer(self, 200, {"jsonrpc": "2.0", "id": msg["id"], "result": result}, {"Mcp-Session-Id": "s-1"})

            def log_message(self, *args: Any) -> None:
                pass

        self.listener = listener
        super().__init__(Handler)
        self.url = f"http://127.0.0.1:{self.port}/mcp"

    def call(self, args: dict) -> dict:
        tool, s = args.get("tool_name"), self.state
        self.calls.append(tool)
        if tool == "execute_python":
            block = (args.get("arguments") or {}).get("script") or {}
            s["script"] = block.get("content", "")
            if s.get("script_refused"):
                return {"content": [{"type": "text", "text": "import refused"}], "isError": True}
            self.listener.up = bool(s.get("boots"))
            return {"content": [{"type": "text", "text": "started"}]}
        if tool == "EnablePythonForMainProject" and s.get("no_project"):
            return {"content": [{"type": "text", "text": "No active UEFN project."}], "isError": True}
        return {"content": [{"type": "text", "text": '{"result":"{\\"returnValue\\":%s}"}' % s["python"]}]}


@pytest.fixture
def stand_ins(monkeypatch, tmp_path):
    listener = Listener()
    epic = Epic(listener)
    # The revive puts back the Documents init and the Fortnite hook: temp folders only.
    for var in ("USERPROFILE", "HOME", "ProgramFiles", "ProgramFiles(x86)", "UEFN_DUCKY_FORTNITE_ROOT"):
        monkeypatch.setenv(var, str(tmp_path / "home"))
    backend = _rust_backend(monkeypatch, tmp_path)

    def run(reload_if_online: bool = True, epic_url: str | None = None) -> tuple[dict, str]:
        body = {"port": listener.port, "epic_url": epic_url or epic.url, "reload_if_online": reload_if_online}
        reply = backend.request("/__rs/bridge/revive", body)[1]
        return reply["result"], reply["source"]

    yield run, listener, epic
    backend.close()
    epic.close()
    listener.close()


def test_listener_up_reloads_and_the_automatic_restart_leaves_it(stand_ins) -> None:
    run, listener, epic = stand_ins
    listener.up = True
    assert run(reload_if_online=False)[0] == {"ok": True, "action": "already_online", "message": "Listener is online."}
    assert run()[0] == {"ok": True, "action": "reloaded", "message": "Listener restarted."}
    assert listener.commands == ["reload_listener"] and epic.calls == []


def test_python_off_gets_enabled(stand_ins) -> None:
    run, _listener, epic = stand_ins
    out, _ = run()
    assert out == {"ok": True, "action": "python_enabled",
                   "message": "Python enabled in UEFN — the listener starts in a few seconds."}
    assert epic.calls == ["IsPythonReadyForMainProject", "EnablePythonForMainProject"]


def test_python_on_starts_the_listener_in_the_open_editor(stand_ins, tmp_path) -> None:
    run, _listener, epic = stand_ins
    epic.state.update(python="true", boots=True)
    out, _ = run()
    assert out == {"ok": True, "action": "listener_started", "message": "Listener started in the open UEFN."}
    assert epic.calls == ["IsPythonReadyForMainProject", "execute_python"]
    script = epic.state["script"]
    # What launch_listener.py does, as top-level code for Epic's execute_python.
    assert script == (
        "import sys\n"
        f"d = {str(tmp_path / 'UEFN-Ducky' / 'listener')!r}\n"
        "if d not in sys.path:\n"
        "    sys.path.insert(0, d)\n"
        "from listener.bootstrap import run as boot\n"
        "boot()\n"
        "print('started')\n"
    )
    compile(script, "boot", "exec")


def test_python_on_with_no_health_names_the_step(stand_ins) -> None:
    run, _listener, epic = stand_ins
    epic.state.update(python="true")
    out, source = run()
    assert out == {"ok": False, "action": "python_already_on", "step": "no_health", "reason": "",
                   "message": "Python is on in UEFN but the listener did not start (no_health). " + _LAUNCH_HINT}
    assert source == "listener_restart.python_already_on.no_health"


def test_python_on_script_refused_names_it(stand_ins) -> None:
    run, _listener, epic = stand_ins
    epic.state.update(python="true", script_refused=True)
    out, source = run()
    assert (out["step"], out["reason"]) == ("boot_refused", "editor_error") and "(boot_refused: editor_error)" in out["message"]
    assert source == "listener_restart.python_already_on.boot_refused.editor_error"


def test_uefn_at_its_project_browser_still_gets_its_listener_started(stand_ins) -> None:
    run, _listener, epic = stand_ins
    epic.state.update(no_project=True, boots=True)
    assert run()[0]["action"] == "listener_started"
    assert epic.calls == ["IsPythonReadyForMainProject", "EnablePythonForMainProject", "execute_python"]


def test_no_island_and_python_really_off_says_why(stand_ins) -> None:
    run, _listener, epic = stand_ins
    epic.state.update(no_project=True, script_refused=True)
    out, source = run()
    assert out["ok"] is False and out["action"] == "failed" and out["first_step"] == "python_enable"
    assert source == "listener_restart.failed.boot_refused.editor_error"
    assert "No active UEFN project" in out["message"] and out["message"].endswith(_LAUNCH_HINT)


def test_uefn_closed(stand_ins) -> None:
    run, _listener, epic = stand_ins
    out, _ = run(epic_url=f"http://127.0.0.1:{_free_port()}/mcp")
    assert out == {"ok": False, "action": "uefn_offline",
                   "message": "UEFN MCP is offline — open a project in UEFN first. " + _LAUNCH_HINT}
    assert epic.calls == []

"""ping / get_log / get_editor_log on both backends against a stand-in listener on 127.0.0.1.

The stand-in's port reaches the Rust backend as ``PORT`` (it inherits the environment, so
the fixture sets it before ``rust_store`` starts) and Python as its pinned port.
"""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

from .test_tools_core import python_call

ANSWERS: dict[str, Any] = {
    "ping": {"success": True, "result": {"status": "ok", "commands": ["ping", "get_log"]}},
    "get_log": {"success": True, "result": {"lines": ["one", "two"]}},
}


class _Listener(BaseHTTPRequestHandler):
    def log_message(self, *args: Any) -> None:
        pass

    def _send(self, body: Any) -> None:
        raw = json.dumps(body).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:  # noqa: N802
        self._send({"status": "ok"})

    def do_POST(self) -> None:  # noqa: N802
        call = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
        command, params = call.get("command"), call.get("params") or {}
        if command == "get_editor_log":
            pick = params.get("regex") or params.get("filter_str") or ""
            lines = [] if pick == "none" else [f"line {params.get('last_n')} {pick}".strip()]
            self._send({"success": True, "result": {"error": "log gone"} if pick == "broken" else {"lines": lines}})
            return
        self._send(ANSWERS.get(command, {"success": False, "error": f"unknown {command}"}))


@pytest.fixture
def stand_in(monkeypatch):
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Listener)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]
    monkeypatch.setenv("PORT", str(port))
    # No UEFN runs here: Python would answer "offline" without connecting to the stand-in.
    monkeypatch.setenv("UEFN_DUCKY_ALWAYS_PROBE_LISTENER", "1")
    from backend.bridge import client

    monkeypatch.setattr(client, "_pinned_port", port)
    monkeypatch.setattr(client, "_discovered_port", port)
    yield port
    server.shutdown()
    server.server_close()


def _rust(rust: Any, name: str, args: dict[str, Any]) -> dict[str, Any]:
    status, reply = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {}})
    assert status == 200, reply
    return reply


CALLS = [
    ("ping", {}),
    ("ping", {"pretty": True}),
    ("get_log", {}),
    ("get_log", {"last_n": 3}),
    ("get_editor_log", {}),
    ("get_editor_log", {"last_n": 5, "filter_str": "warn"}),
    ("get_editor_log", {"filter_str": "warn", "regex": "none"}),
    ("get_editor_log", {"filter_str": "none"}),
    ("get_editor_log", {"regex": "broken"}),
]


@pytest.mark.parametrize("name,args", CALLS, ids=lambda v: v if isinstance(v, str) else json.dumps(v))
def test_listener_reads(stand_in, rust_store, name, args) -> None:
    assert _rust(rust_store, name, args) == python_call(name, args)

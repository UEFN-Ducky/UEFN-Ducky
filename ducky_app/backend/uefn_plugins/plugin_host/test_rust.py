"""plugin_host.rust calls Ducky-Backend's panel methods at DUCKY_BACKEND_ORIGIN."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer

import pytest

from backend.uefn_plugins.plugin_host import rust


class _Backend(BaseHTTPRequestHandler):
    def do_POST(self):  # noqa: N802
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        name = self.path.rsplit("/", 1)[-1]
        reply = {"ok": True, "result": {"name": name, "args": body["args"]}} if name != "nope" else {"ok": False, "error": "refused"}
        data = json.dumps(reply).encode()
        self.send_response(200 if reply["ok"] else 400)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_a):
        pass


@pytest.fixture
def backend(monkeypatch):
    srv = HTTPServer(("127.0.0.1", 0), _Backend)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    monkeypatch.setenv(rust.ORIGIN_ENV, f"http://127.0.0.1:{srv.server_port}/")
    yield srv
    srv.shutdown()
    srv.server_close()


def test_call_returns_the_result(backend):
    assert rust.call("get_key_status", ["openai"]) == {"name": "get_key_status", "args": ["openai"]}


def test_a_refusal_raises(backend):
    with pytest.raises(RuntimeError, match="refused"):
        rust.call("nope")


def test_no_backend_named_raises(monkeypatch):
    monkeypatch.delenv(rust.ORIGIN_ENV, raising=False)
    with pytest.raises(RuntimeError, match="DUCKY_BACKEND_ORIGIN"):
        rust.call("get_key_status")

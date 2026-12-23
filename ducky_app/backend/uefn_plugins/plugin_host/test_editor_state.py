"""plugin_api.get_state reads the editor state the window reported to Ducky-Backend."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer

import pytest

from backend import plugin_api
from backend.uefn_plugins.plugin_host import rust

_REPORTED = {"content/verse/game.verse": {"line": 3, "column": 7, "vimMode": "insert"}}


class _Backend(BaseHTTPRequestHandler):
    """Answers ``get_editor_state`` as Ducky-Backend does: the tab's state, or null."""

    def do_POST(self):  # noqa: N802
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert self.path.endswith("/__panel_api/get_editor_state"), self.path
        path = str(body["args"].get("relative_path") or "").replace("\\", "/").lower()
        data = json.dumps({"ok": True, "result": _REPORTED.get(path)}).encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_a):
        pass


@pytest.fixture
def backend(monkeypatch):
    srv = HTTPServer(("127.0.0.1", 0), _Backend)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    monkeypatch.setenv(rust.ORIGIN_ENV, f"http://127.0.0.1:{srv.server_port}")
    yield srv
    srv.shutdown()
    srv.server_close()


def test_a_state_reported_to_rust_comes_back_from_get_state(backend):
    assert plugin_api.get_state("Content/Verse/game.verse") == {"line": 3, "column": 7, "vimMode": "insert"}


def test_a_tab_no_editor_reported_is_none_not_an_error(backend):
    assert plugin_api.get_state("Content/Verse/other.verse") is None
    assert plugin_api.get_state("") is None


def test_no_backend_is_none_not_an_error(monkeypatch):
    monkeypatch.delenv(rust.ORIGIN_ENV, raising=False)
    assert plugin_api.get_state("Content/Verse/game.verse") is None

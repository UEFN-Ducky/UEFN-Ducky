"""A plugin shows a file in the running Ducky's editor."""

from __future__ import annotations

import http.server
import json
import threading
from pathlib import Path

import pytest

from backend.uefn_plugins.plugin_host import events, rust
from frontend import open_files


@pytest.fixture
def ducky(monkeypatch: pytest.MonkeyPatch):
    """A server in Ducky-Backend's place: what it was sent, and the status it answers with."""
    state: dict = {"asked": [], "status": 200}

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self) -> None:  # noqa: N802 -- http.server's name
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            state["asked"].append((self.path, body, self.headers.get("X-Ducky-Local-Secret")))
            self.send_response(state["status"])
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *_args: object) -> None:
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    monkeypatch.setenv(rust.ORIGIN_ENV, f"http://127.0.0.1:{server.server_port}")
    monkeypatch.setattr(events, "local_secret_headers", lambda: {"X-Ducky-Local-Secret": "ab12"})
    monkeypatch.setattr(open_files, "_opened_outside", set())
    yield state
    server.shutdown()
    server.server_close()


def test_the_running_ducky_gets_the_files(ducky, tmp_path: Path) -> None:
    draft = str(tmp_path / "plugin.json")
    assert open_files.dispatch_open_files([f" {draft} ", ""]) is True
    assert ducky["asked"] == [("/__panel_open_files", {"paths": [draft]}, "ab12")]
    assert open_files.outside_allowed(draft)


def test_a_refusal_or_no_ducky_is_false(ducky, monkeypatch, tmp_path: Path) -> None:
    ducky["status"] = 403
    assert open_files.dispatch_open_files([str(tmp_path / "a.txt")]) is False
    monkeypatch.delenv(rust.ORIGIN_ENV)
    assert open_files.dispatch_open_files([str(tmp_path / "a.txt")]) is False
    assert len(ducky["asked"]) == 1


def test_nothing_to_open_asks_nobody(ducky) -> None:
    assert open_files.dispatch_open_files(["", "  "]) is False
    assert ducky["asked"] == []

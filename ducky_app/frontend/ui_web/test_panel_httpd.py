"""Python's events and remote sign-out reach the Rust backend, which has the windows and the sessions."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer

import pytest

from backend.uefn_plugins import rtc
from backend.uefn_plugins.plugin_host import events, rust
from frontend.ui_web import panel_httpd


@pytest.fixture
def sent(monkeypatch):
    got: list[dict] = []
    monkeypatch.setenv(rust.ORIGIN_ENV, "http://127.0.0.1:1")
    monkeypatch.setattr(events, "push_ui_event", got.append)
    return got


def test_events_go_to_the_backend(sent) -> None:
    panel_httpd.publish_panel_events([{"type": "a"}, {"type": "b"}])
    assert sent == [{"type": "a"}, {"type": "b"}]


def test_a_process_without_a_backend_sends_nothing(sent, monkeypatch) -> None:
    monkeypatch.delenv(rust.ORIGIN_ENV)
    panel_httpd.publish_panel_events([{"type": "a"}])
    assert sent == []


def test_a_live_links_ask_reaches_the_window(sent) -> None:
    """It went to a list nobody read: every link timed out with "No UEFN Ducky window answered"."""
    rtc.Bridge().close("pc-2")
    assert sent == [{"type": "rtc_cmd", "op": "close", "peer": "pc-2"}]


def test_kick_all_remote_signs_out_in_the_rust_server(monkeypatch) -> None:
    asked: list[str] = []

    class Backend(BaseHTTPRequestHandler):
        def do_POST(self) -> None:
            self.rfile.read(int(self.headers["Content-Length"]))
            asked.append(self.path)
            body = json.dumps({"ok": True, "result": {}}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args) -> None:
            pass

    server = HTTPServer(("127.0.0.1", 0), Backend)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    monkeypatch.setenv(rust.ORIGIN_ENV, f"http://127.0.0.1:{server.server_address[1]}")
    try:
        panel_httpd.kick_all_remote()
    finally:
        server.shutdown()
        server.server_close()
    assert asked == ["/__panel_api/remote_sign_out_all"]


def test_kick_all_remote_without_a_backend_does_not_stop_a_sign_out(monkeypatch) -> None:
    monkeypatch.delenv(rust.ORIGIN_ENV, raising=False)
    panel_httpd.kick_all_remote()

"""A terminal's WebSocket takes only the client Ducky handed its ws_url to."""

from __future__ import annotations

import base64
import os
import socket
import time
from urllib.parse import urlsplit

from frontend.ui_web.terminal.bridge import TerminalBridge
from frontend.ui_web.terminal.ws_util import upgrade_allowed


def _upgrade(target: str, origin: str = "") -> bytes:
    key = base64.b64encode(os.urandom(16)).decode()
    extra = f"Origin: {origin}\r\n" if origin else ""
    return (f"GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n{extra}\r\n").encode()


def test_upgrade_rules():
    assert upgrade_allowed(_upgrade("/?t=abc"), "abc")
    assert upgrade_allowed(_upgrade("/?t=abc", "http://127.0.0.1:8770"), "abc")
    assert not upgrade_allowed(_upgrade("/"), "abc")
    assert not upgrade_allowed(_upgrade("/?t=abd"), "abc")
    assert not upgrade_allowed(_upgrade("/?t=abc", "https://evil.example"), "abc")
    assert not upgrade_allowed(_upgrade("/?t="), "")


def _first_answer(port: int, target: str) -> bytes:
    with socket.create_connection(("127.0.0.1", port), timeout=5) as s:
        s.sendall(_upgrade(target))
        data = b""
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            chunk = s.recv(4096)
            if not chunk:
                break
            data += chunk
            if b"\r\n\r\n" in data and (data.startswith(b"HTTP/1.1 403") or b"kept" in data):
                break
        return data


def test_a_client_without_the_token_gets_no_replay_and_no_slot():
    typed: list[str] = []
    bridge = TerminalBridge(on_input=typed.append, on_resize=lambda c, r: None, get_replay=lambda: "kept secret")
    bridge.start()
    try:
        url = urlsplit(bridge.ws_url)
        assert url.query.startswith("t=")
        refused = _first_answer(url.port, "/")
        assert refused.startswith(b"HTTP/1.1 403") and b"kept" not in refused
        allowed = _first_answer(url.port, f"/?{url.query}")
        assert allowed.startswith(b"HTTP/1.1 101") and b"kept" in allowed
    finally:
        bridge.stop()

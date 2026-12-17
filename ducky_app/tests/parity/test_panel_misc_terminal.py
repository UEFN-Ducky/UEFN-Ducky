"""A terminal's paced WebSocket (``lag/output_pacer``, ``terminal/ws_util``, ``terminal/bridge``)
ported to ``panel_misc/{pacer,ws}.rs``: the same frames for the same output and clock, the
same handshake bytes, and a real shell's bridge driven by a raw WebSocket client."""

from __future__ import annotations

import base64
import json
import math
import os
import socket
import sys
import time
from typing import Any, Callable

import pytest

from frontend.ui_web.lag.output_pacer import OutputPacer
from frontend.ui_web.terminal.bridge import TerminalBridge
from frontend.ui_web.terminal.ws_util import _send_ws, parse_ws_frame_ex, websocket_upgrade_response, ws_accept_key

_KEYS = ["dGhlIHNhbXBsZSBub25jZQ==", "", "x" * 40]
_DATA = ["", "hi", "é" * 62, "a" * 125, "a" * 126, "a" * 65535, "a" * 65536]


def _ok(rust: Any, path: str, body: dict) -> Any:
    status, reply = rust.request(path, body)
    assert status == 200, reply
    return reply


def test_the_handshake_and_frames_are_ws_utils(rust_store) -> None:
    class Sink:
        def __init__(self) -> None:
            self.out = b""

        def sendall(self, data: bytes) -> None:
            self.out += bytes(data)

    for key in _KEYS:
        assert _ok(rust_store, "/__rs/terminal_ws/accept_key", {"key": key}) == ws_accept_key(key)
        assert _ok(rust_store, "/__rs/terminal_ws/upgrade", {"key": key}).encode() == websocket_upgrade_response(key)
    for opcode in (0x81, 0x82, 0x8A):
        for data in _DATA:
            sink = Sink()
            _send_ws(sink, opcode, data.encode())  # type: ignore[arg-type]
            ours = _ok(rust_store, "/__rs/terminal_ws/frame", {"opcode": opcode, "data": data})
            assert base64.b64decode(ours) == sink.out, (opcode, len(data))


_OPS: list[list[dict]] = [
    # Shown: the first frame at once, then batched to the frame gap; flush ignores the gap.
    [{"op": "push", "text": "a", "now": 0.0}, {"op": "push", "text": "b", "now": 0.01}, {"op": "push", "text": "c", "now": 0.02},
     {"op": "tick", "now": 0.02}, {"op": "tick", "now": 0.034}, {"op": "push", "text": "", "now": 0.05},
     {"op": "push", "text": "d", "now": 0.05}, {"op": "push", "text": "e", "now": 0.06}, {"op": "flush", "now": 0.061}],
    # Hidden: one status a second, then the reset and the replay when shown.
    [{"op": "visible", "value": False, "now": 0.0}, {"op": "push", "text": "héllo", "now": 0.1}, {"op": "push", "text": "xy", "now": 0.5},
     {"op": "tick", "now": 0.9}, {"op": "tick", "now": 1.1}, {"op": "push", "text": "z", "now": 1.2}, {"op": "visible", "value": True, "now": 1.3},
     {"op": "push", "text": "q", "now": 1.31}, {"op": "tick", "now": 1.4}],
    # Hiding drops the unsent text into the replay; an attach clears it.
    [{"op": "push", "text": "a", "now": 0.0}, {"op": "push", "text": "b", "now": 0.001}, {"op": "visible", "value": False, "now": 0.002},
     {"op": "visible", "value": True, "now": 0.003}, {"op": "visible", "value": False, "now": 0.004}, {"op": "push", "text": "c", "now": 0.005},
     {"op": "drop"}, {"op": "visible", "value": True, "now": 0.006}, {"op": "visible", "value": True, "now": 0.007}],
]


def _python_pacer(body: dict) -> list[dict]:
    now = [0.0]
    sent: list[dict] = []
    pacer = OutputPacer(lambda d: sent.append({"output": d}), lambda s: sent.append({"status": s}), replay=lambda: body["replay"],
                        clock=lambda: now[0], hub=None, fps=body["fps"], hidden_gap_s=body["hidden_gap_s"])
    out = []
    for op in body["ops"]:
        now[0] = op.get("now", 0.0)
        sent.clear()
        kind = op["op"]
        if kind == "push":
            pacer.push(op["text"])
        elif kind == "tick":
            pacer.tick()
        elif kind == "visible":
            pacer.set_visible(op["value"])
        elif kind == "flush":
            pacer.flush()
        else:
            pacer.drop_pending()
        due = pacer._next_due_locked()  # noqa: SLF001 - the hub's timer, read as the probe reads it
        out.append({"sent": list(sent), "due": due if due is not None and math.isfinite(due) else None})
    return out


@pytest.mark.parametrize("fps", [30.0, 50.0])
@pytest.mark.parametrize("index", range(len(_OPS)))
def test_the_pacer_sends_pythons_frames(rust_store, index, fps) -> None:
    body = {"fps": fps, "hidden_gap_s": 1.0, "replay": "kept history", "ops": _OPS[index]}
    assert _ok(rust_store, "/__rs/pacer", body) == _python_pacer(body)


# ------------------------------------------------------------------ the bridge, end to end

_ECHO = "import sys\nfor line in sys.stdin:\n    line = line.strip()\n    if line == 'quit':\n        break\n    print('got:' + line, flush=True)\n"


def _connect(url: str) -> socket.socket:
    """As a browser opens ``url``: its path and query (a bridge's ``?t=`` token) included."""
    from urllib.parse import urlsplit

    parts = urlsplit(url)
    host, target = parts.hostname or "127.0.0.1", (parts.path or "/") + (f"?{parts.query}" if parts.query else "")
    sock = socket.create_connection((host, int(parts.port or 80)), timeout=15)
    key = base64.b64encode(os.urandom(16)).decode()
    sock.sendall(f"GET {target} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                 f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n".encode())
    head = b""
    while b"\r\n\r\n" not in head:
        chunk = sock.recv(1)
        if not chunk:
            raise ConnectionError("closed during the handshake")
        head += chunk
    assert f"Sec-WebSocket-Accept: {ws_accept_key(key)}" in head.decode(), head
    return sock


def _send(sock: socket.socket, message: dict) -> None:
    """A client frame: masked, as a browser sends it."""
    data, mask = json.dumps(message).encode(), os.urandom(4)
    assert len(data) < 126
    sock.sendall(bytes([0x81, 0x80 | len(data)]) + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))


def _until(sock: socket.socket, done: Callable[[list[dict]], bool]) -> list[dict]:
    seen: list[dict] = []
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        seen.append(json.loads(parse_ws_frame_ex(sock)[1]))
        if done(seen):
            return seen
    raise AssertionError(seen)


def _text(seen: list[dict]) -> str:
    return "".join(m.get("data", "") for m in seen if m["type"] == "output")


def test_a_tab_attaches_like_pythons_bridge() -> None:
    """Python's own bridge on fake callbacks: the history, then the status (the order Rust keeps)."""
    typed: list[str] = []
    bridge = TerminalBridge(on_input=typed.append, on_resize=lambda c, r: None, get_replay=lambda: "kept",
                            get_status=lambda: {"alive": True, "exit_code": None})
    bridge.start()
    try:
        sock = _connect(bridge.ws_url)
        assert [m["type"] for m in _until(sock, lambda seen: len(seen) == 2)] == ["output", "status"]
        sock.close()
    finally:
        bridge.stop()


def test_a_real_shells_bridge_types_echoes_reattaches_and_exits(rust_store) -> None:
    started = _ok(rust_store, "/__rs/terminal_ws/start", {"argv": [sys.executable, "-u", "-c", _ECHO], "visible": True})
    assert "ws_url" in started, started
    sid, url = started["session_id"], started["ws_url"]
    socks = []
    try:
        first = _connect(url)
        socks.append(first)
        attach = _until(first, lambda seen: seen[-1]["type"] == "status")
        assert attach[-1]["alive"] is True and "ws_url" not in attach[-1], attach
        _send(first, {"type": "resize", "cols": 100, "rows": 30})
        # Enter as xterm.js types it: the shell runs on a pty (ConPTY), where a line ends at \r.
        _send(first, {"type": "input", "data": "hello\r"})
        assert "got:hello" in _text(_until(first, lambda seen: "got:hello" in _text(seen)))

        # A remounted tab: the newest client gets the whole history; the one before is closed.
        second = _connect(url)
        socks.append(second)
        again = _until(second, lambda seen: seen[-1]["type"] == "status")
        assert [m["type"] for m in again] == ["output", "status"] and "got:hello" in again[0]["data"], again
        first.settimeout(5)
        with pytest.raises((ConnectionError, OSError)):
            while True:
                parse_ws_frame_ex(first)

        _ok(rust_store, "/__rs/terminal_ws/visible", {"session_id": sid, "value": False})
        _send(second, {"type": "input", "data": "hidden\r"})
        hidden = _until(second, lambda seen: seen[-1]["type"] == "status" and "hidden_output_chars" in seen[-1])
        assert _text(hidden) == "", hidden
        _ok(rust_store, "/__rs/terminal_ws/visible", {"session_id": sid, "value": True})
        shown = _until(second, lambda seen: "got:hidden" in _text(seen))
        assert _text(shown).startswith("\x1bc"), shown

        _send(second, {"type": "input", "data": "quit\r"})
        ended = _until(second, lambda seen: seen[-1]["type"] == "exit")
        assert ended[-1]["code"] == 0, ended
        late = _connect(url)
        socks.append(late)
        assert [m["type"] for m in _until(late, lambda seen: seen[-1]["type"] == "exit")][-2:] == ["status", "exit"]
    finally:
        for sock in socks:
            sock.close()
        _ok(rust_store, "/__rs/terminal_ws/stop", {"session_id": sid})

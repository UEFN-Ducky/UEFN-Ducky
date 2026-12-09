"""The plugin host's tool server gives back every link's socket and threads: after a goodbye,
and after a link sits idle (Dec 8 2026: 262 links, 586 threads in one host)."""

from __future__ import annotations

import threading
import time

from backend.bridge import shared_mcp
from backend.bridge.test_shared_mcp import FakeMcp, _hello, serve  # noqa: F401 - its autouse fixture too

CALL = {"name": "ping", "arguments": {}}


def _call(sock) -> None:
    """One tool call and its answer (a refusal counts: this is about the link, not the tool)."""
    shared_mcp.write_frame(sock, {"op": "mcp", "id": 1, "method": "tools/call", "params": CALL})
    while shared_mcp.read_frame(sock).get("id") != 1:
        pass


def _settle(threads: int, deadline_s: float = 10.0) -> tuple[int, int]:
    end = time.monotonic() + deadline_s
    while time.monotonic() < end and (shared_mcp._clients or threading.active_count() > threads + 5):
        time.sleep(0.05)
    return shared_mcp._clients, threading.active_count()


def test_200_calls_give_back_their_threads_and_sockets(monkeypatch, tmp_path) -> None:
    thread = serve(FakeMcp(), monkeypatch, tmp_path)
    try:
        time.sleep(0.3)
        start = threading.active_count()
        for i in range(200):
            sock = _hello(f"run-{i}")
            _call(sock)
            shared_mcp.write_frame(sock, {"op": "bye"})
            shared_mcp.close_handle(sock)
        sockets, threads = _settle(start)
        assert sockets == 0
        assert abs(threads - start) <= 5, (start, threads)
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_an_idle_link_is_closed_and_a_busy_one_kept(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr(shared_mcp, "_CONN_IDLE_S", 0.4)
    monkeypatch.setattr(shared_mcp, "_handle_mcp", lambda *_a: time.sleep(3) or {})  # a long call
    thread = serve(FakeMcp(), monkeypatch, tmp_path)
    try:
        idle = _hello("idle")  # an agent killed without a goodbye
        busy = _hello("busy")
        shared_mcp.write_frame(busy, {"op": "mcp", "id": 1, "method": "tools/call",
                                      "params": {"name": "ping", "arguments": {"hold": True}}})
        time.sleep(1.5)
        assert shared_mcp._clients == 1  # only the link with a call still running
        idle.settimeout(2.0)
        assert idle.recv(1) == b""  # the server closed it
        while shared_mcp.read_frame(busy).get("id") != 1:  # the long call answers on its link
            pass
        assert _settle(0)[0] == 0  # then that link, idle too, is closed
        shared_mcp.close_handle(busy)
        shared_mcp.close_handle(idle)
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)

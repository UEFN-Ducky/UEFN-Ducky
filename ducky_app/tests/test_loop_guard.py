"""loop_guard cuts off a storm of calls to the app's own port and nothing else."""

from __future__ import annotations

import http.client
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from frontend import loop_guard


class _Clock:
    def __init__(self) -> None:
        self.now = 100.0

    def __call__(self) -> float:
        return self.now


def test_the_breaker_trips_past_the_rate_and_closes_after_the_cool_down() -> None:
    clock = _Clock()
    guard = loop_guard.Breaker(max_per_s=5, cool_s=10, clock=clock)
    assert all(guard.allow() for _ in range(5))
    assert not guard.allow() and guard.trips == 1
    clock.now += 1  # a new second, but still cooling down
    assert not guard.allow()
    clock.now += 10
    assert guard.allow()


def test_a_steady_rate_under_the_cap_never_trips() -> None:
    clock = _Clock()
    guard = loop_guard.Breaker(max_per_s=5, cool_s=10, clock=clock)
    for _ in range(20):
        assert all(guard.allow() for _ in range(5))
        clock.now += 1
    assert guard.trips == 0


@pytest.fixture
def servers():
    class Ok(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            self.send_response(204)
            self.end_headers()

        def log_message(self, *_a) -> None:
            pass

    own, other = ThreadingHTTPServer(("127.0.0.1", 0), Ok), ThreadingHTTPServer(("127.0.0.1", 0), Ok)
    for s in (own, other):
        threading.Thread(target=s.serve_forever, daemon=True).start()
    yield own.server_address[1], other.server_address[1]
    loop_guard.uninstall()
    for s in (own, other):
        s.shutdown()
        s.server_close()


def _get(port: int) -> int:
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        conn.request("GET", "/")
        return conn.getresponse().status
    finally:
        conn.close()


def test_only_calls_to_the_own_port_are_refused_once_tripped(servers) -> None:
    own, other = servers
    loop_guard.install(lambda: {own}, loop_guard.Breaker(max_per_s=3, cool_s=60))
    assert [_get(own) for _ in range(3)] == [204, 204, 204]
    with pytest.raises(ConnectionRefusedError, match="loop_guard"):
        _get(own)
    assert _get(other) == 204  # another port is never touched

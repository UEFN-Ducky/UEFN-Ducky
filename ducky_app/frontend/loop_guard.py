"""A circuit breaker for the panel process calling its own port in a loop.

1.2.548's ``--backend`` dialled its own public UI port about 1,700 times a second (each call
routed straight back to itself): Windows ran out of ports and the PC went down (Dec 13 2026).
Every outgoing HTTP call passes ``http.client.HTTPConnection.request``; one to this process's
own loopback port past ``MAX_PER_S`` in a second trips the breaker, and such calls are refused
for ``COOL_S`` seconds. Other hosts and ports are never touched.
"""

from __future__ import annotations

import http.client
import logging
import threading
import time
from collections.abc import Callable

MAX_PER_S = 200
COOL_S = 10.0
_LOOPBACK = frozenset({"127.0.0.1", "localhost", "::1"})
_log = logging.getLogger(__name__)


class Breaker:
    """Counts self-calls per second; open (refusing) for ``cool_s`` once past ``max_per_s``."""

    def __init__(self, max_per_s: int = MAX_PER_S, cool_s: float = COOL_S, clock: Callable[[], float] = time.monotonic):
        self.max_per_s, self.cool_s, self.clock = max_per_s, cool_s, clock
        self._lock = threading.Lock()
        self._second = -1
        self._count = 0
        self._open_until = 0.0
        self.trips = 0

    def allow(self) -> bool:
        now = self.clock()
        with self._lock:
            if now < self._open_until:
                return False
            second = int(now)
            if second != self._second:
                self._second, self._count = second, 0
            self._count += 1
            if self._count <= self.max_per_s:
                return True
            self._open_until = now + self.cool_s
            self.trips += 1
        _log.error("loop_guard: over %d calls/s to this app's own port; refusing them for %.0f s", self.max_per_s, self.cool_s)
        return False


_installed: dict[str, object] = {}


def install(own_ports: Callable[[], set[int]], breaker: Breaker | None = None) -> Breaker:
    """Guard this process's calls to ``own_ports()`` (read at each call: ports move at start)."""
    if "breaker" in _installed:
        return _installed["breaker"]  # type: ignore[return-value]
    guard = breaker or Breaker()
    original = http.client.HTTPConnection.request

    def request(self: http.client.HTTPConnection, method: str, url: str, *args: object, **kwargs: object) -> None:
        if (self.host or "").strip("[]") in _LOOPBACK and self.port in own_ports() and not guard.allow():
            raise ConnectionRefusedError(f"loop_guard: too many calls to this app's own port {self.port}")
        return original(self, method, url, *args, **kwargs)

    http.client.HTTPConnection.request = request  # type: ignore[method-assign]
    _installed.update(breaker=guard, original=original)
    return guard


def uninstall() -> None:
    """Tests: put the original back."""
    original = _installed.pop("original", None)
    _installed.pop("breaker", None)
    if original is not None:
        http.client.HTTPConnection.request = original  # type: ignore[method-assign]


def panel_ports() -> set[int]:
    """This app's own UI ports: the public one and, under the launcher, its internal one."""
    from frontend.settings import PANEL_LISTENER_PORT
    from frontend.ui_web import panel_httpd

    ports = {int(PANEL_LISTENER_PORT) - 1, int(panel_httpd.PANEL_UI_HTTP_PORT)}
    try:
        ports.add(int(panel_httpd.panel_ui_bound_port()))
    except Exception:
        pass
    return {p for p in ports if p > 0}

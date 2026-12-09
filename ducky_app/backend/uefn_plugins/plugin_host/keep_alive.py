"""Plugins with background work nobody calls (a bot gateway, a heartbeat, a watcher) keep the
plugin host running: the Rust side stops a host idle 10 minutes (``Sidecar::stop_if_idle``)
unless its ``status`` says ``busy`` (``sidecar._status``)."""

from __future__ import annotations

import sys
import threading

_LOCK = threading.Lock()
_HELD: dict[str, str] = {}  # plugin id -> why


def hold(plugin_id: str, reason: str) -> None:
    with _LOCK:
        _HELD[plugin_id] = reason or "background work"


def release(plugin_id: str) -> None:
    with _LOCK:
        _HELD.pop(plugin_id, None)


def holders() -> list[dict[str, str]]:
    """Who keeps the host running now: plugins' holds, and the Python workflow scheduler."""
    with _LOCK:
        rows = [{"plugin": pid, "reason": why} for pid, why in sorted(_HELD.items())]
    scheduler = sys.modules.get("backend.automations.scheduler")
    thread = getattr(scheduler, "_THREAD", None)
    if thread is not None and thread.is_alive():
        rows.append({"plugin": "", "reason": "workflow schedules"})
    return rows

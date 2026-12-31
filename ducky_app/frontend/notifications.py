"""Alerts: the things in the header's activity list worth telling you about.

An alert is something that needs you (a question, a command to approve), something
that failed, long work that finished (``LONG_WORK_S`` or more), or a workflow's
Message me. Quick replies, single commands, short runs, sub-agents and the steps
inside a workflow stay in the activity list only; their callers never alert.

Each alert:

- goes to the app as an ``os_notification`` event. Ducky-Backend (``notify/mod.rs``) merges
  the ones close together and has the launcher show them unless a Ducky window is in front;
- joins the next batch for the account (uefnducky.org). A batch is one request, holds
  at most one row per chat or workflow (the newest wins), and the profile's bell lists
  them. It pushes the phone only for alerts that came while you were away from this
  PC (no keyboard or mouse for ``AWAY_S``).

Only a name and a short status line leave the PC. ``detail`` (the question, the
command, the message) shows in the notification on this PC only.
"""

from __future__ import annotations

import hashlib
import logging
import sys
import threading
import time
from typing import Any, Callable

_log = logging.getLogger(__name__)

LONG_WORK_S = 20.0
AWAY_S = 120.0
# The same alert (same chat or workflow, same status) inside this window is one alert:
# a second window reporting the same install, a chat asking twice in a row.
SAME_ALERT_S = 60.0
# The first alert of a batch waits this long for others before the batch goes out.
SITE_BATCH_S = 8.0
SITE_BATCH_MAX = 20

LEVELS = ("ok", "error", "ask", "info")
# What a clicked notification opens. "settings" (id = the Settings tab) and "sandbox"
# (id = "job:<id>" or "row:<chat>/<row>") stay on this PC: the account only lists chats and
# workflows.
KINDS = ("chat", "workflow", "settings", "sandbox")
SITE_KINDS = ("chat", "workflow")

# Set by the plugin host: hands a notification to the app.
to_app: Callable[[dict[str, Any]], None] | None = None

_lock = threading.Lock()
_recent: dict[str, float] = {}
_site_items: dict[str, dict[str, Any]] = {}
_site_timer: threading.Timer | None = None


def idle_seconds() -> float | None:
    """Public reader for other packages (``_idle_seconds`` stays the patchable seam)."""
    return _idle_seconds()


def _idle_seconds() -> float | None:
    """Seconds since the last keyboard or mouse input on this PC (None: unknown)."""
    if sys.platform == "darwin":
        try:
            import Quartz

            return float(Quartz.CGEventSourceSecondsSinceLastEventType(
                Quartz.kCGEventSourceStateCombinedSessionState, Quartz.kCGAnyInputEventType))
        except Exception:
            return None
    if sys.platform != "win32":
        return None
    try:
        import ctypes
        from ctypes import wintypes

        class LASTINPUTINFO(ctypes.Structure):
            _fields_ = [("cbSize", wintypes.UINT), ("dwTime", wintypes.DWORD)]

        info = LASTINPUTINFO()
        info.cbSize = ctypes.sizeof(LASTINPUTINFO)
        if not ctypes.windll.user32.GetLastInputInfo(ctypes.byref(info)):
            return None
        now = ctypes.windll.kernel32.GetTickCount() & 0xFFFFFFFF
        return ((now - info.dwTime) & 0xFFFFFFFF) / 1000.0
    except Exception:
        return None


def _clip(text: str, n: int) -> str:
    text = " ".join(str(text or "").split())
    return text if len(text) <= n else text[: n - 1].rstrip() + "…"


def _first_time(key: str, now: float) -> bool:
    with _lock:
        for k in [k for k, at in _recent.items() if now - at > SAME_ALERT_S]:
            _recent.pop(k, None)
        if key in _recent:
            return False
        _recent[key] = now
        return True


def alert(
    title: str,
    status: str,
    *,
    level: str = "ok",
    kind: str = "",
    target_id: str = "",
    detail: str = "",
) -> bool:
    """Announce one alert (see the module docstring). Never blocks or raises.

    ``title`` names the chat, workflow or job; ``status`` is the short line that may
    leave the PC ("Finished.", "Needs your answer."); ``detail`` stays on this PC.
    False when it repeated an alert from the last ``SAME_ALERT_S``."""
    try:
        level = level if level in LEVELS else "info"
        kind = kind if kind in KINDS and target_id else ""
        target_id = str(target_id or "").strip()[:80] if kind else ""
        title = _clip(title, 80) or "UEFN Ducky"
        status = _clip(status, 160)
        detail = str(detail or "").strip()
        digest = hashlib.sha1(detail.encode("utf-8", "replace")).hexdigest()[:8] if detail else ""
        now = time.monotonic()
        if not _first_time(f"{kind}:{target_id or title}:{level}:{status}:{digest}", now):
            return False
        idle = _idle_seconds()
        away = idle is None or idle >= AWAY_S
        _queue_toast({"title": title, "text": _clip(detail, 240) or status, "kind": kind, "id": target_id, "level": level})
        on_site = kind in SITE_KINDS
        _queue_site({
            "title": title,
            "body": status,
            "level": level,
            "kind": kind if on_site else "",
            "id": target_id if on_site else "",
            "push": away,
            "at": int(time.time()),
        })
        return True
    except Exception:
        _log.debug("alert failed", exc_info=True)
        return False


def local_alert(title: str, text: str) -> bool:
    """This PC only: never the account batch, never a phone push. For what must not travel
    through the site (a device asking to be approved)."""
    try:
        _queue_toast({"title": _clip(title, 80) or "UEFN Ducky", "text": _clip(text, 240), "kind": "", "id": "", "level": "ask"})
        return True
    except Exception:
        _log.debug("local alert failed", exc_info=True)
        return False


# --- the notification on this PC -------------------------------------------------


def _forwarder() -> Callable[[dict[str, Any]], None] | None:
    """This process's sender to the app: the plugin host's own, or the MCP bridge's
    (agent_turns loaded). Looked up, never imported: an alert must not pull in the agent stack."""
    if to_app is not None:
        return to_app
    modes = sys.modules.get("frontend.ui_web.agent_turns.push")
    try:
        if modes is not None and modes._in_bridge_process():
            return modes._forward_to_panel
    except Exception:
        pass
    return None


def _queue_toast(item: dict[str, str]) -> None:
    forward = _forwarder()
    if forward is not None:
        try:
            forward({"type": "os_notification", **item})
        except Exception:
            pass


# --- The account (uefnducky.org) -------------------------------------------------


def _queue_site(item: dict[str, Any]) -> None:
    global _site_timer
    key = f"{item['kind']}:{item['id']}" if item["kind"] else f"title:{item['title']}"
    with _lock:
        prev = _site_items.pop(key, None)
        if prev is not None and prev.get("push"):
            item["push"] = True  # a newer status for it still owes the phone the older push
        _site_items[key] = item
        if _site_timer is None:
            _site_timer = threading.Timer(SITE_BATCH_S, _send_site)
            _site_timer.daemon = True
            _site_timer.start()


def _send_site() -> None:
    global _site_timer
    with _lock:
        batch = list(_site_items.values())[-SITE_BATCH_MAX:]
        _site_items.clear()
        _site_timer = None
    if not batch:
        return
    try:
        from frontend.duckyos_account import send_account_alerts

        send_account_alerts(batch)
    except Exception:
        _log.debug("account alerts failed", exc_info=True)


def flush_for_tests() -> None:
    """Send the pending batch now (tests)."""
    with _lock:
        timer = _site_timer
    if timer is not None:
        timer.cancel()
    _send_site()


def reset_for_tests() -> None:
    global _site_timer
    with _lock:
        if _site_timer is not None:
            _site_timer.cancel()
        _site_timer = None
        _site_items.clear()
        _recent.clear()

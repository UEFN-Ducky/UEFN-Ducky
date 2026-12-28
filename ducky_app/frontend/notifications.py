"""Alerts: the things in the header's activity list worth telling you about.

An alert is something that needs you (a question, a command to approve), something
that failed, long work that finished (``LONG_WORK_S`` or more), or a workflow's
Message me. Quick replies, single commands, short runs, sub-agents and the steps
inside a workflow stay in the activity list only; their callers never alert.

Each alert:

- shows a Windows notification from the tray icon unless a Ducky window is in front.
  Alerts close together merge into one notification ("3 updates"), never a burst;
- joins the next batch for the account (uefnducky.org). A batch is one request, holds
  at most one row per chat or workflow (the newest wins), and the profile's bell lists
  them. It pushes the phone only for alerts that came while you were away from this
  PC (no keyboard or mouse for ``AWAY_S``).

Only a name and a short status line leave the PC. ``detail`` (the question, the
command, the message) shows in the Windows notification only.
"""

from __future__ import annotations

import hashlib
import html
import logging
import os
import re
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
# After a Windows notification, the ones that follow inside this gap wait and show as one.
TOAST_GAP_S = 6.0
# The first alert of a batch waits this long for others before the batch goes out.
SITE_BATCH_S = 8.0
SITE_BATCH_MAX = 20

LEVELS = ("ok", "error", "ask", "info")
# What a clicked notification opens. "settings" (id = the Settings tab) and "sandbox"
# (id = "job:<id>" or "row:<chat>/<row>") stay on this PC: the account only lists chats and
# workflows.
KINDS = ("chat", "workflow", "settings", "sandbox")
SITE_KINDS = ("chat", "workflow")

ToastFn = Callable[[str, str, Callable[[], None] | None], bool]
OpenFn = Callable[[str, str], None]

_toast_fn: ToastFn | None = None
_open_fn: OpenFn | None = None
# Set where no window will ever be (the plugin host): hands a notification to the app.
to_app: Callable[[dict[str, Any]], None] | None = None

_lock = threading.Lock()
_recent: dict[str, float] = {}
_toast_last = 0.0
_toast_pending: list[dict[str, str]] = []
_toast_timer: threading.Timer | None = None
_site_items: dict[str, dict[str, Any]] = {}
_site_timer: threading.Timer | None = None


def bind_desktop(toast: ToastFn | None, open_target: OpenFn | None) -> None:
    """The app's tray shows notifications; ``open_target(kind, id)`` brings the window up on
    that chat or workflow (``kind`` "" just brings it up). Set once by the panel process.
    Linux without a tray still notifies: over D-Bus (:func:`linux_toast`). macOS always uses
    Notification Center (:func:`mac_toast`): the menu-bar icon has no notifications."""
    global _toast_fn, _open_fn
    if toast is None and sys.platform.startswith("linux"):
        toast = linux_toast
    if sys.platform == "darwin":
        toast = mac_toast
    _toast_fn = toast
    _open_fn = open_target


def _app_in_front() -> bool:
    """A window of this process (the app or a floating chat) is the foreground window."""
    if sys.platform == "darwin":
        try:
            from AppKit import NSApplication

            return bool(NSApplication.sharedApplication().isActive())
        except Exception:
            return False
    if sys.platform != "win32":
        return False
    try:
        import ctypes
        from ctypes import wintypes

        user32 = ctypes.windll.user32
        hwnd = user32.GetForegroundWindow()
        if not hwnd:
            return False
        pid = wintypes.DWORD()
        user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
        return int(pid.value) == os.getpid()
    except Exception:
        return False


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
        in_front = _app_in_front()
        idle = _idle_seconds()
        away = idle is None or idle >= AWAY_S
        if not in_front:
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
    """This PC only: a tray (Windows) or desktop (Linux) notification when no Ducky window
    is in front. Never the account batch, never a phone push. A click opens the window.
    For what must not travel through the site (a device asking to be approved)."""
    try:
        if _app_in_front():
            return False
        _queue_toast({"title": _clip(title, 80) or "UEFN Ducky", "text": _clip(text, 240), "kind": "", "id": "", "level": "ask"})
        return True
    except Exception:
        _log.debug("local alert failed", exc_info=True)
        return False


# --- Windows notifications -------------------------------------------------------


def _bridge_forwarder() -> Callable[[dict[str, Any]], None] | None:
    """In a process without a window, its sender to the app: the plugin host's own, or the MCP
    bridge's (agent_turns loaded, no panel). Looked up, never imported: an alert must not
    pull in the agent stack."""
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
    global _toast_last, _toast_timer
    forward = _bridge_forwarder() if _toast_fn is None else None
    if forward is not None:
        # The tray lives in the panel process: it shows this one (and merges it there).
        try:
            forward({"type": "os_notification", **item})
        except Exception:
            pass
        return
    show_now = False
    with _lock:
        now = time.monotonic()
        if _toast_timer is None and now - _toast_last >= TOAST_GAP_S:
            _toast_last = now
            show_now = True
        else:
            _toast_pending.append(item)
            if _toast_timer is None:
                _toast_timer = threading.Timer(max(0.5, TOAST_GAP_S - (now - _toast_last)), _flush_toasts)
                _toast_timer.daemon = True
                _toast_timer.start()
    if show_now:
        _show([item])


def show_forwarded(event: dict[str, Any]) -> None:
    """A notification the MCP bridge process sent over (it has no tray)."""
    item = {k: str(event.get(k) or "") for k in ("title", "text", "kind", "id", "level")}
    # The bridge can't tell whether the app's window is in front; this process can.
    if item["title"] and not _app_in_front():
        _queue_toast(item)


def _flush_toasts() -> None:
    global _toast_last, _toast_timer
    with _lock:
        items = list(_toast_pending)
        _toast_pending.clear()
        _toast_timer = None
        _toast_last = time.monotonic()
    if items:
        _show(items)


def _show(items: list[dict[str, str]]) -> None:
    toast = _toast_fn
    if toast is None:
        return
    if len(items) == 1:
        item = items[0]
        title, text = item["title"], item["text"]
        target = (item.get("kind") or "", item.get("id") or "")
    else:
        # Questions first: the one a click should open is the one that needs you.
        ranked = sorted(items, key=lambda i: {"ask": 0, "error": 1}.get(i.get("level") or "", 2))
        title = f"{len(items)} updates"
        text = _clip(" · ".join(f"{i['title']}: {i['text']}" for i in ranked), 240)
        first = ranked[0]
        target = (first.get("kind") or "", first.get("id") or "") if first.get("level") == "ask" else ("", "")
    opener = _open_fn

    def on_click() -> None:
        if opener is not None:
            opener(*target)

    try:
        toast(title, text, on_click)
    except Exception:
        _log.debug("toast failed", exc_info=True)


# --- Linux notifications (org.freedesktop.Notifications) -------------------------

_FDN = "org.freedesktop.Notifications"
_FDN_PATH = "/org/freedesktop/Notifications"
_SIGNAL = re.compile(r"\.(ActionInvoked|ActivationToken|NotificationClosed) \(uint32 (\d+)(?:, '((?:[^'\\]|\\.)*)')?")
_linux_clicks: dict[int, Callable[[], None]] = {}
_linux_tokens: dict[int, str] = {}
_linux_watching = threading.Event()


def linux_toast(title: str, message: str, on_click: Callable[[], None] | None = None) -> bool:
    """A desktop notification with an Open button (and a body click: "default"). Either runs
    ``on_click`` with ``XDG_ACTIVATION_TOKEN`` set, so the window may take focus on Wayland."""
    from frontend.open_files import gdbus_call, gv_str

    _watch_linux_actions()
    reply = gdbus_call(
        _FDN, _FDN_PATH, f"{_FDN}.Notify",
        gv_str("UEFN Ducky"), "uint32 0", gv_str("uefn-ducky"),
        gv_str((title or "UEFN Ducky")[:120]), gv_str(html.escape(message or "", quote=False)),
        "['default', 'Open', 'open', 'Open']", "{'desktop-entry': <'uefn-ducky'>}", "int32 -1",
    )
    found = re.search(r"uint32 (\d+)", reply or "")
    if not found:
        return False
    with _lock:
        # No caller action: a click still brings the window up (with the click's token).
        _linux_clicks[int(found.group(1))] = on_click or _raise_main_window
    return True


def _raise_main_window() -> None:
    from frontend.ui_web import focus_windows

    focus_windows.raise_main_window()


def handle_linux_signal(line: str) -> None:
    """One line of ``gdbus monitor`` on the notification server."""
    m = _SIGNAL.search(line or "")
    if not m:
        return
    name, nid, arg = m.group(1), int(m.group(2)), m.group(3) or ""
    with _lock:
        if name == "ActivationToken":  # sent just before ActionInvoked (spec 1.2)
            _linux_tokens[nid] = arg
            return
        click = _linux_clicks.pop(nid, None)
        token = _linux_tokens.pop(nid, "")
    if name != "ActionInvoked" or click is None or arg not in ("open", "default"):
        return
    if token:
        # The window's focus code (and GTK's present) reads it from here.
        os.environ["XDG_ACTIVATION_TOKEN"] = token
    try:
        click()
    except Exception:
        _log.debug("notification click failed", exc_info=True)


def _watch_linux_actions() -> None:
    if _linux_watching.is_set():
        return
    from frontend.open_files import gdbus_monitor

    monitor = gdbus_monitor(_FDN, _FDN_PATH)
    if monitor is None:
        return
    _linux_watching.set()

    def run() -> None:
        try:
            for line in monitor.stdout:
                handle_linux_signal(line)
        finally:
            _linux_watching.clear()  # the bus went away: the next notification starts a new one

    threading.Thread(target=run, name="notify-actions", daemon=True).start()


# --- macOS notifications (UNUserNotificationCenter, osascript fallback) ----------

_mac_auth: dict[str, bool] = {}  # "asked" once per process; "denied" once the person said no


def _mac_center() -> Any:
    """The app's notification center, or None outside a bundled app (source run, dev): the
    center refuses a process with no bundle identifier."""
    from Foundation import NSBundle

    if not NSBundle.mainBundle().bundleIdentifier():
        return None
    from UserNotifications import UNUserNotificationCenter

    return UNUserNotificationCenter.currentNotificationCenter()


def _osascript_toast(title: str, message: str) -> bool:
    """``display notification`` through osascript; title and text go in as argv, never as
    AppleScript source, so no quoting can break out."""
    import subprocess

    script = ["-e", "on run argv", "-e", "display notification (item 2 of argv) with title (item 1 of argv)", "-e", "end run"]
    try:
        subprocess.Popen(["osascript", *script, (title or "UEFN Ducky")[:120], message or ""],
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         start_new_session=True)
        return True
    except OSError:
        return False


def mac_toast(title: str, message: str, on_click: Callable[[], None] | None = None) -> bool:
    """A Notification Center banner. An unsigned / dev app (no bundle id, or permission
    refused) falls back to osascript."""
    # ponytail: a click activates the app (macOS default) but does not open the chat;
    # add a UNUserNotificationCenterDelegate when click-to-chat matters on Mac.
    try:
        center = _mac_center()
    except Exception:
        center = None
    if center is not None and not _mac_auth.get("denied"):
        try:
            import uuid

            import UserNotifications as UN

            if not _mac_auth.get("asked"):
                _mac_auth["asked"] = True

                def answered(granted: bool, _error: Any) -> None:
                    if not granted:
                        _mac_auth["denied"] = True

                center.requestAuthorizationWithOptions_completionHandler_(
                    UN.UNAuthorizationOptionAlert | UN.UNAuthorizationOptionSound, answered)
            content = UN.UNMutableNotificationContent.alloc().init()
            content.setTitle_((title or "UEFN Ducky")[:120])
            content.setBody_(message or "")
            request = UN.UNNotificationRequest.requestWithIdentifier_content_trigger_(
                uuid.uuid4().hex, content, None)
            center.addNotificationRequest_withCompletionHandler_(request, None)
            return True
        except Exception:
            _log.debug("UNUserNotificationCenter failed; using osascript", exc_info=True)
    return _osascript_toast(title, message)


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
    """Send the pending batch and notifications now (tests)."""
    global _site_timer, _toast_timer
    with _lock:
        timers = [t for t in (_site_timer, _toast_timer) if t is not None]
    for t in timers:
        t.cancel()
    _flush_toasts()
    _send_site()


def reset_for_tests() -> None:
    global _toast_last, _toast_timer, _site_timer
    with _lock:
        for t in (_toast_timer, _site_timer):
            if t is not None:
                t.cancel()
        _toast_timer = _site_timer = None
        _toast_last = 0.0
        _toast_pending.clear()
        _site_items.clear()
        _recent.clear()
        _linux_clicks.clear()
        _linux_tokens.clear()
        _mac_auth.clear()

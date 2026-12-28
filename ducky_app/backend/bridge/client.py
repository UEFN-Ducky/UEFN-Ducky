"""HTTP client to the UEFN listener and workspace path helpers.

Ducky only talks to the listener when a UEFN tool is called: no process polls or
heartbeats it in the background, and a command is one POST with no health GET first.
Every request names its sender in ``X-Ducky-Client`` so the listener can count traffic.
With no UEFN process running (:mod:`backend.bridge.editor_presence`) nothing connects at
all: a health GET reads ``None``, a ping ``False`` and a command the offline error.
"""

from __future__ import annotations

import functools
import json
import os
import sys
import threading
import time
import urllib.error
import urllib.request
from typing import Optional

from backend.util.env_compat import env_int

DEFAULT_PORT = env_int("PORT", 4200)
MAX_PORT = 4267
REQUEST_TIMEOUT = 30.0
IMPORT_TIMEOUT = 180.0  # a big model imports for minutes

_discovered_port: Optional[int] = None
_pinned_port: Optional[int] = None

_DISCOVERY_BUDGET_SEC = 3.0
_DISCOVERY_PING_TIMEOUT = 0.2

# ---------------------------------------------------------------------------
# Read-through cache (host process only)
# ---------------------------------------------------------------------------

_CACHEABLE_COMMANDS: dict[str, float] = {
    "get_project_info": 30.0,
    "get_level_info": 15.0,
    "does_asset_exist": 10.0,
    "ping": 5.0,
    # Mutation paths invalidate the whole cache; short TTL is enough for agent loops.
    "search_assets": 12.0,
    "list_assets": 12.0,
    "get_all_actors": 10.0,
}

_READ_COMMANDS = frozenset(
    {
        "ping",
        "status",
        "get_log",
        "get_editor_log",
        "get_all_actors",
        "get_selected_actors",
        "get_actor_properties",
        "list_assets",
        "get_asset_info",
        "get_selected_assets",
        "does_asset_exist",
        "search_assets",
        "get_project_info",
        "get_level_info",
        "get_viewport_camera",
        # A status read: as a write it queued behind another chat's editor lease for 2 minutes.
        "revision_status",
    }
)

_CACHE_MAX_ENTRIES = 256
_CACHE_MAX_BYTES = 16 * 1024 * 1024
_response_cache: dict[tuple[str, str], tuple[float, dict, int]] = {}
_cache_lock = threading.Lock()
_cache_timer: threading.Timer | None = None
_cache_timer_due = 0.0


def _prune_responses() -> None:
    now = time.monotonic()
    for key in [key for key, entry in _response_cache.items() if entry[0] <= now]:
        del _response_cache[key]
    total = sum(entry[2] for entry in _response_cache.values())
    for key in list(_response_cache):
        if len(_response_cache) <= _CACHE_MAX_ENTRIES and total <= _CACHE_MAX_BYTES:
            break
        total -= _response_cache.pop(key)[2]


def _expire_responses() -> None:
    global _cache_timer
    with _cache_lock:
        _cache_timer = None
        _prune_responses()
        _schedule_response_expiry()


def _schedule_response_expiry() -> None:
    global _cache_timer, _cache_timer_due
    if not _response_cache:
        return
    due = min(v[0] for v in _response_cache.values())
    if _cache_timer is not None:
        if _cache_timer_due <= due:
            return
        # A shorter-lived entry than the pending timer: expire it on time, not with the old one.
        _cache_timer.cancel()
    _cache_timer_due = due
    _cache_timer = threading.Timer(max(.01, due - time.monotonic()), _expire_responses)
    _cache_timer.daemon = True
    _cache_timer.start()


def _remember_response(key, result, ttl) -> None:
    # Count actual Python containers/strings; stop walking an oversized value.
    pending, seen, size = [key, result], set(), 128
    while pending:
        value = pending.pop()
        if id(value) in seen:
            continue
        seen.add(id(value))
        size += sys.getsizeof(value)
        if size > _CACHE_MAX_BYTES // 4:
            return
        if isinstance(value, dict):
            pending.extend(value.keys())
            pending.extend(value.values())
        elif isinstance(value, (list, tuple)):
            pending.extend(value)
    with _cache_lock:
        _response_cache[key] = (time.monotonic() + ttl, result, size)
        _prune_responses()
        _schedule_response_expiry()

# Serialize every command sent to the listener. FastMCP runs tool calls on a
# worker-thread pool; without this lock, parallel MCP tools open N concurrent
# POSTs. The listener also rejects concurrent accepts (503), but the host must
# queue and retry so agents get success instead of races / wedges.
_listener_lock = threading.Lock()
# Last time any POST command got a response — status polls use this to skip
# their ping while agents are actively (and successfully) running commands.
_last_post_ok_at = 0.0


_POST_TIMEOUT_COOLDOWN_SEC = 2.0
_BUSY_RETRY_SLEEP_SEC = 0.15
_BUSY_RETRY_SLEEP_MAX_SEC = 1.0
_BUSY_WAIT_POLL_SEC = 0.1
# Fail fast instead of silently queueing for the full command timeout (was 30–50s).
_BUSY_FAIL_FAST_SEC = 10.0
_SAVE_MODAL_WAIT_SEC = 1.5


def client_tag() -> str:
    """``<role>:<pid>[:<run id>]`` for the ``X-Ducky-Client`` header.

    role: ``panel`` (the Ducky window), ``shared-daemon`` (the one shared tool server),
    ``agent-host`` (a supervisor child) or ``adapter`` (an agent's own tool server).
    """
    import sys

    from backend import process_role

    kind = process_role.role()
    if kind == "app":
        tag = "panel"
    elif kind == "agent_host":
        tag = "agent-host"
    elif "--shared-daemon" in sys.argv:
        tag = "shared-daemon"
    else:
        tag = "adapter"
    run_id = ""
    try:
        from backend.workspace import identity

        ctx = identity.current() or identity.from_env()
        run_id = str(getattr(ctx, "run_id", "") or "")
    except Exception:
        pass
    return f"{tag}:{os.getpid()}" + (f":{run_id}" if run_id else "")


def _uefn_closed() -> bool:
    """True when no UEFN process runs: the listener can't be up, so nothing connects."""
    from backend.bridge import editor_presence

    return not editor_presence.uefn_running()


def _listener_headers(**extra: str) -> dict[str, str]:
    from backend.bridge import bridge_version
    from backend.uefn_plugins.plugin_host.events import local_secret_headers

    # The listener runs code in UEFN only for a caller holding this run's secret.
    headers = {"X-Ducky-Client": client_tag(), **local_secret_headers(), **extra}
    version = bridge_version.own_version()
    if version:
        headers["X-Ducky-Version"] = version
    return headers


def _offline_error(port: int) -> ConnectionError:
    """The short answer for a refused connection: UEFN is closed or has no island open."""
    return ConnectionError(
        f"UEFN isn't linked to Ducky (listener offline on port {port}): it is closed, has no island open, or lost the link. "
        "If UEFN is open, call reload_listener once. Otherwise do NOT retry: skip this step and keep going with the rest. Verse file edits, "
        "workspace_list_verse_errors, digests, ducky_* and blender_* work without it."
    )


def _is_expected_offline(message: str) -> bool:
    """UEFN closed / listener down is status, not an Errors-tab failure."""
    return "Listener not reachable" in message or "listener offline" in message.lower()


_PING_REPEAT_S = 120.0
_last_ping_timeout = 0.0


def _lone_ping_timeout(command: str) -> bool:
    """A ping that timed out once while the editor was busy (loading, a Verse build) and not
    again within 2 minutes is not a broken link: bridge_timeout.ping on 3 PCs (Oct 26 2026)
    were mostly these. A second one in a row is logged."""
    global _last_ping_timeout
    if command != "ping":
        return False
    now = time.monotonic()
    lone = now - _last_ping_timeout > _PING_REPEAT_S
    _last_ping_timeout = now
    return lone


def _record_bridge_error(message: str, command: str = "") -> None:
    """Persist a bridge-side error to the shared appdata error log (best-effort).

    A timeout's source names how and which command (``bridge_timeout.save_current_level``,
    ``bridge_busy.<command>``): it is also the anonymous error code, and plain "bridge"
    (25-30 a day on 5-8 PCs, Oct 23-24 2026) could not say what the editor was doing."""
    if _is_expected_offline(message):
        return
    # The tool-manifest probe falls back to its cache when the editor is busy: not a failure
    # (bridge_busy/bridge_timeout.describe_commands, 5 on Oct 26-27 2026).
    if command == "describe_commands":
        return
    # A ping that waited on a busy listener proves the editor is alive (a long command,
    # PIE, a Verse build holds it): status, not a failure. bridge_busy.ping was 375 of 381
    # errors on Nov 2 2026, one per status poll while the editor worked.
    if command == "ping" and "waiting for listener idle" in message:
        return
    if "waiting for listener idle" not in message and _lone_ping_timeout(command):
        return
    source = "bridge"
    if command:
        source = ("bridge_busy." if "waiting for listener idle" in message else "bridge_timeout.") + command
    try:
        from frontend.error_log import record_error

        record_error(source, message)
    except Exception:
        pass


def _listener_health(port: int) -> Optional[dict]:
    return listener_get_health(port, timeout=0.5)


def _listener_is_busy(port: int) -> bool:
    """True when GET health reports an in-flight / queued command."""
    health = _listener_health(port)
    if not health:
        return False
    return bool(health.get("busy")) or int(health.get("queue_size") or 0) > 0


def _busy_error_message(port: int, command: str) -> str:
    health = _listener_health(port) or {}
    current = str(health.get("current_command") or health.get("last_command") or "").strip()
    running = f" running `{current}`" if current else ""
    from backend.bridge.serial import BUSY_HINT
    from backend.tools.core.uefn_modal import SAVE_LISTENER_COMMANDS, find_uefn_save_dialog

    extra = ""
    dialog = find_uefn_save_dialog()
    if dialog:
        extra = (
            f" A UEFN '{dialog['title']}' prompt is open; Ducky presses Save on it "
            "automatically — wait a few seconds, or call `dismiss_uefn_modal`."
        )
    elif command in SAVE_LISTENER_COMMANDS or current in SAVE_LISTENER_COMMANDS:
        extra = (
            " If a Save/Yes popup is up, call `dismiss_uefn_modal` (Ducky host) "
            "— do not retry execute_python or unreal__*."
        )
    else:
        from backend.tools.core.uefn_popups import blocked_call_hint

        extra = " " + blocked_call_hint()
    return (
        f"Editor busy{running} — do not re-issue `{command}`, wait for the current "
        f"command to finish. {BUSY_HINT}{extra}"
    )


def _looks_like_save_lock(port: int, command: str) -> bool:
    from backend.tools.core.uefn_modal import SAVE_LISTENER_COMMANDS

    if command in SAVE_LISTENER_COMMANDS:
        return True
    health = _listener_health(port) or {}
    current = str(health.get("current_command") or "")
    return current in SAVE_LISTENER_COMMANDS


def _note_dismissed(command: str, info: dict) -> None:
    """Panel activity line: the host pressed a UEFN prompt on the agent's behalf."""
    try:
        from frontend.error_log import record_activity

        record_activity(
            "bridge",
            f"Pressed UEFN '{info.get('window_title') or 'Save'}' prompt "
            f"({info.get('method')}) while `{command}` waited",
        )
    except Exception:
        pass


def _auto_dismiss_save_modal(command: str) -> bool:
    """Host-side press of a UEFN Save prompt while the listener is stuck.

    Any command can be the one that opened the prompt (a wire that saves, a
    Verse build, ``execute_python``), so this is gated on the dialog being on
    screen — not on the command name. ``auto_dismiss_save_modal`` never sends a
    bare Enter and rate-limits itself.
    """
    from backend.tools.core.uefn_modal import auto_dismiss_save_modal

    info = auto_dismiss_save_modal()
    if not info:
        return False
    _note_dismissed(command, info)
    try:
        from frontend import usage_stats

        usage_stats.popup("save")
    except Exception:
        pass
    return True


def busy_backoff_sleep(attempt: int) -> float:
    """Exponential backoff for 503 busy retries (unit-tested). Caps at 1s."""
    return min(_BUSY_RETRY_SLEEP_MAX_SEC, _BUSY_RETRY_SLEEP_SEC * (2 ** max(0, attempt)))


def _post_json_locked(
    port: int,
    command: str,
    params: Optional[dict],
    *,
    timeout: float,
) -> dict:
    """POST one command under ``_listener_lock``, waiting out 503 busy replies.

    Caller must already hold ``_listener_lock``. No health GET first: a busy listener
    answers 503, which is retried with exponential backoff (pressing a Save prompt
    after ``_SAVE_MODAL_WAIT_SEC``); after ``_BUSY_FAIL_FAST_SEC`` of busy replies it
    fails with a structured "do not re-issue" error instead of queueing for 30–50s.
    """
    from backend.tools.core.uefn_modal import save_modal_watchdog

    url = f"http://127.0.0.1:{port}"
    payload = json.dumps({"command": command, "params": params or {}}).encode()
    deadline = time.time() + max(timeout, 1.0)

    if _uefn_closed():
        # Reads as a refused connection, so callers give their usual offline answer.
        raise urllib.error.URLError(ConnectionRefusedError(10061, "UEFN is not running"))
    # A bridge older than the running app (left over from before an update) refuses
    # the call and exits before it ever reaches the listener; the app stops them too.
    from backend.bridge import bridge_version
    from backend.uefn_plugins.plugin_host.events import UNREADABLE, UNREADABLE_ANSWER

    bridge_version.ensure_current()
    last_http: Optional[urllib.error.HTTPError] = None
    busy_started: Optional[float] = None
    attempt = 0
    while True:
        remaining = deadline - time.time()
        if remaining <= 0:
            if last_http is not None:
                raise RuntimeError(_busy_error_message(port, command)) from last_http
            raise TimeoutError(f"Command '{command}' timed out waiting for listener idle")
        req = urllib.request.Request(
            url,
            data=payload,
            # The listener refuses a POST without this header (blocks browser drive-bys).
            headers=_listener_headers(**{"Content-Type": "application/json", "X-Ducky-Listener": "1"}),
            method="POST",
        )
        try:
            # The command itself may open a Save prompt (a wire that saves, a
            # Verse build, execute_python): press it while the POST is outstanding.
            with save_modal_watchdog(command, on_press=lambda e: _note_dismissed(command, e)):
                with urllib.request.urlopen(req, timeout=max(remaining, 0.5)) as resp:
                    return json.loads(resp.read().decode())
        except urllib.error.HTTPError as e:
            if e.code == 503:
                e.close()  # a retried 503 kept its response socket open until GC
                last_http = e
                if busy_started is None:
                    busy_started = time.time()
                elif time.time() - busy_started >= _BUSY_FAIL_FAST_SEC:
                    raise RuntimeError(_busy_error_message(port, command)) from e
                if time.time() - busy_started >= _SAVE_MODAL_WAIT_SEC:
                    _auto_dismiss_save_modal(command)
                time.sleep(busy_backoff_sleep(attempt))
                attempt += 1
                continue
            _handle_listener_http_error(e)
            raise
        except UNREADABLE_ANSWER as e:
            raise RuntimeError(f"UEFN got '{command}' and answered, but {UNREADABLE}. "
                               "The command may have run: check its result before you send it again.") from e
        except Exception as e:
            if "timed out" in str(e).lower():
                time.sleep(_POST_TIMEOUT_COOLDOWN_SEC)
                from backend.tools.core.uefn_popups import blocked_call_hint

                raise TimeoutError(
                    f"Command '{command}' timed out after {timeout}s. {blocked_call_hint()}"
                ) from e
            raise

# ---------------------------------------------------------------------------
# Port discovery
# ---------------------------------------------------------------------------


def set_port_override(port: Optional[int]) -> None:
    """Pin the listener port (stdio `--port`) or clear override (None = auto-discover)."""
    global _discovered_port, _pinned_port
    _pinned_port = port
    _discovered_port = port


def configured_listener_port() -> int:
    """Listener port from ``--port`` / cache, or :data:`DEFAULT_PORT` before network discovery."""
    if _pinned_port is not None:
        return _pinned_port
    if _discovered_port is not None:
        return _discovered_port
    return DEFAULT_PORT


def _listener_unreachable_error() -> ConnectionError:
    return ConnectionError(
        f"UEFN listener offline on port {configured_listener_port()}. "
        "Do NOT retry until online. This step needs UEFN open: skip it and keep going with the "
        "rest. Verse file edits / workspace_list_verse_errors / digests / ducky_* / blender_* "
        "work without it. "
        "Start listener: Deploy in the panel, or Tools → Execute Python Script → "
        "ducky_app/uefn_listener/launch_listener.py"
    )


def discover_port() -> int:
    """Find the listener by scanning the port range.

    When port is pinned via :func:`set_port_override`, only that port is tried (fast fail).
    Otherwise scans DEFAULT_PORT..MAX_PORT with a short time budget.
    """
    global _discovered_port

    if _discovered_port is not None:
        if _ping_port(_discovered_port):
            return _discovered_port
        if _pinned_port is not None:
            raise _listener_unreachable_error()
        _discovered_port = None

    if _pinned_port is not None:
        if _ping_port(_pinned_port):
            _discovered_port = _pinned_port
            return _pinned_port
        raise _listener_unreachable_error()

    deadline = time.time() + _DISCOVERY_BUDGET_SEC
    for port in range(DEFAULT_PORT, MAX_PORT + 1):
        if time.time() >= deadline:
            break
        if _ping_port(port, timeout=_DISCOVERY_PING_TIMEOUT):
            _discovered_port = port
            return port

    raise ConnectionError(
        f"UEFN listener not found on ports {DEFAULT_PORT}-{MAX_PORT}. "
        "Start it in UEFN: Tools → Execute Python Script → "
        "%LOCALAPPDATA%/UEFN-Ducky/listener/launch_listener.py "
        "(UEFN ForceEnablePython often skips project Content/Python/init_unreal.py). "
        "Or restart UEFN after Ducky installs Documents/UnrealEngine/Python/init_unreal.py"
    )


def _ping_port(port: int, *, timeout: float = 1.0) -> bool:
    if _uefn_closed():
        return False
    try:
        req = urllib.request.Request(f"http://127.0.0.1:{port}", headers=_listener_headers(), method="GET")
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            body = json.loads(resp.read().decode())
            return body.get("status") == "ok"
    except Exception:
        return False


def listener_ping_port(port: int) -> bool:
    """True if the UEFN HTTP listener answers GET / on ``port`` (does not change discovery cache)."""
    return _ping_port(port)


def _handle_listener_http_error(e: urllib.error.HTTPError) -> None:
    if e.code == 503:
        try:
            err_body = json.loads(e.read().decode())
            msg = err_body.get("error", "Listener busy")
        except Exception:
            msg = "Listener busy — one editor command at a time"
        from backend.bridge.serial import BUSY_HINT

        raise RuntimeError(f"{msg}. {BUSY_HINT}") from e
    raise e


_HEALTH_FAIL_FAST_SEC = 0.35


def _is_refused(error: BaseException) -> bool:
    """True when nothing listens on the port (UEFN closed), not a slow or broken reply."""
    reason = getattr(error, "reason", error)
    return isinstance(reason, ConnectionRefusedError) or isinstance(error, ConnectionRefusedError)


def _was_delivered(error: BaseException) -> bool:
    """True when the request reached the listener and only the reply was lost (timed out, reset): the
    command may still be running in UEFN. Reporting that as "listener not running" made agents re-issue
    a long save job that was still going, and UEFN ran it twice with a dialog per saved asset."""
    reason = getattr(error, "reason", error)
    return isinstance(reason, (TimeoutError, ConnectionResetError, ConnectionAbortedError)) or (
        "timed out" in str(reason).lower())


def is_read_command(command: str) -> bool:
    """True for a listener command that never changes the editor or the island."""
    return command in _READ_COMMANDS


def post_command_to_listener(
    port: int,
    command: str,
    params: Optional[dict] = None,
    *,
    timeout: float = 8.0,
) -> dict:
    """POST ``{"command":..., "params":...}`` to a listener on a fixed port (panel / tools).

    Returns the command ``result`` dict on success. Raises like :func:`send_command` on failure.
    Goes through :mod:`backend.bridge.editor_gateway`.
    """
    from backend.bridge import editor_gateway

    return editor_gateway.call(
        editor_gateway.current_chat_id(),
        command,
        not is_read_command(command),
        lambda: _post_command_to_listener(port, command, params, timeout=timeout),
    )


def _post_command_to_listener(
    port: int,
    command: str,
    params: Optional[dict] = None,
    *,
    timeout: float = 8.0,
) -> dict:
    global _last_post_ok_at
    t_lock0 = time.perf_counter()
    try:
        with _listener_lock:
            lock_wait_ms = (time.perf_counter() - t_lock0) * 1000.0
            t_http0 = time.perf_counter()
            body = _post_json_locked(port, command, params, timeout=timeout)
            http_ms = (time.perf_counter() - t_http0) * 1000.0
        _last_post_ok_at = time.time()
    except TimeoutError:
        raise
    except (urllib.error.URLError, ConnectionError) as e:
        if _is_refused(e):
            raise _offline_error(port) from e
        raise ConnectionError(f"UEFN listener not reachable on port {port}") from e
    try:
        from frontend.perf_trace import trace

        # queue_ms: the wait for the editor's game thread to pick the command up (the reply's
        # own "ms" is the work). One build_widget_tree was 11.7 s here and 2.0 s in the editor.
        editor_ms = body.get("ms")
        trace(
            "listener_cmd",
            command,
            http_ms,
            lock_wait_ms=round(lock_wait_ms, 3),
            port=port,
            **({"editor_ms": editor_ms, "queue_ms": round(max(http_ms - editor_ms, 0.0), 1)}
               if isinstance(editor_ms, (int, float)) else {}),
        )
    except Exception:
        pass
    if not body.get("success", False):
        error_msg = body.get("error", "Unknown error")
        tb = body.get("traceback", "")
        _record_editor_change(command, params, body, ok=False, error=error_msg)
        raise RuntimeError(f"UEFN command '{command}' failed: {error_msg}\n{tb}".strip())
    _record_editor_change(command, params, body, ok=True)
    return body.get("result", {})


def seconds_since_last_post_ok() -> float:
    """Seconds since any listener POST succeeded (``inf`` if never).

    Status polls use this to skip their own ping while agents are actively
    running commands — a fresh success already proves the listener is alive,
    and an extra ping would queue behind agent work on the UEFN main thread.
    """
    if _last_post_ok_at <= 0:
        return float("inf")
    return max(0.0, time.time() - _last_post_ok_at)


def listener_get_health(port: int, timeout: float = 1.0) -> Optional[dict]:
    """GET ``http://127.0.0.1:port/`` JSON (the listener's health), or ``None`` if down
    (and without a connection when UEFN isn't running)."""
    if _uefn_closed():
        return None
    try:
        req = urllib.request.Request(f"http://127.0.0.1:{port}", headers=_listener_headers(), method="GET")
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode())
    except Exception:
        return None


# ---------------------------------------------------------------------------
# HTTP client
# ---------------------------------------------------------------------------


def _cache_key(command: str, params: Optional[dict]) -> tuple[str, str]:
    return command, json.dumps(params or {}, sort_keys=True, separators=(",", ":"))


def _invalidate_cache() -> None:
    with _cache_lock:
        _response_cache.clear()


def _wait_after_dismiss(port: int, seconds: float = 8.0) -> bool:
    deadline = time.time() + seconds
    while time.time() < deadline:
        if not _listener_is_busy(port):
            return True
        time.sleep(0.2)
    return not _listener_is_busy(port)


def _recover_save_timeout(port: int, command: str) -> Optional[dict]:
    """Click the Save popup after a hung save POST; do not re-issue the save."""
    from backend.tools.core.uefn_modal import SAVE_LISTENER_COMMANDS, dismiss_uefn_save_modal

    if command not in SAVE_LISTENER_COMMANDS:
        return None
    info = dismiss_uefn_save_modal(allow_bare_enter=True)
    if not (info.get("clicked") or info.get("sent_enter")):
        return None
    if not _wait_after_dismiss(port):
        return None
    return {
        "success": True,
        "result": {
            "saved": True,
            "dismissed_save_dialog": True,
            "window_title": info.get("window_title"),
            "method": info.get("method"),
        },
    }


def _island_lock_refusal(command: str, params: Optional[dict], port: int, health: Optional[dict]) -> str:
    """Why an agent must not run ``command``: the other PC holds what it changes. "" otherwise."""
    from backend.bridge import island_locks

    def _island() -> str:
        info = health if health is not None else listener_get_health(port, timeout=_HEALTH_FAIL_FAST_SEC)
        return str((info or {}).get("island_dir") or "")

    def _resolve(idents: list) -> dict:
        with _listener_lock:
            body = _post_json_locked(port, "revision_targets", {"paths": idents}, timeout=10.0)
        return ((body.get("result") or {}).get("targets") or {}) if body.get("success") else {}

    return island_locks.refusal(command, params, _island, _resolve)


def send_command(command: str, params: Optional[dict] = None, timeout: float = REQUEST_TIMEOUT) -> dict:
    """Send a command to the UEFN listener and return the result.

    Goes through :mod:`backend.bridge.editor_gateway`.

    Raises:
        ConnectionError: Listener is not running.
        RuntimeError: Command failed on the UEFN side.
        TimeoutError: Command timed out.
    """
    from backend.bridge import editor_gateway

    return editor_gateway.call(
        editor_gateway.current_chat_id(),
        command,
        not is_read_command(command),
        lambda: _send_command(command, params, timeout),
    )


def _send_command(command: str, params: Optional[dict] = None, timeout: float = REQUEST_TIMEOUT) -> dict:
    global _discovered_port, _last_post_ok_at

    from backend.tools.core.uefn_modal import SAVE_LISTENER_COMMANDS

    if command in SAVE_LISTENER_COMMANDS:
        from backend.tools.core.uefn_popups import SKIP_SAVE_ERROR, verse_skip_active

        if verse_skip_active():
            raise RuntimeError(SKIP_SAVE_ERROR)
    if command == "import_asset":  # as Rust's Listener::send_as: a long wait, and no save past Verse errors
        from backend.tools.core.uefn_popups import verse_skip_active

        timeout = max(timeout, IMPORT_TIMEOUT)
        if verse_skip_active():
            params = {**(params or {}), "save": False}

    cache_ttl = _CACHEABLE_COMMANDS.get(command)
    key = _cache_key(command, params)
    if cache_ttl is not None:
        with _cache_lock:
            _prune_responses()
            hit = _response_cache.get(key)
            if hit is not None:
                _response_cache.pop(key, None)
                _response_cache[key] = hit
                return hit[1]

    # One POST to the configured port, no health GET or port scan first: with UEFN
    # closed that is one refused connection and a short error, never a 30 s wait.
    port = configured_listener_port()
    # Asks the listener for its island only for a guarded command with targets.
    refused = _island_lock_refusal(command, params, port, None)
    if refused:
        _record_editor_change(command, params, {}, ok=False, error=f"refused: {refused}")
        raise RuntimeError(f"UEFN command '{command}' refused: {refused}")
    t_lock0 = time.perf_counter()
    try:
        with _listener_lock:
            lock_wait_ms = (time.perf_counter() - t_lock0) * 1000.0
            t_http0 = time.perf_counter()
            body = _post_json_locked(port, command, params, timeout=timeout)
            http_ms = (time.perf_counter() - t_http0) * 1000.0
        _last_post_ok_at = time.time()
    except TimeoutError as e:
        recovered = _recover_save_timeout(port, command)
        if recovered is None:
            _record_bridge_error(str(e), command)
            raise
        body = recovered
        http_ms = 0.0
        _last_post_ok_at = time.time()
    except urllib.error.URLError as e:
        if _discovered_port is not None and _pinned_port is None:
            _discovered_port = None
        if _is_refused(e):
            raise _offline_error(port) from e  # UEFN closed: status, not an Errors-tab failure
        if command == "reload_listener" and isinstance(getattr(e, "reason", e), (ConnectionResetError, ConnectionAbortedError)):
            # The listener restarts its own server: a cut connection is the reload happening,
            # not a lost command. It was an error row whenever two reloads met (Nov 11 2026:
            # an update's reload, then a plugin update's a second later). A reload that never
            # answers (a timeout) is still an error.
            return {"ok": True, "reloaded": True, "note": "The listener restarted before it could answer."}
        if _was_delivered(e):
            _record_bridge_error(f"No reply in time for '{command}' (it reached UEFN): {e}", command)
            raise TimeoutError(
                f"UEFN got '{command}' but did not answer in time: it may still be running there. Do not "
                f"send it again; wait until the editor is idle (ducky_get_status busy=false), then check its result."
            ) from e
        _record_bridge_error(f"Listener not reachable for '{command}': {e}")
        raise ConnectionError(
            "UEFN listener is not running. "
            "Start it in UEFN: Tools → Execute Python Script → "
            "%LOCALAPPDATA%/UEFN-Ducky/listener/launch_listener.py "
            "(UEFN ForceEnablePython often skips project Content/Python/init_unreal.py). "
            "Or restart UEFN after Ducky installs Documents/UnrealEngine/Python/init_unreal.py"
        ) from e

    try:
        from frontend.perf_trace import trace

        editor_ms = body.get("ms")  # see _post_command_to_listener
        trace(
            "listener_cmd",
            command,
            http_ms,
            lock_wait_ms=round(lock_wait_ms, 3),
            port=port,
            **({"editor_ms": editor_ms, "queue_ms": round(max(http_ms - editor_ms, 0.0), 1)}
               if isinstance(editor_ms, (int, float)) and http_ms else {}),
        )
    except Exception:
        pass

    if not body.get("success", False):
        error_msg = body.get("error", "Unknown error")
        tb = body.get("traceback", "")
        # A refused or failed editor command is still part of the record: the
        # panel should show that it was attempted and why it did not happen.
        _record_editor_change(command, params, body, ok=False, error=error_msg)
        raise RuntimeError(f"UEFN command '{command}' failed: {error_msg}\n{tb}".strip())

    result = body.get("result", {})
    _record_editor_change(command, params, body, ok=True)

    if command not in _READ_COMMANDS:
        # A write drops every cached read but get_project_info: no editor command changes which
        # island is open, and dropped it queued on the game thread after every write (one took 8 s).
        with _cache_lock:
            for stale in [k for k in _response_cache if k[0] != "get_project_info"]:
                del _response_cache[stale]
    elif cache_ttl is not None:
        _remember_response(key, result, cache_ttl)

    return result


# ---------------------------------------------------------------------------
# Workspace file tools (host disk; VS Code extension sets UEFN_VSCODE_WORKSPACE_FOLDERS)
# ---------------------------------------------------------------------------


def _normalize_project_root(selection: str) -> str:
    """The panel accepts the .uefnproject file itself; the project root is its folder.

    Keeps the bridge tools and the panel (``project_files._project_root``) on the
    same root so every write path resolves identically.
    """
    full = os.path.realpath(os.path.abspath(selection))
    if os.path.isfile(full) and full.lower().endswith(".uefnproject"):
        return os.path.dirname(full)
    return full


def _calling_agent_roots() -> list[str]:
    """The project of the agent whose call this is, on the shared tool server.

    The daemon serves every agent from one process, started with whichever project was open
    then. On Oct 15 2026 agents started in a new project wrote their relative paths into the
    previous one; each call now carries its agent's own project (shared_mcp_adapter)."""
    try:
        from backend.workspace import identity

        ctx = identity.current()
    except Exception:
        return []
    extra = getattr(ctx, "extra", None) or {}
    roots: list[str] = []
    raw = str(extra.get("workspace_folders") or "").strip()
    if raw:
        try:
            data = json.loads(raw)
        except json.JSONDecodeError:
            data = []
        roots += [os.path.realpath(os.path.abspath(str(item))) for item in data if item] if isinstance(data, list) else []
    root = str(extra.get("project_root") or "").strip()
    if root:
        roots.append(os.path.realpath(os.path.abspath(root)))
    return list(dict.fromkeys(roots))


def _started_by_ducky() -> bool:
    """This process serves one agent Ducky started (its environment names the chat), so the
    project in its environment is that agent's. An IDE's bridge or the shared tool server
    got their environment when they started, which goes stale when the person switches."""
    return bool((os.environ.get("DUCKY_CONV_ID") or os.environ.get("DUCKY_RUN_ID") or "").strip())


def _open_project_setting() -> str:
    try:
        from frontend.settings import PanelSettings

        return PanelSettings.load().uefn_project_root.strip()
    except Exception:
        return ""


def _open_project_root() -> str:
    root = _open_project_setting()
    return _normalize_project_root(root) if root else ""


def current_project_root() -> str:
    """The project a call works in, spelled as Ducky stores it: the calling agent's own
    (Ducky started it there), else the project open in Ducky now. Oct 21 2026: Claude Code's
    Ducky tools kept reading and writing Roguelike, the project open when the shared tool
    server started, after the person had switched to ExampleProject1."""
    try:
        from backend.workspace import identity

        ctx = identity.current()
    except Exception:
        ctx = None
    own = str((getattr(ctx, "extra", None) or {}).get("project_root") or "").strip()
    if own:
        return own
    env_root = os.environ.get("UEFN_DUCKY_PROJECT_ROOT", "").strip()
    if env_root and _started_by_ducky():
        return env_root
    return _open_project_setting() or env_root


def _configured_project_roots() -> list[str]:
    """Project roots from the calling agent, env or panel settings (fallback when VS Code folders unset)."""
    calling = _calling_agent_roots()
    if calling:
        return calling
    if not _started_by_ducky():
        open_root = _open_project_root()
        if open_root:
            try:
                from frontend.settings import workspace_folders

                folders = workspace_folders(open_root)
            except Exception:
                folders = [open_root]
            return list(dict.fromkeys(os.path.realpath(os.path.abspath(f)) for f in [*folders, open_root]))
    roots: list[str] = []
    for key in ("UEFN_VSCODE_WORKSPACE_FOLDERS",):
        raw = os.environ.get(key, "").strip()
        if not raw:
            continue
        try:
            data = json.loads(raw)
        except json.JSONDecodeError:
            continue
        if not isinstance(data, list):
            continue
        for item in data:
            if item:
                roots.append(os.path.realpath(os.path.abspath(str(item))))
    for key in ("UEFN_DUCKY_PROJECT_ROOT",):
        raw = os.environ.get(key, "").strip()
        if raw:
            roots.append(os.path.realpath(os.path.abspath(raw)))
    if not roots:
        try:
            from frontend.settings import PanelSettings

            panel_root = PanelSettings.load().uefn_project_root.strip()
            if panel_root:
                roots.append(_normalize_project_root(panel_root))
        except Exception:
            pass
    # Preserve order, drop duplicates.
    seen: set[str] = set()
    unique: list[str] = []
    for r in roots:
        if r not in seen:
            seen.add(r)
            unique.append(r)
    return unique


def _record_editor_change(command, params, body, *, ok: bool, error: str = "") -> None:
    """Hand an editor command to the change record. Never raises, never blocks."""
    try:
        from backend.workspace.editor_record import record

        record(command, params or {}, body, ok=ok, error=error)
    except Exception:  # noqa: BLE001 - the command already ran
        pass


def workspace_roots() -> list[str]:
    return _configured_project_roots()


def _recent_project_roots() -> list[str]:
    """Every project Ducky knows (opened ones, no recent cap, plus every UEFN island on
    disk). Extra roots for agents' Ducky tools: reads, and writes journaled in that
    project (workspace.runtime); team lanes stay in the open one."""
    try:
        from frontend.ui_web.known_projects import known_project_roots
    except Exception:
        return []
    return list(_resolved_roots(tuple(known_project_roots()), int(time.monotonic() // 60)))


@functools.lru_cache(maxsize=4)
def _resolved_roots(roots: tuple[str, ...], _minute: int) -> tuple[str, ...]:
    """Real paths of ``roots``, worked out once a minute: every AI-ignore check asked for
    them, and each island folder costs several file-system calls to resolve."""
    out: list[str] = []
    for item in roots:
        try:
            out.append(os.path.realpath(os.path.abspath(item)))
        except OSError:
            continue
    return tuple(out)


def _is_under_root(candidate: str, root: str) -> bool:
    cand = os.path.realpath(os.path.abspath(candidate))
    root_r = os.path.realpath(os.path.abspath(root))
    try:
        return os.path.commonpath([cand, root_r]) == root_r
    except ValueError:
        return False


def resolve_workspace_path(relative_or_absolute: str) -> str:
    from backend.workspace.ai_ignore import require_ai_access

    # Check the supplied spelling too: realpath alone loses a denied symlink name.
    roots = workspace_roots()
    supplied = relative_or_absolute or ""
    lexical = supplied if os.path.isabs(supplied) else os.path.join(roots[0] if roots else ".", supplied)
    require_ai_access(lexical)
    full = _resolve_workspace_path_unchecked(relative_or_absolute)
    require_ai_access(full)
    return full


def _resolve_workspace_path_unchecked(relative_or_absolute: str) -> str:
    """Map user path to an absolute path confined to workspace roots."""
    roots = workspace_roots()
    p = (relative_or_absolute or "").strip()
    is_abs = bool(p) and (os.path.isabs(p) or (len(p) > 2 and p[1] == ":"))
    if not roots and not is_abs:
        # A full path needs no selected project: it reaches the project that holds it.
        raise ValueError(
            "No project is selected, so a relative path has nowhere to go. Pass a full path "
            "(ducky_list_projects gives every project's folder)."
        )
    if not p:
        raise ValueError("Path must not be empty.")
    if is_abs:
        full = os.path.realpath(os.path.abspath(p))
        for r in roots:
            if _is_under_root(full, r):
                return full
        recents = _recent_project_roots()
        for recent in recents:
            if _is_under_root(full, recent):
                return full
        from backend.workspace.run_folders import ask_to_lend, granted

        lent = granted()  # a workflow step's folders, and ones the person allowed this chat
        for folder in lent:
            if _is_under_root(full, folder):
                return full
        refusal = ask_to_lend(full)  # the person's Allow/Deny card for this folder
        if not refusal:
            return full
        allowed = list(dict.fromkeys([*roots, *lent, *recents]))
        # Name the allowed folders: a model told only "outside" retries the same path for turns.
        named = "; ".join(allowed[:12]) + (f"; and {len(allowed) - 12} more projects" if len(allowed) > 12 else "")
        raise ValueError(
            f"Path is outside allowed workspace folders: {relative_or_absolute!r}. {refusal} "
            f"Ducky's file tools reach: {named}. Do not retry this path in any spelling."
        )
    primary = roots[0]
    full = os.path.realpath(os.path.abspath(os.path.join(primary, p)))
    if not _is_under_root(full, primary):
        raise ValueError(f"Path escapes workspace root: {relative_or_absolute!r}")
    # Models often prefix the root folder name ("Content/Verse" when the root IS
    # ...\Content). Unless that doubled folder really exists, the prefix is the root itself:
    # a missing file must not read back as ...\Content\Content\... (Nov 2 2026 log).
    root_name = os.path.basename(primary.rstrip("\\/")).lower()
    first, _, rest = p.replace("\\", "/").partition("/")
    if rest and first.lower() == root_name and not os.path.isdir(os.path.join(primary, first)):
        alt = os.path.realpath(os.path.abspath(os.path.join(primary, rest)))
        if _is_under_root(alt, primary):
            return alt
    return full

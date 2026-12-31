"""Reliable shutdown of Ducky's Python process."""

from __future__ import annotations

import os
import subprocess
import sys
import threading
from typing import Any

from frontend.app_paths import stop_bridges_ps
from frontend.frozen_process import release_panel_process

_CREATE_NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)
_exit_lock = threading.Lock()
_exit_started = False
# Exit never takes longer than this, whatever a step below waits for (the launcher gives its
# backend the same 5 s). The window is off the screen long before.
EXIT_LIMIT_S = 5.0


def _stop_all_agents() -> None:
    try:
        from frontend.ui_web.agent_turns.state import join_running_agents

        join_running_agents(0.5)
    except Exception:
        pass


def _stop_all_terminals() -> None:
    try:
        from frontend.ui_web.terminal import get_terminal_manager

        get_terminal_manager().shutdown_all()
    except Exception:
        pass


def _flush_space_sync() -> None:
    """Send shared-space changes still queued, for at most 5 s (the provider plugin is
    still loaded)."""
    try:
        from backend.uefn_plugins.sync_scheduler import flush

        flush(timeout=5.0)
    except Exception:
        pass


def _stop_mcp_plugins() -> None:
    try:
        from backend.mcp_plugins.client_pool import shutdown_plugin_pool

        shutdown_plugin_pool()
    except Exception:
        pass



def _stop_cpu_workers() -> None:
    from backend.workspace.diff_workers import shutdown

    shutdown()


def _terminate_process() -> None:
    if sys.platform == "win32":
        try:
            import ctypes

            ctypes.windll.kernel32.TerminateProcess(
                ctypes.windll.kernel32.GetCurrentProcess(),
                0,
            )
        except Exception:
            pass
    os._exit(0)


def _spawn_kill_uefn_processes() -> None:
    """Fire-and-forget reaper for this Ducky's IDE bridge workers.

    Spawned **detached** so it outlives this panel's own termination, and first in the exit:
    PowerShell takes 1 to 2 s to start, and a step that ran long used to leave no time for it.
    It force-kills this Ducky's bridges, never another Ducky's and never a Ducky window
    (app_paths.stop_bridges_ps). (IDE-managed bridges may still be respawned by the IDE
    itself — that is outside our control; close/disable the IDE's UEFN MCP to stop those
    for good.)
    """
    if sys.platform != "win32":
        return
    # DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: no console, and not reaped with the panel.
    flags = _CREATE_NO_WINDOW | 0x00000008 | 0x00000200
    ps = "Start-Sleep -Milliseconds 300; " + stop_bridges_ps()
    try:
        subprocess.Popen(
            ["powershell", "-NoProfile", "-NonInteractive", "-Command", ps],
            creationflags=flags,
            close_fds=True,
        )
    except Exception:
        pass


def _stop_tray(api: Any) -> None:
    tray = getattr(api, "_tray", None)
    if tray is None:
        return
    try:
        t = threading.Thread(target=tray.stop, name="tray-stop", daemon=True)
        t.start()
        t.join(0.2)
    except Exception:
        pass
    try:
        api._tray = None  # type: ignore[attr-defined]
    except Exception:
        pass


def hard_exit(*, api: Any = None, keep_others: bool = False) -> None:
    """Kill this process immediately. Must not return.

    ``keep_others``: switching to a newer version, so the IDE bridges and the newer
    Ducky this one just started keep running (a normal quit stops every Ducky process).
    """
    global _exit_started
    with _exit_lock:
        if _exit_started:
            return
        _exit_started = True

    try:
        from frontend import boot_report

        boot_report.mark("closed")
    except Exception:
        pass
    try:
        from frontend import install_health

        install_health.record("exit")
    except Exception:
        pass
    limit = threading.Timer(EXIT_LIMIT_S, _terminate_process)
    limit.daemon = True
    limit.start()
    if not keep_others:
        _spawn_kill_uefn_processes()
    _stop_all_agents()
    _stop_cpu_workers()
    _stop_all_terminals()
    _flush_space_sync()
    _stop_mcp_plugins()
    release_panel_process()
    if api is not None:
        _stop_tray(api)
    _terminate_process()


def _start_hard_exit(*, api: Any = None) -> None:
    """Run hard_exit off the pywebview API thread so Exit all does not freeze the UI."""
    threading.Thread(
        target=lambda: hard_exit(api=api),
        name="app-exit-hard",
        daemon=True,
    ).start()


def _best_effort_cleanup(*, api: Any, tk_root: Any, window_holder: dict[str, object]) -> None:
    _stop_tray(api)
    w = window_holder.get("window")
    if w is not None:
        try:
            w.destroy()
        except Exception:
            pass
    if tk_root is not None:
        try:
            tk_root.quit()
        except Exception:
            pass
        try:
            tk_root.destroy()
        except Exception:
            pass


def abort_and_quit(
    *,
    api: Any,
    tk_root: Any,
    window_holder: dict[str, object],
) -> None:
    """Exit even when an agent is running or HTTP/tool calls are in flight."""
    try:
        from frontend import usage_stats

        usage_stats.app_closing()
    except Exception:
        pass
    threading.Thread(
        target=_best_effort_cleanup,
        kwargs={"api": api, "tk_root": tk_root, "window_holder": window_holder},
        name="app-exit-cleanup",
        daemon=True,
    ).start()
    _start_hard_exit(api=api)

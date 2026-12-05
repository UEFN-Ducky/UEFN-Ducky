"""Reliable process shutdown for the pywebview panel (Tk after() is not pumped)."""

from __future__ import annotations

import os
import queue
import re
import subprocess
import sys
import threading
import traceback
from collections.abc import Callable
from typing import Any

from frontend.app_paths import stop_bridges_ps
from frontend.frozen_process import release_panel_process

_CREATE_NO_WINDOW = getattr(subprocess, "CREATE_NO_WINDOW", 0)
_exit_lock = threading.Lock()
_exit_started = False
# Exit never takes longer than this, whatever a step below waits for (the launcher gives its
# backend the same 5 s). The window is off the screen long before.
EXIT_LIMIT_S = 5.0

# Cross-thread work for the Tk pump. pywebview bridge threads must not call
# ``tk_root.after`` — that raises "main thread is not in main loop".
_tk_call_queue: queue.Queue[Callable[[], None]] = queue.Queue()


def schedule_tk_call(fn: Callable[[], None]) -> None:
    """Run ``fn`` on the Tk pump thread (safe from JS-bridge workers). macOS has no Tk
    pump (Cocoa owns the main thread): ``fn`` runs on a thread of its own."""
    if sys.platform == "darwin":
        threading.Thread(target=fn, name="tk-call", daemon=True).start()
        return
    _tk_call_queue.put(fn)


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


PORTS_BLOCKED_TITLE = "Ports blocked by Windows"


def _ports_blocked(exc: BaseException | str) -> bool:
    """WinError 10013 that settings.bind_with_fallback could not move past (every pair refused)."""
    if not isinstance(exc, OSError):
        return False
    from frontend.settings import bind_refused

    return bind_refused(exc)


def _webview2_missing(exc: BaseException | str) -> bool:
    from frontend.webview2_runtime import WebView2Missing

    return isinstance(exc, WebView2Missing)


def _format_fatal_message(exc: BaseException | str) -> str:
    if isinstance(exc, str):
        return exc
    if _webview2_missing(exc):
        return str(exc)  # already the whole message, in plain words
    msg = "".join(traceback.format_exception_only(type(exc), exc)).strip()
    if not msg:
        msg = repr(exc)
    if _ports_blocked(exc):
        # ponytail: "Copy details" is the native box's Ctrl+C (copies all of the text, error line included).
        return (
            "Windows is blocking the network ports Ducky uses (often Hyper-V/WSL reserved ranges). "
            "Restart the PC or run: netsh int ipv4 show excludedportrange protocol=tcp\n\n"
            f"Details (Ctrl+C copies them): {msg}"
        )
    text = str(exc)
    from frontend.bundle_root import is_packaged_runtime

    # An installed DLL gone (antivirus, a cut-short update): pywebview raised "Cannot find
    # Microsoft.Web.WebView2.Core.dll" at ready_for_webview_start on 1.2.462 (Nov 3 2026).
    missing_dll = re.search(r"[\w.\-]+\.dll", text, re.I) if isinstance(exc, FileNotFoundError) else None
    if missing_dll and is_packaged_runtime():
        return (
            f"An installed UEFN Ducky file is missing: {missing_dll.group(0)}. Antivirus software "
            "may have removed it.\n\n"
            "Run the latest UEFN Ducky Setup from https://uefnducky.org again "
            "to repair the installation. Your chats and settings are kept."
        )
    if "Panel build incomplete" in text or "React build not found" in text or "Panel dist missing" in text:
        if is_packaged_runtime():
            return (
                "Some installed UEFN Ducky files are missing or damaged.\n\n"
                "Run the latest UEFN Ducky Setup from https://uefnducky.org again "
                "to repair the installation. Your chats and settings are kept."
            )
        return (
            f"{msg}\n\n"
            "Rebuild the panel UI (cd ducky_app/frontend/ui_web/web && npm run build), "
            "then rebuild or restart the app."
        )
    return msg


def fatal_error_and_exit(
    exc: BaseException | str,
    *,
    api: Any = None,
    tk_root: Any = None,
) -> None:
    """Show a blocking error dialog when possible, then terminate the whole process."""
    # SystemExit is a normal exit (e.g. second-launch handoff) — never show as a crash.
    if isinstance(exc, SystemExit):
        hard_exit(api=api)
        return
    try:
        from frontend.error_log import record_error

        detail = (exc if isinstance(exc, str)
                  else "".join(traceback.format_exception(type(exc), exc, exc.__traceback__)))
        if _webview2_missing(exc):
            from frontend.webview2_runtime import ERROR_CODE

            record_error(ERROR_CODE, str(exc).split("\n", 1)[0])  # counted apart from other startup errors
        else:
            record_error("startup", detail)
    except Exception:
        pass
    try:
        from frontend import boot_report

        boot_report.mark("fatal", error=exc if isinstance(exc, str) else "".join(
            traceback.format_exception(type(exc), exc, exc.__traceback__)))
    except Exception:
        pass
    message = _format_fatal_message(exc) if not isinstance(exc, str) else exc
    if sys.platform == "darwin":
        from frontend import mac_alert

        title = PORTS_BLOCKED_TITLE if _ports_blocked(exc) else "UEFN Ducky"
        mac_alert.ask(title, message)
        hard_exit(api=api)
        return
    try:
        import tkinter as tk
        from tkinter import messagebox

        root = tk_root
        owns_root = False
        if root is None:
            root = tk.Tk()
            root.withdraw()
            owns_root = True
        try:
            title = PORTS_BLOCKED_TITLE if _ports_blocked(exc) else "UEFN Ducky"
            if _webview2_missing(exc):
                # The fix is one install from Microsoft: offer to open its page.
                if messagebox.askyesno(title, message + "\n\nOpen Microsoft's download page now?", parent=root, icon="error"):
                    import webbrowser

                    from frontend.webview2_runtime import DOWNLOAD_PAGE

                    webbrowser.open(DOWNLOAD_PAGE)
            else:
                messagebox.showerror(title, message, parent=root)
        finally:
            if owns_root:
                try:
                    root.destroy()
                except Exception:
                    pass
    except Exception:
        pass
    hard_exit(api=api)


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


def request_app_exit(
    *,
    api: Any,
    tk_root: Any,
    window_holder: dict[str, object],
) -> None:
    abort_and_quit(api=api, tk_root=tk_root, window_holder=window_holder)


EXIT_SIGNALS = ("SIGTERM", "SIGINT", "SIGHUP")


def install_exit_signals(on_exit: Callable[[], None]) -> bool:
    """Linux: SIGTERM, SIGINT, SIGHUP (logout, ``kill``, Ctrl+C) and logind's
    ``PrepareForShutdown`` run *on_exit*, the same exit as the window's Quit. Call it from the
    main thread. Windows keeps its own path (the launcher's WM_ENDSESSION). True when set."""
    if not sys.platform.startswith("linux"):
        return False
    import signal

    for name in EXIT_SIGNALS:
        signal.signal(getattr(signal, name), lambda _sig, _frame: on_exit())
    threading.Thread(target=watch_logind, args=(on_exit,), name="logind-watch", daemon=True).start()
    return True


def install_app_exit_signals(*, api: Any, tk_root: Any, window_holder: dict[str, object]) -> bool:
    """:func:`install_exit_signals` wired to :func:`request_app_exit`."""
    return install_exit_signals(
        lambda: request_app_exit(api=api, tk_root=tk_root, window_holder=window_holder))


def _prepare_for_shutdown(line: str) -> bool:
    """A ``gdbus monitor`` line that says the PC is about to shut down or restart."""
    return "PrepareForShutdown" in line and "true" in line.split("PrepareForShutdown", 1)[1]


def watch_logind(on_exit: Callable[[], None], cmd: list[str] | None = None) -> None:
    """Run *on_exit* when logind announces a shutdown. ``gdbus`` ships with GLib (WebKitGTK
    needs it), so no D-Bus library. Returns when the monitor ends (no system bus)."""
    # ponytail: no delay inhibitor; SIGTERM from systemd still runs the same exit if we're late.
    cmd = cmd or ["gdbus", "monitor", "--system", "--dest", "org.freedesktop.login1",
                  "--object-path", "/org/freedesktop/login1"]
    try:
        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, errors="replace")
    except OSError:
        return
    assert proc.stdout is not None
    with proc:  # closes the pipe and reaps the monitor however this ends
        for line in proc.stdout:
            if _prepare_for_shutdown(line):
                proc.kill()
                on_exit()
                return


def start_tk_pump(make_root: Callable[[], Any]) -> Any:
    """Make the hidden Tk root ON the pump thread and run its mainloop there; return the root.

    Tcl serves a Tk from its own thread only, and accepts other threads' calls only while
    that thread sits in mainloop. The old pump called update() on the splash root the main
    thread made while the main thread was blocked in webview.start: every call raised 'main
    thread is not in main loop', so the pump stopped a second after start and queued work
    (the stuck-splash crash pop-up) never ran."""
    ready = threading.Event()
    holder: dict[str, Any] = {}

    def _drain(root: Any) -> None:
        try:
            while True:
                fn = _tk_call_queue.get_nowait()
                try:
                    fn()
                except Exception:
                    pass
        except queue.Empty:
            pass
        try:
            root.after(50, _drain, root)
        except Exception:
            pass

    def _pump() -> None:
        try:
            root = make_root()
        except Exception:
            root = None
        holder["root"] = root
        ready.set()
        if root is None:
            return
        _drain(root)
        try:
            root.mainloop()
        except Exception:
            pass

    threading.Thread(target=_pump, name="tk-pump", daemon=True).start()
    ready.wait(10.0)
    return holder.get("root")

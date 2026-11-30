"""PyWebView shell for the React control panel."""

from __future__ import annotations

import os
import sys
import threading
import time
import logging
from pathlib import Path

from frontend import platform_info
from frontend.bundle_root import is_packaged_runtime, packaged_data_root
from frontend.frozen_process import (
    claim_panel_process,
    reclaim_stale_panel_process,
)
from frontend.settings import PANEL_LISTENER_PORT
from frontend.tray_icon import tray_class, tray_supported
from frontend.ui_web.shutdown import request_app_exit, start_tk_pump


def _allow_screencast_without_gesture() -> None:
    """ponytail: getDisplayMedia from a panel event has no transient activation."""
    if sys.platform != "win32":
        return
    try:
        import winreg

        path = r"Software\Policies\Microsoft\Edge\WebView2\ScreenCaptureWithoutGestureAllowedForOrigins"
        key = winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, path, 0, winreg.KEY_SET_VALUE)
        try:
            winreg.SetValueEx(key, "1", 0, winreg.REG_SZ, "http://127.0.0.1:*")
            winreg.SetValueEx(key, "2", 0, winreg.REG_SZ, "http://localhost:*")
        finally:
            winreg.CloseKey(key)
    except Exception:
        pass


def webview_icon_path() -> Path | None:
    """Window icon for ``webview.start``. GTK's GdkPixbuf can't read the ``.ico``
    ("Compressed icons are not supported") and pywebview then makes no window at all,
    so Linux gets the PNG the tray draws."""
    from frontend.tray_icon import resolve_app_icon_path, resolve_status_png_path

    if platform_info.IS_LINUX:
        return resolve_status_png_path("online")
    return resolve_app_icon_path()


def webview_gui() -> dict[str, str]:
    """pywebview backend: GTK (WebKitGTK, never its Qt fallback) on Linux, Cocoa (WKWebView)
    on macOS, its default (WebView2) on Windows."""
    if platform_info.IS_LINUX:
        return {"gui": "gtk"}
    if sys.platform == "darwin":
        return {"gui": "cocoa"}
    return {}


def _since_boot_ms() -> float:
    raw = os.environ.get("UEFN_DUCKY_BOOT_T0")
    try:
        return round((time.perf_counter() - float(raw)) * 1000.0, 1) if raw else 0.0
    except ValueError:
        return 0.0


def write_splash_ready(window_ms: float, painted_ms: float) -> Path | None:
    """Linux: tell the launcher's splash the panel painted (``launcher/ready-<pid>.json``).

    The Linux launcher passes its pid as ``UEFN_DUCKY_SPLASH_PID`` and closes the splash when
    this file appears. No pid: nothing to tell, returns None.
    """
    pid = os.environ.get("UEFN_DUCKY_SPLASH_PID", "").strip()
    if not pid.isdigit():
        return None
    from frontend import native_switch

    path = native_switch.ready_path(int(pid))
    native_switch._write_json(path, {"window_ms": window_ms, "painted_ms": painted_ms})
    return path


def _web_root() -> Path:
    if is_packaged_runtime():
        base = packaged_data_root()
        if base:
            candidate = base / "frontend" / "ui_web" / "web" / "dist"
            from frontend.ui_web.panel_assets import ensure_panel_dist

            return ensure_panel_dist(candidate)
    return Path(__file__).resolve().parent / "web" / "dist"


def _connection_mode_from_status(cached: dict | None) -> str:
    """The icon's mode from the last fetched status. The icon never asks the listener: Nov 4-5
    2026, its own probe sent an idle UEFN a health GET every minute (100 in 13 minutes before
    that, every 8 s). The status is fetched on a UEFN tool call or the person's refresh."""
    if not isinstance(cached, dict):
        from frontend.ui_web.lag.listener_status_cache import last_status

        cached = last_status()
    if isinstance(cached, dict):
        if bool(cached.get("wedged")):
            return "wedged"
        if bool(cached.get("online")):
            return "online"
    return "offline"


def _apply_shell_icons(api: object, mode: str) -> None:
    from frontend.ui_web import focus_windows

    focus_windows.set_connection_mode(mode)
    tray = getattr(api, "_tray", None)
    if tray:
        tray.set_connection_mode(mode)
    window = getattr(api, "_window_holder", {}).get("window")
    if window is not None:
        try:
            from frontend.ui_web.win_frameless import set_window_icon_hwnd

            set_window_icon_hwnd(window, mode=mode)
        except Exception:
            pass


def uefn_link_mode(api: object) -> str:
    """online / offline / wedged, from the status the page last fetched (never a listener request)."""
    cached = getattr(api, "_last_listener_status", None)
    return _connection_mode_from_status(cached if isinstance(cached, dict) else None)


def _poll_once(api: object, last_mode: str | None) -> str | None:
    """One heartbeat round: the icons and usage stats change only when the mode does."""
    try:
        mode = uefn_link_mode(api)
        if mode != last_mode:
            _apply_shell_icons(api, mode)
            try:
                from frontend import usage_stats

                usage_stats.uefn_mode(mode)
            except Exception:
                pass
        return mode
    except Exception:
        return last_mode


def _poll_listener(api: object) -> None:
    """Tray + taskbar icon heartbeat: the last fetched status only, never a listener request."""
    last_mode: str | None = None
    while True:
        last_mode = _poll_once(api, last_mode)
        time.sleep(8)


def _start_boot_meters() -> None:
    """Once the main window exists: the core-wait meter and the crash report's memory
    heartbeat. A failure here never blocks boot."""
    try:
        from frontend import self_health

        self_health.start_core_wait()
    except Exception:
        logging.getLogger(__name__).warning("core-wait meter did not start", exc_info=True)
    try:
        from frontend import boot_report
        from frontend.ui_web.agent_turns.state import list_running_agents

        boot_report.start_heartbeat(lambda: len(list_running_agents()))
    except Exception:
        logging.getLogger(__name__).warning("crash heartbeat did not start", exc_info=True)


def _install_crash_dumps() -> None:
    """The window is up, so pythonnet is loaded: keep .NET's unhandled exceptions. The native
    dump filter is a session service (frontend/session_services.py)."""
    if _managed_handler:
        return
    try:
        # 0x8001010d and friends end the process as an unhandled .NET exception: keep its
        # managed stack, which the native dump and faulthandler never show.
        from System import AppDomain, UnhandledExceptionEventHandler  # type: ignore[import-not-found]

        from frontend import boot_report

        def _on_unhandled(_sender, args) -> None:
            boot_report.managed_exception(str(args.ExceptionObject))

        _managed_handler["handler"] = UnhandledExceptionEventHandler(_on_unhandled)
        AppDomain.CurrentDomain.UnhandledException += _managed_handler["handler"]
    except Exception:
        logging.getLogger(__name__).warning(".NET crash handler not installed", exc_info=True)


_managed_handler: dict[str, object] = {}  # keeps the delegate alive for the process


def hidden_tk_root():
    """The withdrawn Tk root the tray and pop-ups use, or None when there is no X display.

    Tk speaks X11 only: on a pure Wayland session (no Xwayland, no DISPLAY) it can't start,
    so Linux skips Tk without importing it and the Tk users get None, which they allow.
    macOS never starts Tk: it and Cocoa both need the main thread."""
    if sys.platform == "darwin":
        return None
    if platform_info.IS_LINUX and not os.environ.get("DISPLAY"):
        return None
    import tkinter as tk

    root = tk.Tk()
    root.withdraw()
    return root


def _boot_trace(name: str, t0: float, **meta: object) -> None:
    """Record one cold-start phase; never raises."""
    try:
        from frontend import boot_report

        boot_report.stage(name)
    except Exception:
        pass
    try:
        from frontend.perf_trace import ensure_started, trace

        ensure_started()
        duration_ms = (time.perf_counter() - t0) * 1000.0
        total_ms = None
        raw = os.environ.get("UEFN_DUCKY_BOOT_T0")
        if raw:
            try:
                total_ms = round((time.perf_counter() - float(raw)) * 1000.0, 1)
            except ValueError:
                pass
        payload = dict(meta)
        if total_ms is not None:
            payload["total_ms"] = total_ms
        trace("boot", name, duration_ms=duration_ms, **payload)
    except Exception:
        pass


_LIVING_PANEL_WAIT_S = 45.0


def ducky_process_alive(pid: int) -> bool:
    """``pid`` is still a running Ducky (not a process that got its number since)."""
    from frontend.open_files import panel_process_alive

    if not panel_process_alive(pid):
        return False
    try:
        import psutil

        return psutil.Process(pid).name().lower().startswith("uefn-ducky")
    except Exception:
        return True  # alive by the check above; not knowing its name is no reason to kill it


_ducky_process_alive = ducky_process_alive


def _hand_off_to_living_panel(open_paths: list[str], deep_links: list[str]) -> bool:
    """Pass this launch to the Ducky in panel.pid. True when it took it.

    A first short try, so a stale panel.pid never stalls a cold start. A Ducky that is
    alive but not answering is starting (its server is up ~10 s in) or busy: wait for it.
    Oct 21 2026: opening Ducky while it started killed it as "wedged", and every click
    after that killed the next one. Only a Ducky silent this long is stuck (reclaimed)."""
    from frontend.open_files import read_living_panel_pid, try_handoff_to_running

    living = read_living_panel_pid()
    if living is None:
        return False
    handed = try_handoff_to_running(open_paths, links=deep_links)
    deadline = time.monotonic() + _LIVING_PANEL_WAIT_S
    while not handed and time.monotonic() < deadline and _ducky_process_alive(living):
        handed = try_handoff_to_running(open_paths, links=deep_links, retries=1, timeout_s=2.0)
    return bool(handed)


def run() -> None:
    import sys

    # The panel (never an IDE/agent bridge) may run the one-time ducky.db rebuild at its
    # first open. First thing: the boot traces below start a thread that opens ducky.db.
    from backend.store import db as store_db

    store_db.allow_rebuild()
    from frontend.open_files import (
        cli_deep_links,
        cli_open_paths,
        enqueue_deep_links,
        enqueue_open_paths,
        read_living_panel_pid,
        register_windows_open_with,
        register_windows_url_protocol,
    )

    open_paths = cli_open_paths(sys.argv)
    deep_links = cli_deep_links(sys.argv)
    # Second launch (Open with / drag onto EXE / shortcut while running): hand off
    # to the living panel instead of killing it and starting a duplicate window.
    t_handoff = time.perf_counter()
    from frontend.autostart import started_in_background

    living_pid = read_living_panel_pid()
    if started_in_background() and living_pid is not None and _ducky_process_alive(living_pid):
        # The sign-in start found Ducky already open: leave it as it is (no focus, no window).
        _boot_trace("background_already_running", t_handoff)
        raise SystemExit(0)
    if living_pid is not None:
        if _hand_off_to_living_panel(open_paths, deep_links):
            _boot_trace("handoff_exit", t_handoff)
            try:
                from frontend import boot_report

                boot_report.mark("handoff")
            except Exception:
                pass
            try:
                # Passing a click on to the running Ducky is a good start of this version.
                from frontend import __version__ as _forwarding_version
                from frontend.app_versions import mark_ready

                mark_ready(str(_forwarding_version))
            except Exception:
                pass
            raise SystemExit(0)
        # Fall through: reclaim kills the wedged instance, then we start fresh.
    _boot_trace("handoff", t_handoff)

    if is_packaged_runtime():
        t_reclaim = time.perf_counter()
        reclaim_stale_panel_process()
        try:
            from frontend.frozen_process import reclaim_panel_port
            from frontend.ui_web.panel_httpd import PANEL_UI_HTTP_PORT

            reclaim_panel_port(PANEL_UI_HTTP_PORT)
        except Exception:
            pass
        claim_panel_process()
        _boot_trace("reclaim_claim", t_reclaim)
        # Registry writes are not needed to paint the window — off the critical path.
        def _register_shell_integrations() -> None:
            # A test copy (DUCKY_SANDBOX) shares the person's HKCU: it must not point their
            # Open with, uefn-ducky:// links or sign-in start at itself.
            if os.environ.get("DUCKY_SANDBOX"):
                return
            register_windows_open_with()
            register_windows_url_protocol()
            from frontend.autostart import apply_saved_setting

            apply_saved_setting()

        threading.Thread(
            target=_register_shell_integrations,
            daemon=True,
            name="register-open-with",
        ).start()

    # Cold start: queue CLI paths / deep links until React mounts and consumes them.
    enqueue_open_paths(open_paths)
    enqueue_deep_links(deep_links)

    try:
        _run_panel(api_holder := {"api": None, "tk_root": None, "window_holder": {}})
    except (KeyboardInterrupt, SystemExit):
        raise
    except BaseException as exc:
        if _roll_back_failed_start(exc):
            os._exit(1)
        from frontend.ui_web.shutdown import fatal_error_and_exit

        fatal_error_and_exit(
            exc,
            api=api_holder.get("api"),
            tk_root=api_holder.get("tk_root"),
        )


def _roll_back_failed_start(exc: BaseException) -> bool:
    """A downloaded version that fails before its panel is up goes back to the version
    before it, like launcher.py does for errors outside _run_panel. True when that version
    was started (this process should leave without the error dialog)."""
    try:
        from frontend import __version__
        from frontend import app_versions

        version = str(__version__)
        if not app_versions.failed_while_starting(version):
            return False  # the panel came up: a later error is not a failed start
        return app_versions.fall_back_after_failed_start(version, f"{type(exc).__name__}: {exc}")
    except Exception:
        return False


# pywebview's WinForms/WebView2 backend loads pythonnet and the .NET WinForms and WebView2
# assemblies at import (~0.4 s). Importing only defines classes (the window itself runs on
# pywebview's own STA thread), so it can overlap the panel's own imports on a worker.
_WEBVIEW_WARMUP_MODULES = ("webview", "webview.platforms.winforms")


def _start_import_warmup(modules: tuple[str, ...] = _WEBVIEW_WARMUP_MODULES) -> threading.Thread:
    """Import ``modules`` on a daemon thread; the caller joins it before using them.

    A failed import is left for the main thread's own import to raise as before.
    """
    import importlib

    def _warm() -> None:
        for name in modules:
            try:
                importlib.import_module(name)
            except BaseException:
                logging.getLogger(__name__).debug("warm-up import of %s failed", name, exc_info=True)
                return

    thread = threading.Thread(target=_warm, daemon=True, name="webview-import-warmup")
    thread.start()
    return thread


# Startup work the window does not need (popup guard: ~0.6 s of MCP tool imports, IDE and
# skill shipping, Store updates, scheduler, sync, presence) shared the GIL with the boot
# imports and the page's first API calls. It starts this long after the window shows,
# or at the fallback when no shown event comes (a hidden start after an update switch).
_BACKGROUND_AFTER_SHOWN_S = 1.5
_BACKGROUND_FALLBACK_S = 8.0


def _once(fn):
    """``fn`` runs on the first call only, from whichever thread calls first; never raises."""
    lock = threading.Lock()
    done = [False]

    def run_once() -> None:
        with lock:
            if done[0]:
                return
            done[0] = True
        try:
            fn()
        except Exception:
            logging.getLogger(__name__).warning("deferred startup work failed", exc_info=True)

    return run_once


def _start_later(start, delay_s: float) -> None:
    timer = threading.Timer(delay_s, start)
    timer.daemon = True
    timer.start()


# (name for the log, module, functions called in order). island_watch is not here
# (2026-11-03): the first successful UEFN tool call starts it, and it stops once UEFN closes.
BACKGROUND_STARTERS: tuple[tuple[str, str, tuple[str, ...]], ...] = (
    # UEFN's Verse-error popups on project open get answered (Skip Rebuild → Continue), so an
    # agent or workflow waiting for UEFN never sits behind them. Off the main thread:
    # importing backend.tools.core registers every MCP tool (~0.6 s before the window could open).
    ("popup guard", "backend.tools.core.uefn_popups", ("start_popup_guard",)),
    # A restart forgets the in-memory undo registry, so last session's trash is dead weight.
    ("undo trash purge", "frontend.ui_web.project_files", ("purge_undo_trash",)),
    ("recent project deploy", "frontend.ui_web.project_deploy", ("deploy_all_recent_projects",)),
    ("plugin auto-update", "frontend.duckyos_account", ("auto_apply_store_updates", "start_store_update_retries")),
    # Rust's scheduler runs by default; this one only with DUCKY_WORKFLOW_SCHEDULER=python.
    ("workflow scheduler", "backend.automations.scheduler", ("start_scheduler_if_named",)),
    # Shared spaces sync in the background: after writes, on a timer, at start.
    ("shared-space sync", "backend.uefn_plugins.sync_scheduler", ("start",)),
    ("team keeper", "frontend.ui_web.team_keeper", ("start_team_keeper",)),
    # Stuck states that once waited for a person to notice put right by themselves.
    ("auto-heal", "frontend.auto_heal", ("start",)),
)


def run_background_starters() -> None:
    """Each starter in turn; a failing one is logged by name and the rest still start."""
    import importlib

    for name, module, funcs in BACKGROUND_STARTERS:
        try:
            mod = importlib.import_module(module)
            for func in funcs:
                getattr(mod, func)()
        except Exception:
            logging.getLogger(__name__).warning("%s did not start", name, exc_info=True)


def make_background_work():
    """Start the cheap settings/env setup now; return the run-once starter of the deferred
    startup work. The window starts it after it shows; ``--backend`` after its hello.
    Never raises: on a failure the starter does nothing."""
    try:
        try:
            from frontend.perf_trace import ensure_started

            ensure_started()
        except Exception:
            pass

        def _startup_env() -> None:
            # Cheap, and the page's first calls read it: right away, not with the deferred work.
            try:
                from frontend.settings import PanelSettings, apply_workspace_env
                from backend.uefn_plugins.panel_presence import forget_all

                forget_all()  # no plugin panel is open yet; a crash may have left old rows
                apply_workspace_env(PanelSettings.load().uefn_project_root)
            except Exception:
                pass

        threading.Thread(target=_startup_env, daemon=True, name="panel-startup-env").start()

        def _startup_bg() -> None:
            run_background_starters()

        def _presence_bg() -> None:
            try:
                from frontend.duckyos_account import start_presence_heartbeat

                start_presence_heartbeat()
            except Exception:
                pass

        def _start_background_work_now() -> None:
            # Listener + skills + Cursor/Claude/Antigravity — newest for this EXE, off UI thread
            # so the window paints immediately instead of blocking 15–20s on sync/copytrees.
            # ide_apply / merge skip writes when mcp.json is already current (avoids Cursor
            # "Reloading model…" reconnect mid-chat).
            try:
                from frontend.appdata_maintenance import start_appdata_maintenance_async
                from frontend.ship_newest import ship_newest_everywhere_async

                ship_newest_everywhere_async(apply_ides=True, force_skills=False)
                start_appdata_maintenance_async()
            except Exception:
                pass
            threading.Thread(target=_startup_bg, daemon=True, name="panel-startup-bg").start()
            threading.Thread(target=_presence_bg, daemon=True, name="duckyos-presence-start").start()

        return _once(_start_background_work_now)
    except Exception:
        return lambda: None


def boot_panel_api():
    """The process's one PanelApi (window, HTTP, phone, website and MCP calls all use it)."""
    t_import_api = time.perf_counter()
    # The launcher set up SSL's Windows certificate store on a thread (frontend/ssl_boot.py):
    # done before anything here can open an HTTPS connection.
    from frontend.ssl_boot import wait as wait_for_ssl_boot

    wait_for_ssl_boot()
    from frontend.ui_web.panel_api import shared_panel_api

    _boot_trace("import_panel_api", t_import_api)

    t_api_init = time.perf_counter()
    api = shared_panel_api()
    _boot_trace("panel_api_init", t_api_init)
    return api


def install_workspace_services() -> None:
    """Workspace adapters, the human-edit watch and the boot orphan close; never raises."""
    try:
        from frontend.ui_web.workspace_bootstrap import install as install_workspace_adapters

        install_workspace_adapters()
    except Exception:
        logging.getLogger(__name__).warning("workspace adapters failed to install", exc_info=True)
    try:
        from backend.workspace.human_watch import start as start_human_watch

        start_human_watch()
    except Exception:
        logging.getLogger(__name__).warning("human watch failed to start", exc_info=True)
    try:
        from frontend.ui_web.changesets_api import heal_orphans_in_background

        heal_orphans_in_background()
    except Exception:
        logging.getLogger(__name__).warning("boot orphan close failed to start", exc_info=True)


def start_panel_server(ui_port: int | None = None) -> tuple[str, bool, str]:
    """The panel's loopback HTTP server (or the Vite dev URL): ``(url, web_debug, bundled_http)``.

    The window and ``--backend`` both serve the panel through this, on the same port, unless
    ``--backend`` passes ``ui_port`` (the launcher owns the public port and proxies there)."""
    bundled_index = _web_root() / "index.html"
    if not bundled_index.is_file():
        raise FileNotFoundError(
            "React build not found. Run: cd ducky_app/frontend/ui_web/web && npm ci && npm run build "
            "or set UEFN_DUCKY_WEB_DEV=http://localhost:5173"
        )
    from frontend.ui_web.panel_httpd import start_panel_ui_server
    from frontend.ui_web.web_dev import resolve_web_url

    bundled_http = start_panel_ui_server(bundled_index.parent, bind_port=ui_port)
    url, web_debug = resolve_web_url(
        bundled_index_uri=bundled_index.as_uri(),
        bundled_http_url=bundled_http,
    )
    return url, web_debug, bundled_http


def webview_profile_dir() -> str | None:
    """The one stable WebView2 profile (local storage, HTTP and V8 caches) beside our AppData."""
    try:
        from frontend.settings import default_app_data_dir

        return str(default_app_data_dir() / "webview")
    except Exception:
        logging.getLogger(__name__).warning("webview storage path unavailable", exc_info=True)
        return None


def _run_panel(api_holder: dict[str, object]) -> None:
    webview_warmup = _start_import_warmup() if sys.platform == "win32" else None
    from backend.workspace.diff_workers import enable as enable_diff_workers

    enable_diff_workers()
    background_work: dict[str, object] = {"start": make_background_work()}

    # WebView2 paints this color for not-yet-rendered regions (e.g. area newly exposed while
    # resizing), instead of stark white. Must be set before the WebView2 environment is created;
    # the env var is more reliable than the DefaultBackgroundColor property (WebView2Feedback
    # BackgroundColor spec). ARGB hex — match the dark shell / boot splash (#0a0a0a).
    os.environ.setdefault("WEBVIEW2_DEFAULT_BACKGROUND_COLOR", "FF0A0A0A")
    # Screen pick and LAN candidates; without the graphics card when it was just full (busy_pc).
    from frontend import busy_pc

    os.environ.setdefault("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", busy_pc.browser_arguments())
    _allow_screencast_without_gesture()

    # The panel API loads no webview/pythonnet, so it imports and starts here while the
    # warm-up thread is still loading .NET WinForms (~0.4-0.6 s), not after it.
    api = boot_panel_api()

    t_webview = time.perf_counter()
    if webview_warmup is not None:
        webview_warmup.join(timeout=30)
    import webview

    from frontend.ui_web.win_frameless import (
        ensure_app_user_model_id,
        install_pywebview_chrome_patches,
        install_sync_drag_bridge,
        use_system_decorations,
    )

    ensure_app_user_model_id()
    install_pywebview_chrome_patches()
    install_sync_drag_bridge()

    webview.settings["DRAG_REGION_SELECTOR"] = ".pywebview-native-drag-disabled"
    webview.settings["DRAG_REGION_DIRECT_TARGET_ONLY"] = False
    # UEFN_DUCKY_WEBVIEW_DEBUG_PORT=9333 opens Chrome DevTools Protocol on the
    # shipped build. Off unless set: a released panel with an open debug port is
    # a local attack surface. Without this a performance problem that only
    # reproduces in the frozen EXE cannot be inspected at all — the source build
    # is a different code path, so "run it from source" is not a substitute.
    _dbg_port = os.environ.get("UEFN_DUCKY_WEBVIEW_DEBUG_PORT", "").strip()
    if _dbg_port.isdigit() and 1024 <= int(_dbg_port) <= 65535:
        webview.settings["REMOTE_DEBUGGING_PORT"] = int(_dbg_port)
        logging.getLogger(__name__).warning("WebView2 remote debugging on port %s", _dbg_port)
    _boot_trace("webview_import_patches", t_webview)
    install_workspace_services()
    api_holder["api"] = api
    api._tray = None  # type: ignore[attr-defined]
    window_holder: dict[str, object] = {}
    api_holder["window_holder"] = window_holder
    api._window_holder = window_holder  # type: ignore[attr-defined]
    # Filled by the Tk pump thread's hidden root (tray, pop-ups) once the window started.
    tk_root_holder: dict[str, object] = {"root": None}

    # Register BEFORE the panel HTTP server starts so a second-instance Open-with
    # handoff never hits a window where the endpoint exists but the handler does not.
    try:
        from frontend.open_files import (
            enqueue_deep_links,
            enqueue_open_paths,
            set_deep_link_handler,
            set_open_files_handler,
        )
        from frontend.ui_web.file_drop_import import _notify_deep_links, _notify_open_external

        def _show_window() -> object | None:
            w = window_holder.get("window")
            if w is None:
                return None
            try:
                w.show()
                window_holder["hidden"] = False
            except Exception:
                pass
            try:
                w.restore()
            except Exception:
                pass
            if platform_info.IS_LINUX:
                from frontend.ui_web import focus_windows

                # show() alone never takes focus from another app on Linux; a second launch
                # leaves its xdg-activation token in XDG_ACTIVATION_TOKEN.
                focus_windows.raise_main_window()
            return w

        def _on_open_files(paths: list[str]) -> None:
            # Always queue too: CustomEvent can fire before React's listener mounts.
            if paths:
                enqueue_open_paths(paths)
            w = _show_window()
            if w is not None and paths:
                _notify_open_external(w, paths)

        def _on_deep_links(links: list[str]) -> None:
            if links:
                enqueue_deep_links(links)
            w = _show_window()
            if w is not None and links:
                _notify_deep_links(w, links)

        set_open_files_handler(_on_open_files)
        set_deep_link_handler(_on_deep_links)
    except Exception:
        pass

    def on_exit() -> None:
        request_app_exit(
            api=api,
            tk_root=tk_root_holder.get("root"),
            window_holder=window_holder,
        )

    def on_hide() -> None:
        w = window_holder.get("window")
        if w is not None:
            try:
                w.hide()
                window_holder["hidden"] = True
            except Exception:
                pass

    def restore() -> None:
        w = window_holder.get("window")
        if w is not None:
            try:
                w.show()
                window_holder["hidden"] = False
            except Exception:
                pass
            try:
                from frontend.ui_web.webview_recover import nudge_webview_visible

                nudge_webview_visible(w)
            except Exception:
                pass

    api.bind_window(None, on_hide=on_hide, on_exit=on_exit)

    t_httpd = time.perf_counter()
    from frontend.ui_web.web_dev import is_dev_panel

    url, web_debug, _bundled_http = start_panel_server()
    _boot_trace("http_server", t_httpd)
    title = "UEFN Ducky (Dev)" if is_dev_panel() else "UEFN Ducky"
    from frontend.ui_web import window_bounds

    saved = window_bounds.get_bounds("main")
    # Just switched from an older version (frontend/update_swap.py): open the way it was left.
    from frontend.app_versions import take_handover

    handover = take_handover()
    from frontend.autostart import started_in_background

    # Windows sign-in start (frontend/autostart.py): ready in the tray, the window shows on
    # the first click of the shortcut, the tray icon or an Open with.
    start_hidden = bool(handover.get("hidden")) or started_in_background()
    window_holder["hidden"] = start_hidden
    t_window = time.perf_counter()
    window = webview.create_window(
        title,
        url=url,
        width=saved["width"] if saved else 920,
        height=saved["height"] if saved else 640,
        x=saved["x"] if saved else None,
        y=saved["y"] if saved else None,
        min_size=(700, 480),
        resizable=True,
        hidden=start_hidden,
        maximized=bool(handover.get("maximized")) and not start_hidden,
        # Linux can opt into the desktop's own title bar (KDE); Windows is always frameless.
        frameless=not use_system_decorations(),
        easy_drag=False,
        # Match boot splash / critical.css so the chrome never flashes white.
        background_color="#0a0a0a",
        js_api=api,
    )
    window_bounds.track(window, "main")
    from frontend.ui_web.webview_memory import install as install_memory_policy
    from frontend.ui_web.webview_memory import trim_if_bloated

    install_memory_policy(window)
    try:
        from frontend import boot_report

        boot_report.on_heartbeat(lambda beat: trim_if_bloated(window, beat))
    except Exception:
        pass
    window_holder["window"] = window
    api.bind_window(window, on_hide=on_hide, on_exit=on_exit)
    _boot_trace("create_window", t_window)
    _start_boot_meters()

    if platform_info.IS_LINUX:
        window_ms = _since_boot_ms()

        def _on_loaded_splash() -> None:
            try:
                write_splash_ready(window_ms, _since_boot_ms())
            except Exception:
                pass

        window.events.loaded += _on_loaded_splash

    # Copy files dropped from Explorer onto the Content tree (hooks window.events.loaded).
    try:
        from frontend.ui_web.file_drop_import import install_file_drop_import

        install_file_drop_import(window, api)
    except Exception:
        pass

    from frontend.ui_web import browser_overlay, focus_windows

    focus_windows.configure(api=api, base_url=url.split("?")[0], main_window=window)
    browser_overlay.configure(main_window=window)

    def _refresh_window_chrome() -> None:
        try:
            from frontend.ui_web.win_frameless import refresh_window_chrome, reset_webview_pin

            refresh_window_chrome(window)
            reset_webview_pin(window)
        except Exception:
            pass

    def _on_maximized() -> None:
        api._maximized = True
        _refresh_window_chrome()

    def _on_restored() -> None:
        api._maximized = False
        _refresh_window_chrome()

    window.events.maximized += _on_maximized
    window.events.restored += _on_restored

    def _apply_window_icon() -> None:
        # Set the runtime HICON so the taskbar / Alt-Tab / Task Manager show the app icon (not just
        # the .exe file icon). The native handle may not exist the instant 'shown' fires, so retry.
        try:
            from frontend.ui_web.win_frameless import refresh_window_chrome, set_window_icon_hwnd
        except Exception:
            return
        cached = getattr(api, "_last_listener_status", None)
        mode = _connection_mode_from_status(cached if isinstance(cached, dict) else None)
        for _ in range(20):
            if refresh_window_chrome(window, pin=True) and set_window_icon_hwnd(window, mode=mode):
                return
            time.sleep(0.1)

    def _on_shown() -> None:
        threading.Thread(target=_apply_window_icon, daemon=True, name="window-icon").start()
        _start_later(background_work["start"], _BACKGROUND_AFTER_SHOWN_S)
        _install_crash_dumps()
        try:
            from frontend import boot_report

            boot_report.stage("window_shown")
            boot_report.mark("ok")
            from frontend.ui_web.panel_httpd import page_files
            from frontend.ui_web.shutdown import schedule_tk_call

            from frontend.ui_web.webview_recover import page_start_watch, reload_main_page

            # Drawn but no page_started 20 s later: one silent reload.
            watch = page_start_watch(lambda: bool(boot_report._page.get("started")),
                                     lambda: reload_main_page(window))
            boot_report.on_stage(watch)
            if any(s[0] == "ui_drawn" for s in boot_report._state.get("stages") or []):
                watch("ui_drawn")  # drawn before the window's shown event got here
            # Still on the loading splash a minute later: a crash, with the pop-up now.
            boot_report.watch_page(
                lambda body: schedule_tk_call(lambda: boot_report.show_now(
                    tk_root_holder["root"], body, reload=lambda: reload_main_page(window))),
                page_files,
            )
        except Exception:
            pass

    window.events.shown += _on_shown

    threading.Thread(target=_poll_listener, args=(api,), daemon=True, name="listener-poll").start()

    def on_closing() -> bool:
        on_hide()
        try:
            from frontend.ui_web.editor_workspace import flush_focus_windows_to_disk

            flush_focus_windows_to_disk()
        except Exception:
            pass
        return False

    window.events.closing += on_closing

    from frontend.ui_web.ui_dispatch import ensure_started

    ensure_started()

    def open_alert(kind: str, target_id: str) -> None:
        """A Windows notification was clicked: the app comes up on that chat or workflow."""
        restore()
        w = window_holder.get("window")
        if w is not None and platform_info.IS_LINUX:
            from frontend.ui_web import focus_windows

            # The click left its xdg-activation token in XDG_ACTIVATION_TOKEN (notifications.py).
            focus_windows.raise_main_window()
        elif w is not None:
            from frontend.ui_web.win_frameless import force_window_foreground

            force_window_foreground(w)
        if kind and target_id:
            from frontend.ui_web.agent_turns.push import push_ui_event

            push_ui_event({"type": "open_target", "kind": kind, "id": target_id})

    def _after_gui_start() -> None:
        # pywebview runs this on its own thread once the GUI loop runs, so WebView2 starts
        # ~0.15 s sooner: the Tk pump, tray, notifications and update switch used to run first.
        # Everything that reads the Tk root goes through tk_root_holder / api, which allow None.
        if sys.platform == "darwin":
            try:
                from PyObjCTools import AppHelper

                from frontend.ui_web.webview_native_menu import mac_complete_menus

                AppHelper.callAfter(mac_complete_menus, on_exit)
            except Exception:
                logging.getLogger(__name__).warning("mac menus not completed", exc_info=True)
        try:
            # The pump thread owns the hidden Tk root the tray and pop-ups use.
            tk_root = start_tk_pump(hidden_tk_root)
            tk_root_holder["root"] = tk_root
            api_holder["tk_root"] = tk_root
            api.bind_tk_root(tk_root)
            if tray_supported():
                try:
                    api._tray = tray_class()(  # type: ignore[attr-defined]
                        tk_root,
                        on_show=restore,
                        on_exit=on_exit,
                        tooltip="UEFN Ducky",
                        status="offline",
                    )
                    api._tray.run_daemon()  # type: ignore[attr-defined]
                except Exception:
                    api._tray = None  # type: ignore[attr-defined]
        except Exception:
            logging.getLogger(__name__).warning("tray / Tk pump did not start", exc_info=True)
        try:
            from frontend import notifications

            tray = getattr(api, "_tray", None)
            notifications.bind_desktop(tray.toast if tray is not None else None, open_alert)
        except Exception:
            logging.getLogger(__name__).warning("desktop notifications did not bind", exc_info=True)
        from frontend.session_services import start_session_services

        start_session_services(api, window_holder, tk_root_holder, handover)

    icon_path = webview_icon_path()
    _start_later(background_work["start"], _BACKGROUND_FALLBACK_S)
    _boot_trace("ready_for_webview_start", time.perf_counter())
    # Dev only: native Inspect menu + DevTools. Store EXE stays shipped; ErrorBoundary
    # still calls open_devtools() when someone actually wants Inspector.
    try:
        webview.settings["OPEN_DEVTOOLS_IN_DEBUG"] = False
    except Exception:
        pass
    _ = web_debug  # still used by resolve_web_url for Vite vs bundled URL
    # Without storage_path pywebview hands WebView2 a fresh tempfile.mkdtemp()
    # profile on every launch. Nothing ever deletes those: this machine had 145
    # of them, 2.18 GB. It also meant a cold browser profile every start — empty
    # HTTP cache and no V8 code cache, so the panel bundle was re-fetched and
    # re-compiled each time. One stable profile beside the rest of our AppData
    # fixes both.
    storage_path = webview_profile_dir()
    if platform_info.IS_WINDOWS:
        from frontend.webview2_repair import ensure as _ensure_webview2_dlls

        _ensure_webview2_dlls()  # an interrupted Setup can leave webview/lib without its DLLs
        from frontend import webview2_runtime

        # No WebView2 runtime: say so, instead of a window on the IE engine stuck on "loading".
        webview2_runtime.require()
    webview.start(
        _after_gui_start,
        **webview_gui(),
        debug=is_dev_panel(),
        icon=str(icon_path) if icon_path else None,
        storage_path=storage_path,
        # pywebview defaults to private mode: WebView2 runs InPrivate, so local
        # storage only lives in memory, and closing the window deletes the whole
        # storage_path folder. Every setting the panel keeps in local storage
        # (menu switches, Appearance, layouts, settings tabs) was gone on each start.
        private_mode=False,
    )

"""Single entry: GUI (default) or ``bridge`` for IDE-spawned MCP stdio.

Frozen builds are PyInstaller **one-file**: code and data live inside ``UEFN-Ducky.exe`` and are
unpacked to a temp directory (``sys._MEIPASS``) at startup. You do **not** ship or place
``.zip``, or other runtime assets next to the executable.
"""

from __future__ import annotations

import os
import sys
from pathlib import Path

# Before anything imports numpy, and inherited by every child (agent hosts, tool servers).
# Nov 5 2026: OpenBLAS commits a 32 MB buffer per CPU thread when numpy loads, 480 MB of
# private memory on a 16-thread PC in every Ducky process, though search only needs one.
BLAS_THREAD_ENV = ("OPENBLAS_NUM_THREADS",)


def limit_blas_threads() -> None:
    for key in BLAS_THREAD_ENV:
        os.environ.setdefault(key, "1")


limit_blas_threads()

# Bootloader leftovers. After Python starts, this process uses sys._MEIPASS;
# children that inherit these think they are still inside our extract dir.
_PYI_BOOT_ENV_KEYS = (
    "_PYI_APPLICATION_HOME_DIR",
    "_PYI_ARCHIVE_FILE",
    "_PYI_PARENT_PROCESS_LEVEL",
    "_PYI_SPLASH_IPC",
    "_MEIPASS2",
)


def scrub_pyinstaller_boot_env() -> None:
    for key in _PYI_BOOT_ENV_KEYS:
        os.environ.pop(key, None)


def _ensure_repo_on_path() -> str:
    """Return repo / MEIPASS root; ensure ``ducky_app`` is on sys.path for ``frontend`` / ``backend``."""
    sys.dont_write_bytecode = True
    if getattr(sys, "frozen", False):
        # One-file EXE: ``_MEIPASS`` is always set (extracted bundle root). Avoid relying on
        # ``dirname(executable)`` for imports — nothing is required beside the ``.exe``.
        root = getattr(sys, "_MEIPASS", None) or os.path.dirname(sys.executable)
        paths = [root]
    else:
        try:
            import __main__ as _main

            if getattr(_main, "__compiled__", None) and getattr(_main, "__file__", None):
                root = str(Path(_main.__file__).resolve().parent)
                paths = [root]
            else:
                frontend_dir = Path(__file__).resolve().parent
                ducky_app = frontend_dir.parent
                root = str(ducky_app.parent)
                paths = [root, str(ducky_app)]
        except Exception:
            frontend_dir = Path(__file__).resolve().parent
            ducky_app = frontend_dir.parent
            root = str(ducky_app.parent)
            paths = [root, str(ducky_app)]
    for p in paths:
        if p not in sys.path:
            sys.path.insert(0, p)
    return root


def _is_stdio_disconnect(exc: BaseException) -> bool:
    """True when Cursor/IDE closed the MCP stdio pipe (normal on reconnect)."""
    if isinstance(exc, RuntimeError) and "cancel scope" in str(exc).lower():
        # anyio/mcp race on reconnect: RequestResponder.__exit__ vs cancelled task.
        return True
    name = exc.__class__.__name__
    if name in ("BrokenResourceError", "BrokenPipeError", "EOFError", "ConnectionResetError"):
        return True
    if isinstance(exc, OSError):
        # Windows often reports Errno 22 (EINVAL) or 9 (EBADF) when the parent
        # closes the redirected stdout pipe — not a real bridge failure.
        if getattr(exc, "errno", None) in (9, 22, 32):  # EBADF, EINVAL, EPIPE
            return True
        msg = str(exc).lower()
        if "invalid argument" in msg or "broken pipe" in msg:
            return True
    if name in ("ExceptionGroup", "BaseExceptionGroup"):
        subs = getattr(exc, "exceptions", ()) or ()
        return bool(subs) and all(_is_stdio_disconnect(sub) for sub in subs)
    # Unwrap nested causes (anyio / TaskGroup wrappers)
    cause = getattr(exc, "__cause__", None) or getattr(exc, "__context__", None)
    if cause is not None and cause is not exc:
        return _is_stdio_disconnect(cause)
    return False


def _patch_mcp_request_responder_idempotent() -> None:
    """Cancel-after-handler must not kill the stdio TaskGroup (mcp SDK race).

    Upstream: python-sdk#2416 / #2949 — ``notifications/cancelled`` can set
    ``_completed`` before ``respond()``; the assert then crashes the bridge.
    Reconnect also trips anyio ``cancel scope`` on ``RequestResponder.__exit__``.
    """
    try:
        import inspect

        from mcp.shared.session import RequestResponder
        from mcp.types import ErrorData
    except Exception:
        return

    if not getattr(RequestResponder, "_ducky_cancel_scope_exit", False):
        orig_exit = getattr(RequestResponder, "__exit__", None)

        def _exit(self, exc_type, exc, tb):  # type: ignore[no-untyped-def]
            try:
                if orig_exit is not None:
                    return orig_exit(self, exc_type, exc, tb)
            except RuntimeError as err:
                if "cancel scope" in str(err).lower():
                    return False
                raise
            return False

        try:
            RequestResponder.__exit__ = _exit  # type: ignore[method-assign]
            RequestResponder._ducky_cancel_scope_exit = True  # type: ignore[attr-defined]
        except Exception:
            pass

    if getattr(RequestResponder, "_ducky_idempotent_respond", False):
        return

    try:
        respond_src = inspect.getsource(RequestResponder.respond)
    except Exception:
        respond_src = ""
    if "assert not self._completed" not in respond_src and "if self._completed" in respond_src:
        return

    async def _respond(self, response):  # type: ignore[no-untyped-def]
        if not getattr(self, "_entered", False):
            raise RuntimeError("RequestResponder must be used as a context manager")
        # Already completed (e.g. concurrent cancellation) — skip silently.
        if getattr(self, "_completed", False):
            return
        if not getattr(self, "cancelled", False):
            self._completed = True
            await self._session._send_response(  # type: ignore[attr-defined]
                request_id=self.request_id, response=response
            )

    async def _cancel(self):  # type: ignore[no-untyped-def]
        if not getattr(self, "_entered", False):
            raise RuntimeError("RequestResponder must be used as a context manager")
        scope = getattr(self, "_cancel_scope", None)
        if scope is None:
            raise RuntimeError("No active cancel scope")
        scope.cancel()
        # Handler already responded — do not send a second JSON-RPC error.
        if getattr(self, "_completed", False):
            return
        self._completed = True
        await self._session._send_response(  # type: ignore[attr-defined]
            request_id=self.request_id,
            response=ErrorData(code=0, message="Request cancelled", data=None),
        )

    try:
        RequestResponder.respond = _respond  # type: ignore[method-assign]
        RequestResponder.cancel = _cancel  # type: ignore[method-assign]
        RequestResponder._ducky_idempotent_respond = True  # type: ignore[attr-defined]
    except Exception:
        pass


def run_bridge() -> None:
    """Stdio MCP server for IDE-spawned MCP (``py -m frontend bridge``).

    Critical path must reach ``mcp.run()`` in under a second. Loading 27 Store
    plugins + ship_newest + listener describe used to block ~20–30s before any
    tool answered — Cursor cancelled in-flight calls (``Interrupted: Cancelled``).
    Core ``backend.tools`` (workspace_*, etc.) register at import; plugins and
    dynamic listener tools join in a background thread.
    """
    _ensure_repo_on_path()
    # Plugin register() skips IDE mcp.json rewrites in this mode (reconnect loop).
    from backend.process_role import set_role

    set_role("tool_server")  # also sets UEFN_DUCKY_MCP_BRIDGE=1

    if "--adapter" in sys.argv[2:]:
        # Shared MCP (flag-on installs): stdlib relay to the one daemon. Runs before
        # any FastMCP import so this process stays ~10 MB. No daemon → dedicated below.
        from frontend import __version__
        from frontend.shared_mcp_adapter import run as run_adapter

        os.environ["UEFN_DUCKY_APP_VERSION"] = str(__version__)

        sys.argv = [a for a in sys.argv if a != "--adapter"]
        if run_adapter(sys.argv[2:]):
            return

    _patch_mcp_request_responder_idempotent()

    from backend import bridge
    from backend.server import mcp

    import backend.tools  # noqa: F401 — core MCP tools before plugins

    try:
        from frontend.ui_web.workspace_bootstrap import install as install_workspace_adapters

        install_workspace_adapters()  # file history + follow-code for writes made from here
    except Exception:
        pass

    args = sys.argv[2:] if len(sys.argv) > 2 else []
    run_id_arg = ""
    shared_daemon = False
    for i, arg in enumerate(args):
        if arg == "--port" and i + 1 < len(args):
            bridge.set_port_override(int(args[i + 1]))
        elif arg == "--ducky-run-id" and i + 1 < len(args):
            run_id_arg = str(args[i + 1] or "").strip()
        elif arg == "--shared-daemon":
            shared_daemon = True
    # Dedicated stdio only: process env is that client's identity. The shared
    # daemon binds RunContext per connection instead.
    if run_id_arg and not shared_daemon:
        from backend.workspace.identity import ENV_RUN_ID

        os.environ[ENV_RUN_ID] = run_id_arg

    def _bridge_warmup() -> None:
        try:
            from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded

            ensure_plugins_loaded()
        except Exception:
            pass
        try:
            # Drop early tools/list cache so IDE clients see Discord/etc.
            from backend.bridge.plugin_gate import clear_mcp_tool_cache

            clear_mcp_tool_cache(mcp)
        except Exception:
            pass
        try:
            from frontend.ship_newest import ship_newest_everywhere

            # apply_ides=False: rewriting Cursor mcp.json from the bridge process
            # kills this stdio session mid-handshake.
            ship_newest_everywhere(
                apply_ides=False,
                force_skills=False,
                skip_if_recently_shipped=True,
            )
        except Exception:
            pass
        try:
            from frontend.appdata_maintenance import start_appdata_maintenance_async

            start_appdata_maintenance_async(count_boot=False)  # the panel counts the boot
        except Exception:
            pass
        try:
            from backend.bridge.dynamic_tools import register_dynamic_listener_tools

            register_dynamic_listener_tools()
        except Exception:
            pass
        try:
            from backend.mcp_plugins.bridge_proxy import (
                schedule_nested_proxy_retries,
                sync_nested_mcp_proxies,
            )

            sync_nested_mcp_proxies()
            schedule_nested_proxy_retries()
        except Exception:
            pass

    import threading

    try:
        from backend.bridge.plugin_gate import install_bridge_plugin_gate

        # Keep mcp.run() instant; wait happens inside tools/list + tools/call.
        install_bridge_plugin_gate(mcp)
    except Exception:
        pass

    try:
        # On Windows numpy's first import hangs for good while another thread is blocked
        # reading stdin (OpenBLAS's DLL init waits on the C runtime lock that read holds),
        # and the stdio server always has one: search would freeze the bridge. Load it now.
        import numpy  # noqa: F401
    except ImportError:
        pass
    threading.Thread(target=_bridge_warmup, daemon=True, name="bridge-warmup").start()
    try:
        if shared_daemon:
            from backend.bridge.shared_mcp import serve_daemon

            serve_daemon(mcp)
            # Idle exit must be prompt: warmup/plugin threads may be non-daemon.
            from backend.mcp_plugins.client_pool import shutdown_plugin_pool

            shutdown_plugin_pool()
            os._exit(0)
        mcp.run()
    except KeyboardInterrupt:
        raise
    except BaseException as exc:
        if _is_stdio_disconnect(exc):
            return
        raise
    finally:
        from backend.mcp_plugins.client_pool import shutdown_plugin_pool

        shutdown_plugin_pool()


def _sweep_stale_extracts() -> None:
    """Reclaim extraction dirs from killed runs (one-file EXE only).

    An IDE shuts the MCP bridge down by killing it, so its ~120 MB extraction
    directory is never cleaned up and %TEMP% grows without bound. Runs on a
    daemon thread and never blocks startup.
    """
    if not getattr(sys, "frozen", False):
        return
    try:
        _ensure_repo_on_path()
        from frontend.temp_cleanup import start_background_sweep

        start_background_sweep()
    except Exception:
        pass


def is_bridge_exe() -> bool:
    """True when running as the bridge binary rather than the app binary.

    Both EXEs in the one-dir bundle share this entry point; the IDE-facing one
    is named ``…-Bridge.exe`` purely so Windows shows it under its own
    FileDescription. Honouring the name means launching it never opens a panel,
    whatever argv says.
    """
    try:
        return Path(sys.executable).stem.lower().endswith("-bridge")
    except Exception:
        return False


def _hand_off_to_newest(*, bridge: bool) -> None:
    """Start the newest version Ducky downloaded by itself instead of this EXE (see
    ``frontend.app_versions``). Returns when this EXE is the newest; never blocks a start."""
    try:
        _ensure_repo_on_path()
        from frontend import __version__
        from frontend.app_versions import hand_off

        hand_off(str(__version__), bridge=bridge)
    except SystemExit:
        raise
    except Exception:
        pass


def _host_started_fine() -> None:
    """1.2.431 and older have no agent-host branch: their hosts hop here through the GUI
    hand-off, which counts a start that never reaches the panel. Two chats and this
    version was marked bad ('isn't ready'), so the update never applied. A host that got
    this far started fine: clear the count. Only that: mark_ready here ran the root
    launcher refresh in every host at once (and an older version's host repointed
    current.json and the root launcher back to itself)."""
    try:
        from frontend import __version__
        from frontend.app_versions import clear_starts

        clear_starts(str(__version__))
    except Exception:
        pass


# `Ducky-Backend` starts its plugin host as `UEFN-Ducky.exe --plugin-host [--only|--skip ids]`.
PLUGIN_HOST_ARG = "--plugin-host"


def python_style_call(argv: list[str]) -> bool:
    """``-m pytest``, ``-c code``, ``-I``: the EXE was called as if it were python.exe."""
    first = argv[1] if len(argv) > 1 else ""
    return first.startswith("-") and not first.startswith("--") and len(first) > 1


def _hidden_by_hand_off(argv: list[str] | None = None) -> bool:
    """A sign-in start that an older version handed to this one. Its hand-off took
    ``--background`` out of argv but kept ``UEFN_DUCKY_START_HIDDEN=1`` in the environment it
    passed on, along with ``UEFN_DUCKY_LAUNCHER_EXE``. A version switch (``--after-update``)
    brings its own window state, so it never counts."""
    from frontend.app_versions import AFTER_UPDATE_ARG, LAUNCHER_ENV, START_HIDDEN_ENV

    args = sys.argv if argv is None else argv
    return (
        os.environ.get(START_HIDDEN_ENV) == "1"
        and bool((os.environ.get(LAUNCHER_ENV) or "").strip())
        and AFTER_UPDATE_ARG not in args[1:]
    )


def _check_install() -> None:
    """What changed in the install folder while Ducky was off; a broken root launcher back."""
    try:
        from frontend import install_health

        install_health.check_at_start()
    except Exception:
        pass


def _drop_stale_launcher_mark(argv: list[str] | None = None) -> bool:
    """Only ``--backend`` is the native launcher's child. A window start that still carries
    the launcher's marks inherited them: 1.2.494 and 1.2.495 pass their whole environment to
    the version they switch to, and that version then skipped its own launcher and ran the
    slow Python window (seen on 1.2.495, Nov 11 2026). Dropped here, so a version switched
    to by one of those still starts its launcher. True when something was dropped."""
    from frontend.app_versions import drop_inherited_launcher_marks

    return drop_inherited_launcher_marks(argv)


def _wait_for_previous_version() -> None:
    """``--after-update <pid>``: the version that switched to this one is still closing."""
    if "--after-update" not in sys.argv:
        return
    i = sys.argv.index("--after-update")
    pid_text = sys.argv[i + 1] if i + 1 < len(sys.argv) else ""
    del sys.argv[i : i + 2]
    try:
        from frontend.app_versions import wait_for_exit

        wait_for_exit(int(pid_text))
    except (ValueError, Exception):
        pass


def main() -> None:
    if len(sys.argv) == 3 and sys.argv[1] == "--verify-panel":
        _ensure_repo_on_path()
        from frontend.ui_web.panel_assets import check_installed_panel

        raise SystemExit(check_installed_panel(sys.argv[2]))
    if len(sys.argv) == 3 and sys.argv[1] == "--panel-recovery-smoke":
        _ensure_repo_on_path()
        from frontend.runtime_smoke import check_panel_recovery

        raise SystemExit(check_panel_recovery(sys.argv[2]))
    if len(sys.argv) == 3 and sys.argv[1] == "--browser-relock":
        _ensure_repo_on_path()
        from frontend.ui_web.browser_vault import relock_after

        raise SystemExit(relock_after(int(sys.argv[2])))
    if len(sys.argv) == 3 and sys.argv[1] == "--runtime-smoke":
        _ensure_repo_on_path()
        from frontend.runtime_smoke import run as run_runtime_smoke

        raise SystemExit(run_runtime_smoke(sys.argv[2]))
    if len(sys.argv) == 3 and sys.argv[1] == "--update-probe":
        # The update check and Restart are Ducky-Backend's (older releases kept the probe here).
        _ensure_repo_on_path()
        import subprocess

        from backend.store.db import rust_migrator

        backend = rust_migrator()
        if backend is None:
            sys.stderr.write("update-probe: Ducky-Backend is not beside this app\n")
            raise SystemExit(1)
        raise SystemExit(subprocess.call([str(backend), "--update-probe", sys.argv[2]]))
    if len(sys.argv) == 3 and sys.argv[1] in ("--tcc-probe", "--base-url-probe"):
        _ensure_repo_on_path()
        from frontend import ci_probe

        probe = {"--tcc-probe": ci_probe.tcc, "--base-url-probe": ci_probe.base_url}
        raise SystemExit(probe[sys.argv[1]](sys.argv[2]))
    if len(sys.argv) == 3 and sys.argv[1] == "--remote-uefn-probe":
        _ensure_repo_on_path()
        from frontend import ci_probe

        raise SystemExit(ci_probe.remote_uefn(sys.argv[2]))
    if python_style_call(sys.argv):
        # Code that took sys.executable for Python ("UEFN-Ducky.exe -m pytest") booted a whole
        # second Ducky: its logo splash, a hand-off to the open window exiting 0 (read as passed).
        # Ducky's own options all start with "--" (multiprocessing's children divert earlier).
        try:
            sys.stderr.write(f"UEFN-Ducky.exe is not a Python interpreter: {' '.join(sys.argv[1:3])}\n")
        except Exception:
            pass
        raise SystemExit(2)
    # Before ANY subprocess can be spawned —
    # panel and bridge modes both fork children.
    scrub_pyinstaller_boot_env()
    _ensure_repo_on_path()
    # Windows certificate store for SSL (frontend/ssl_boot.py). The window launch does the
    # ~0.1 s import on a thread while it looks for a running Ducky; _run_panel waits for it
    # before the panel API loads. Every other mode (agent host, bridge, db) does it now.
    from frontend import ssl_boot

    gui_launch = not (
        is_bridge_exe() or (len(sys.argv) > 1 and sys.argv[1] in ("agent-host", "bridge", "db", PLUGIN_HOST_ARG))
    )
    if gui_launch:
        ssl_boot.inject_in_background()
    else:
        ssl_boot.inject_now()
    # Same idea for the route: the PC's proxy auto-config and a fast IPv4 fallback, as in Edge.
    # Kept synchronous: the hand-off to a running Ducky is a loopback urllib call.
    try:
        from frontend import net_access

        net_access.install()
    except Exception:
        pass
    if len(sys.argv) > 1 and sys.argv[1] == "agent-host":
        # The supervisor's child (frozen: this EXE). Falling through to the GUI booted a whole
        # second app on every agent turn: hand-off to the open window, no host.
        _ensure_repo_on_path()
        _host_started_fine()
        from frontend.agent_host.main import main as agent_host_main

        raise SystemExit(agent_host_main(sys.argv[2:]))
    if len(sys.argv) > 1 and sys.argv[1] == PLUGIN_HOST_ARG:
        # The Rust backend's plugin host (plugins/sidecar.rs; frozen: this EXE). stdin and
        # stdout are its JSON lines: no window, hand-off or second app.
        _ensure_repo_on_path()
        from backend.uefn_plugins.plugin_host.sidecar import main as plugin_host_main

        raise SystemExit(plugin_host_main(sys.argv[1:]))
    _sweep_stale_extracts()
    if is_bridge_exe() or (len(sys.argv) > 1 and sys.argv[1] == "bridge"):
        _check_install()
        _hand_off_to_newest(bridge=True)
        run_bridge()
    elif len(sys.argv) > 1 and sys.argv[1] == "db":
        # ADR 0003: `UEFN-Ducky.exe db check|vacuum|snapshot|stats|export <table>` for support.
        _ensure_repo_on_path()
        from frontend.store_cli import main as store_main

        raise SystemExit(store_main(sys.argv[1:]))
    else:
        # Remote Deploy needs HTTP bundle on listener_port+1000. The IDE bridge also starts this,
        # but users who only open the panel EXE must still serve the zip so UEFN can fetch it.
        # Ship/skills/IDE sync runs async inside _run_panel so the window paints immediately.
        import time as _time

        # Wall clock from process entry — webview_app boot traces use this for total_ms.
        os.environ["UEFN_DUCKY_BOOT_T0"] = str(_time.perf_counter())
        _ensure_repo_on_path()
        # Windows sign-in start (frontend/autostart.py): open hidden in the tray.
        # Taken out of argv so it is never read as a file to open.
        from frontend.autostart import START_HIDDEN_ENV, take_background_flag

        start_hidden = take_background_flag(sys.argv) or _hidden_by_hand_off()
        if start_hidden:
            os.environ[START_HIDDEN_ENV] = "1"
        else:
            os.environ.pop(START_HIDDEN_ENV, None)
        # Before panel_httpd reads the port: WinError 10013 (a Windows-reserved port) used to stop startup.
        try:
            from frontend.settings import pick_panel_port

            pick_panel_port()
        except Exception:
            pass
        _wait_for_previous_version()
        _check_install()
        _drop_stale_launcher_mark()
        _hand_off_to_newest(bridge=False)
        # Every window launch: Ducky-Launcher.exe draws the window and this process exits.
        # No launcher, no WebView2 or any launcher failure runs the Python window below.
        try:
            from frontend.native_switch import maybe_start_native

            native = maybe_start_native(sys.argv, start_hidden=start_hidden)
        except Exception:
            native = False
        if native:
            raise SystemExit(0)
        # Ducky-Launcher.exe's backend (--backend): the launcher draws the window and waits for
        # this process's hello, as python -m frontend's backend start (__main__.py). Nothing
        # here may wait for the person before hello: 20 s silent and the launcher ends it.
        from frontend.app_versions import backend_mode

        backend = backend_mode()
        # Before the crash recorder starts, so a Cancel here never reads as a crash next time.
        if not backend:
            try:
                from frontend.low_memory import check_at_launch

                if not check_at_launch():
                    raise SystemExit(0)
            except SystemExit:
                raise
            except Exception:
                pass
        # Before anything that could crash: send the last launch's crash report, if any,
        # and start recording this one. The backend asks after its hello (headless.py).
        try:
            from frontend import __version__ as _version
            from frontend import boot_report

            boot_report.begin(str(_version), ask=not backend)
        except Exception:
            pass
        from frontend.ui_web.run import run

        try:
            run()
        except (KeyboardInterrupt, SystemExit):
            # SystemExit(0) is the normal second-launch handoff path
            # (webview_app raises it after forwarding Open-with / deep links).
            raise
        except BaseException as exc:
            # A version Ducky downloaded that can't start: go back to the one before it.
            try:
                from frontend import __version__ as _failed_version
                from frontend.app_versions import fall_back_after_failed_start

                if fall_back_after_failed_start(str(_failed_version), f"{type(exc).__name__}: {exc}"):
                    os._exit(1)
            except Exception:
                pass
            from frontend.ui_web.shutdown import fatal_error_and_exit

            fatal_error_and_exit(exc)


if __name__ == "__main__":
    # Frozen worker processes must divert before main() starts the UI/bridge or
    # scrubs PyInstaller's child-process environment.
    import multiprocessing

    multiprocessing.freeze_support()
    main()

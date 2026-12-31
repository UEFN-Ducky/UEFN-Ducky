"""``UEFN-Ducky.exe``: the plugin host (``--plugin-host``) and its ``--runtime-smoke``. A plain
start opens ``Ducky-Launcher``; ``bridge`` and the installer probes hand over to ``Ducky-Backend``.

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


# The Python app's folder under an install whose launcher took the name UEFN-Ducky.exe.
HOST_DIR = "host"


def app_dir(exe: str | None = None) -> Path:
    """The install folder: this EXE's own, or its parent's when this EXE is the Python app in
    ``host/`` (the launcher, Ducky-Backend and Ducky-Launcher.exe sit one folder up)."""
    here = Path(exe or sys.executable).parent
    return here.parent if here.name.lower() == HOST_DIR else here


def _backend_exe() -> Path:
    """``Ducky-Backend`` in the install folder (``DUCKY_BACKEND_EXE`` pins it in a dev run)."""
    pinned = os.environ.get("DUCKY_BACKEND_EXE", "").strip()
    if pinned:
        return Path(pinned)
    suffix = ".exe" if os.name == "nt" else ""
    return app_dir() / f"Ducky-Backend{suffix}"


def bridge_env(args: list[str]) -> dict[str, str]:
    """The old bridge's flags as ``Ducky-Backend mcp`` reads them: env, not argv."""
    env = dict(os.environ)
    for i, arg in enumerate(args[:-1]):
        if arg == "--port":
            env["UEFN_DUCKY_PORT"] = args[i + 1]
        elif arg == "--ducky-run-id":
            env["DUCKY_RUN_ID"] = args[i + 1]
    return env


def run_bridge() -> int:
    """``UEFN-Ducky.exe bridge [--port N] [--ducky-run-id R]``: IDE configs written before
    Ducky-Backend served MCP. Ducky-Backend repoints them at start (``repoint_ides``); until
    then this hands the stdio session to ``Ducky-Backend mcp`` unchanged."""
    import subprocess

    backend = _backend_exe()
    if not backend.is_file():
        sys.stderr.write(f"bridge: {backend.name} is missing beside this app\n")
        return 1
    return subprocess.call([str(backend), "mcp"], env=bridge_env(sys.argv[2:]))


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
# `UEFN-Ducky.exe <probe> <out.json>` runs `Ducky-Backend <probe> <out.json>`.
BACKEND_PROBES = ("--verify-panel", "--update-probe")


def python_style_call(argv: list[str]) -> bool:
    """``-m pytest``, ``-c code``, ``-I``: the EXE was called as if it were python.exe."""
    first = argv[1] if len(argv) > 1 else ""
    return first.startswith("-") and not first.startswith("--") and len(first) > 1


def _check_install() -> None:
    """What changed in the install folder while Ducky was off; a broken root launcher back."""
    try:
        from frontend import install_health

        install_health.check_at_start()
    except Exception:
        pass


def system_library_env(env: dict[str, str]) -> dict[str, str]:
    """``env`` without this bundle's own libraries: the launcher uses the system's GTK and WebKit,
    which don't load beside the libraries PyInstaller packs."""
    env.pop("LD_LIBRARY_PATH", None)
    original = env.pop("LD_LIBRARY_PATH_ORIG", "")
    if original:
        env["LD_LIBRARY_PATH"] = original
    return env


def _start_launcher() -> int:
    """A window start (a shortcut or an older version's hand-off naming this EXE): the window
    is Ducky-Launcher.exe's now, so start the one beside this EXE with the same argv."""
    import subprocess

    from frontend.frozen_process import LAUNCHER_EXE

    launcher = app_dir() / LAUNCHER_EXE
    if not launcher.is_file():
        sys.stderr.write(f"{Path(sys.executable).name} opens no window: {LAUNCHER_EXE} is missing beside it\n")
        return 2
    if sys.platform != "win32":
        # Become the launcher: an AppImage unmounts itself when its first process ends, and the
        # files under a launcher started beside it would be gone.
        os.execve(str(launcher), [str(launcher), *sys.argv[1:]], system_library_env(dict(os.environ)))
    subprocess.Popen([str(launcher), *sys.argv[1:]], close_fds=True)
    return 0


def _wait_for_previous_version() -> None:
    """``--after-update <pid>``: the version that switched to this one is still closing. Wait
    for it here, or Ducky-Launcher.exe hands its start to that closing Ducky and none is left."""
    if "--after-update" not in sys.argv:
        return
    i = sys.argv.index("--after-update")
    try:
        from frontend.app_versions import wait_for_exit

        wait_for_exit(int(sys.argv[i + 1]))
    except Exception:
        pass


def main() -> None:
    if len(sys.argv) == 3 and sys.argv[1] in BACKEND_PROBES:
        # The installer's panel gate and the update probe are Ducky-Backend's; installers and
        # CI that still name this EXE get the same answer.
        import subprocess

        backend = _backend_exe()
        if not backend.is_file():
            sys.stderr.write(f"{sys.argv[1]}: {backend.name} is not beside this app\n")
            raise SystemExit(1)
        raise SystemExit(subprocess.call([str(backend), sys.argv[1], sys.argv[2]]))
    if sys.argv[1:] == ["--runtime-smoke", "--mem-report"]:
        _ensure_repo_on_path()
        from backend.uefn_plugins.plugin_host.mem_report import run as run_mem_report

        raise SystemExit(run_mem_report())
    if len(sys.argv) == 3 and sys.argv[1] == "--runtime-smoke":
        _ensure_repo_on_path()
        from frontend.runtime_smoke import run as run_runtime_smoke

        raise SystemExit(run_runtime_smoke(sys.argv[2]))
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
    # Windows certificate store for SSL (frontend/ssl_boot.py).
    from frontend import ssl_boot

    ssl_boot.inject_now()
    # Same idea for the route: the PC's proxy auto-config and a fast IPv4 fallback, as in Edge.
    # Kept synchronous: the hand-off to a running Ducky is a loopback urllib call.
    try:
        from frontend import net_access

        net_access.install()
    except Exception:
        pass
    if len(sys.argv) > 1 and sys.argv[1] == PLUGIN_HOST_ARG:
        # The Rust backend's plugin host (plugins/sidecar.rs; frozen: this EXE). stdin and
        # stdout are its JSON lines: no window, hand-off or second app.
        _ensure_repo_on_path()
        from backend.uefn_plugins.plugin_host.sidecar import main as plugin_host_main

        raise SystemExit(plugin_host_main(sys.argv[1:]))
    if len(sys.argv) > 1 and sys.argv[1] == "bridge":
        _check_install()
        _hand_off_to_newest(bridge=True)
        raise SystemExit(run_bridge())
    _wait_for_previous_version()
    raise SystemExit(_start_launcher())


if __name__ == "__main__":
    # Frozen worker processes must divert before main() starts the UI/bridge or
    # scrubs PyInstaller's child-process environment.
    import multiprocessing

    multiprocessing.freeze_support()
    main()

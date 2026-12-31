"""Files the person opened from outside a project, and how Python opens links and files."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import threading
import urllib.request
from pathlib import Path

_outside_lock = threading.Lock()

# Files the person opened from outside every project (Open with, a second launch, a drop on
# the editor): the only ext: paths a panel call reads or saves (files/paths.rs allow_outside).
# ponytail: kept in memory only; Rust also keeps it in opened-outside.json for restored tabs.
_opened_outside: set[str] = set()
OUTSIDE_NOT_OPENED = ("Only a file you opened in Ducky (Open with, or dropped on the editor) "
                      "can be read from outside the project")


def _outside_key(path: str | Path) -> str:
    try:
        resolved = Path(path).resolve()
    except (OSError, RuntimeError, ValueError):
        resolved = Path(path)
    # Case folds only where the file system does (Windows): on Linux `opened.txt` is another file.
    return os.path.normcase(str(resolved)).replace("\\", "/")


def allow_outside(paths: list[str]) -> None:
    """The person opened ``paths`` in Ducky: their ext: paths resolve from now on."""
    with _outside_lock:
        _opened_outside.update(_outside_key(p.strip()) for p in paths if (p or "").strip())


def outside_allowed(path: str | Path) -> bool:
    with _outside_lock:
        return _outside_key(path) in _opened_outside


def require_opened(target: Path, encoded: str) -> Path:
    """``target`` when the person opened it, so a phone or the website can't name
    ``~/.ssh/id_rsa`` and read it; else the error Rust's panel gives."""
    if not outside_allowed(target):
        raise ValueError(f"{OUTSIDE_NOT_OPENED}: {encoded!r}")
    return target


def dispatch_open_files(paths: list[str]) -> bool:
    """Show files in the running Ducky's editor (a plugin opens one it wrote). Its server keeps
    them for the page and raises the window. False when no Ducky took them."""
    from backend.uefn_plugins.plugin_host import events, rust

    cleaned = [(p or "").strip() for p in paths if (p or "").strip()]
    if not cleaned or not rust.origin():
        return False
    allow_outside(cleaned)
    request = urllib.request.Request(
        f"{rust.origin()}/__panel_open_files", data=json.dumps({"paths": cleaned}).encode("utf-8"), method="POST",
        headers={"Content-Type": "application/json", **events.local_secret_headers()},
    )
    try:
        with urllib.request.urlopen(request, timeout=5.0):
            return True
    except OSError:
        return False


# --- Linux desktop: D-Bus and xdg-open ------------------------------------------


def _clean_env() -> dict[str, str]:
    """The AppImage's own library paths would load into xdg-open's programs and break them."""
    env = dict(os.environ)
    if env.get("APPIMAGE"):
        for key in ("LD_LIBRARY_PATH", "PYTHONHOME", "PYTHONPATH", "GDK_PIXBUF_MODULE_FILE"):
            env.pop(key, None)
    return env


def gdbus_call(dest: str, path: str, method: str, *args: str, timeout_s: float = 5.0) -> str | None:
    """One session-bus call through glib's ``gdbus`` (on every GTK/KDE desktop). ``args`` are
    GVariant text. Returns gdbus's printed reply, None when it failed or gdbus is missing."""
    exe = shutil.which("gdbus")
    if not exe:
        return None
    try:
        out = subprocess.run(
            [exe, "call", "--session", "--dest", dest, "--object-path", path, "--method", method, *args],
            capture_output=True, text=True, errors="replace", timeout=timeout_s, env=_clean_env(),
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return out.stdout.strip() if out.returncode == 0 else None


def gdbus_monitor(dest: str, path: str = ""):
    """Signals from ``dest`` as gdbus prints them (``/obj: iface.Signal (args)``), one per line
    on the process's ``stdout``. The running process, or None. Start it before the call whose
    answer it waits for; ``terminate()`` it when done."""
    exe = shutil.which("gdbus")
    if not exe:
        return None
    cmd = [exe, "monitor", "--session", "--dest", dest] + (["--object-path", path] if path else [])
    try:
        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
                                errors="replace", env=_clean_env())
    except OSError:
        return None
    return proc


def gv_str(text: str) -> str:
    """A GVariant string literal."""
    return "'" + str(text).replace("\\", "\\\\").replace("'", "\\'") + "'"


def xdg_open(target: str) -> bool:
    """``xdg-open`` a file, folder or URL, detached (it can block until the program exits)."""
    exe = shutil.which("xdg-open")
    if not exe:
        return False
    try:
        subprocess.Popen([exe, target], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                         stderr=subprocess.DEVNULL, start_new_session=True, env=_clean_env())
        return True
    except OSError:
        return False


def mac_open(*args: str) -> bool:
    """macOS ``open`` (LaunchServices): a file, folder or URL; ``-R`` reveals in Finder."""
    try:
        subprocess.Popen(["open", *args], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                         stderr=subprocess.DEVNULL, start_new_session=True)
        return True
    except OSError:
        return False


def open_url(url: str) -> bool:
    """Open a link in the default browser."""
    if sys.platform == "win32":
        import webbrowser

        return bool(webbrowser.open(url))
    if sys.platform == "darwin":
        return mac_open(url)
    return xdg_open(url)


def panel_process_alive(pid: int) -> bool:
    """True when ``pid`` still refers to a running process (Windows)."""
    if pid <= 0:
        return False
    if sys.platform != "win32":
        try:
            os_kill = getattr(__import__("os"), "kill")
            os_kill(pid, 0)
            return True
        except OSError:
            return False
    import ctypes
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32")
    kernel32.OpenProcess.restype = wintypes.HANDLE
    kernel32.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
    kernel32.GetExitCodeProcess.argtypes = (wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD))
    kernel32.CloseHandle.argtypes = (wintypes.HANDLE,)
    handle = kernel32.OpenProcess(0x1000, False, int(pid))  # PROCESS_QUERY_LIMITED_INFORMATION
    if not handle:
        return False
    try:
        # An exited process still opens while anything holds a handle to it: a force-closed
        # Ducky stayed "alive" and the next launch waited 45 s to hand off to it (Oct 22, 23).
        code = wintypes.DWORD()
        return bool(kernel32.GetExitCodeProcess(handle, ctypes.byref(code))) and code.value == 259  # STILL_ACTIVE
    finally:
        kernel32.CloseHandle(handle)

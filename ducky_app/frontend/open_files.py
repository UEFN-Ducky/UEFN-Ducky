"""Files the person opened from outside a project, and how Python shows a file in the editor."""

from __future__ import annotations

import json
import os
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

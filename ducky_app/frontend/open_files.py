"""Open-with / CLI file paths — show any file in the panel editor like VS Code.

Windows Explorer "Open with", dragging onto the EXE, and ``UEFN-Ducky.exe path``
all arrive as argv paths. A second launch hands off to the running panel over
loopback HTTP instead of starting another window.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from collections.abc import Callable
from pathlib import Path

# Flags that take a following value — skip both when scanning argv for paths.
_VALUE_FLAGS = frozenset({"--port"})

# Browser → app deep links (e.g. the DuckyOS website Store's "Install in app").
DEEP_LINK_PREFIX = "uefn-ducky://"

_pending_lock = threading.Lock()
_pending_paths: list[str] = []
_pending_links: list[str] = []
_open_handler: Callable[[list[str]], None] | None = None
_link_handler: Callable[[list[str]], None] | None = None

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
    with _pending_lock:
        _opened_outside.update(_outside_key(p.strip()) for p in paths if (p or "").strip())


def outside_allowed(path: str | Path) -> bool:
    with _pending_lock:
        return _outside_key(path) in _opened_outside


def require_opened(target: Path, encoded: str) -> Path:
    """``target`` when the person opened it, so a phone or the website can't name
    ``~/.ssh/id_rsa`` and read it; else the error Rust's panel gives."""
    if not outside_allowed(target):
        raise ValueError(f"{OUTSIDE_NOT_OPENED}: {encoded!r}")
    return target


def cli_open_paths(argv: list[str] | None = None) -> list[str]:
    """Absolute paths of existing files passed on the command line (not flags / bridge)."""
    args = list(sys.argv if argv is None else argv)
    if len(args) <= 1:
        return []
    # ``bridge`` is the MCP stdio entry — never treat its args as editor paths.
    if args[1] == "bridge":
        return []
    out: list[str] = []
    skip_next = False
    for arg in args[1:]:
        if skip_next:
            skip_next = False
            continue
        if arg in _VALUE_FLAGS:
            skip_next = True
            continue
        if arg.startswith("-"):
            continue
        try:
            path = Path(arg).expanduser().resolve()
        except (OSError, RuntimeError, ValueError):
            continue
        if path.is_file():
            out.append(str(path))
    return out


def cli_deep_links(argv: list[str] | None = None) -> list[str]:
    """``uefn-ducky://…`` URLs passed on the command line (browser protocol launch)."""
    args = list(sys.argv if argv is None else argv)
    if len(args) <= 1 or args[1] == "bridge":
        return []
    return [a.strip() for a in args[1:] if a.strip().lower().startswith(DEEP_LINK_PREFIX)]


def enqueue_deep_links(links: list[str]) -> None:
    """Queue deep links until React mounts (cold start) or a handler is ready."""
    if not links:
        return
    with _pending_lock:
        seen = set(_pending_links)
        for raw in links:
            link = (raw or "").strip()
            if not link or link in seen:
                continue
            _pending_links.append(link)
            seen.add(link)


def take_pending_deep_links() -> list[str]:
    with _pending_lock:
        out = list(_pending_links)
        _pending_links.clear()
        return out


def set_deep_link_handler(handler) -> None:
    """Panel process registers a callback: show window + fire ``ducky:deep-link``."""
    global _link_handler
    _link_handler = handler


def dispatch_deep_links(links: list[str]) -> bool:
    """Accept deep links in this panel process (live handler, else cold-start queue)."""
    cleaned = [(link or "").strip() for link in links if (link or "").strip()]
    if not cleaned:
        return False
    handler = _link_handler
    if handler is not None:
        try:
            handler(cleaned)
            return True
        except Exception:
            pass
    enqueue_deep_links(cleaned)
    return True


def enqueue_open_paths(paths: list[str]) -> None:
    """Queue absolute paths until React mounts (cold start) or a handler is ready."""
    if not paths:
        return
    allow_outside(paths)
    with _pending_lock:
        seen = set(_pending_paths)
        for raw in paths:
            p = (raw or "").strip()
            if not p or p in seen:
                continue
            _pending_paths.append(p)
            seen.add(p)


def take_pending_open_paths() -> list[str]:
    with _pending_lock:
        out = list(_pending_paths)
        _pending_paths.clear()
        return out


def set_open_files_handler(handler) -> None:
    """Panel process registers a callback: show window + fire ``ducky:external-files-open``."""
    global _open_handler
    _open_handler = handler


def panel_can_take_handoff() -> bool:
    """False while this panel is shutting down or has no window left.

    A second launch hands off to us and quits; if our window is already gone (a process
    stuck on its way out), that launch would open nothing. Refusing makes it close this
    process instead and start fresh.
    """
    try:
        from frontend.ui_web import shutdown

        if shutdown._exit_started:
            return False
    except Exception:
        pass
    try:
        from frontend.native_host import launcher_windows

        if launcher_windows.active():
            # --backend: the launcher owns the window, so webview.windows is always [];
            # checking it answered 503 "closing" to every second launch of a healthy Ducky.
            return True
    except Exception:
        pass
    try:
        import webview

        return bool(getattr(webview, "windows", None))
    except Exception:
        return True


def dispatch_open_files(paths: list[str]) -> bool:
    """Accept paths in this panel process.

    Prefer the live UI handler (second-instance handoff). If the UI is not ready
    yet, queue file paths for ``take_pending_open_paths``. Focus-only (no paths)
    requires a handler — returns False so the caller can retry.
    """
    cleaned = [(p or "").strip() for p in paths if (p or "").strip()]
    allow_outside(cleaned)
    handler = _open_handler
    if handler is not None:
        try:
            handler(cleaned)
            return True
        except Exception:
            pass
    if cleaned:
        enqueue_open_paths(cleaned)
        return True
    return False


def try_handoff_to_running(
    paths: list[str],
    *,
    links: list[str] | None = None,
    retries: int = 4,
    delay_s: float = 0.15,
    timeout_s: float = 0.35,
) -> bool:
    """POST paths/deep-links to a living panel's HTTP server. Empty payload still focuses.

    Keep retries/timeout short: a stale panel.pid after a force-kill/update otherwise
    burns ~20s of connect timeouts before cold start can proceed.
    """
    if sys.platform not in ("win32", "darwin") and not sys.platform.startswith("linux"):
        return False
    from backend.uefn_plugins.plugin_host.events import local_secret_headers
    from frontend.ui_web.panel_httpd import panel_ui_http_url

    url = f"{panel_ui_http_url().rstrip('/')}/__panel_open_files"
    body = json.dumps({"paths": list(paths), "links": list(links or [])}).encode("utf-8")

    for attempt in range(max(1, retries)):
        req = urllib.request.Request(
            url,
            data=body,
            method="POST",
            headers={"Content-Type": "application/json", **local_secret_headers()},
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout_s) as resp:
                if 200 <= getattr(resp, "status", 200) < 300:
                    return True
        except (urllib.error.URLError, TimeoutError, OSError):
            pass
        if attempt + 1 < retries:
            time.sleep(delay_s)
    return False


def register_windows_open_with(exe: Path | str | None = None) -> None:
    """HKCU Open-with registration so UEFN Ducky appears for *any* file type.

    Mirrors VS Code's ``Applications\\Code.exe`` pattern: shell\\open\\command plus
    SupportedTypes ``.*`` and ``*\\OpenWithList``. Safe to call on every launch: only the
    registered install's own copy writes it (``app_versions.own_install_exe``).
    """
    if sys.platform != "win32":
        return
    from frontend.app_versions import own_install_exe
    from frontend.frozen_process import is_uefn_ducky_executable

    exe = exe or own_install_exe()
    if exe is None:
        return
    try:
        target = Path(exe).resolve()
    except (OSError, RuntimeError):
        return
    if not target.is_file() or not is_uefn_ducky_executable(target):
        return

    import winreg

    from frontend.autostart import start_exe

    # The key keeps UEFN-Ducky.exe's name; only the command may start the launcher.
    exe_name = target.name
    command = f'"{start_exe(target)}" "%1"'
    app_key = rf"Software\Classes\Applications\{exe_name}"
    try:
        with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, app_key) as key:
            winreg.SetValueEx(key, "FriendlyAppName", 0, winreg.REG_SZ, "UEFN Ducky")
        with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, rf"{app_key}\DefaultIcon") as key:
            winreg.SetValueEx(key, "", 0, winreg.REG_SZ, str(target))
        with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, rf"{app_key}\SupportedTypes") as key:
            # ``.*`` = offer for every extension (same trick Code uses).
            winreg.SetValueEx(key, ".*", 0, winreg.REG_SZ, "")
        with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, rf"{app_key}\shell\open\command") as key:
            winreg.SetValueEx(key, "", 0, winreg.REG_SZ, command)
        # Populate the classic Open-with list for the "*" file class.
        with winreg.CreateKeyEx(
            winreg.HKEY_CURRENT_USER, rf"Software\Classes\*\OpenWithList\{exe_name}"
        ) as key:
            winreg.SetValueEx(key, "", 0, winreg.REG_SZ, "")
        # Context-menu "Open with UEFN Ducky" is installed by the Setup script
        # (release/installer/UEFN-Ducky.iss) — not rewritten here, so a portable
        # pytest/dev register can't point that verb at a throwaway path.
    except OSError:
        pass


def register_windows_url_protocol(exe: Path | str | None = None) -> None:
    """HKCU ``uefn-ducky://`` protocol so the website Store can open/install in the app.

    Safe to call on every launch, and written only by the registered install's own copy
    (mirrors :func:`register_windows_open_with`). Linux: :func:`register_linux_url_handler` instead.
    """
    if sys.platform != "win32":
        if sys.platform.startswith("linux"):
            register_linux_url_handler(exe)
        return
    from frontend.app_versions import own_install_exe
    from frontend.frozen_process import is_uefn_ducky_executable

    exe = exe or own_install_exe()
    if exe is None:
        return
    try:
        target = Path(exe).resolve()
    except (OSError, RuntimeError):
        return
    if not target.is_file() or not is_uefn_ducky_executable(target):
        return

    import winreg

    from frontend.autostart import start_exe

    command = f'"{start_exe(target)}" "%1"'
    proto_key = r"Software\Classes\uefn-ducky"
    try:
        with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, proto_key) as key:
            winreg.SetValueEx(key, "", 0, winreg.REG_SZ, "URL:UEFN Ducky")
            winreg.SetValueEx(key, "URL Protocol", 0, winreg.REG_SZ, "")
        with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, rf"{proto_key}\DefaultIcon") as key:
            winreg.SetValueEx(key, "", 0, winreg.REG_SZ, str(target))
        with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, rf"{proto_key}\shell\open\command") as key:
            winreg.SetValueEx(key, "", 0, winreg.REG_SZ, command)
    except OSError:
        pass


# --- Linux desktop: D-Bus, xdg-open, the menu entry -----------------------------

APP_ID = "uefn-ducky"
SCHEME_MIME = "x-scheme-handler/uefn-ducky"
# packaging/linux/uefn-ducky.desktop is this with exec="uefn-ducky" (test_open_files_linux checks).
DESKTOP_ENTRY = """[Desktop Entry]
Type=Application
Name=UEFN Ducky
GenericName=AI assistant for UEFN
Comment=AI agents, Verse and tools for Unreal Editor for Fortnite
Exec={exec} %U
Icon=uefn-ducky
Terminal=false
StartupNotify=true
StartupWMClass=uefn-ducky
Categories=Development;
MimeType=x-scheme-handler/uefn-ducky;
"""
PACKAGED_DESKTOP_FILES = ("/usr/share/applications/uefn-ducky.desktop",
                          "/usr/local/share/applications/uefn-ducky.desktop")


def desktop_exec_quote(arg: str) -> str:
    """One Exec= argument, quoted the way the Desktop Entry spec reads it."""
    if arg and not any(c in arg for c in ' \t\n"\'\\><~|&;$*?#()`'):
        return arg
    escaped = "".join("\\" + c if c in '"`$\\' else c for c in arg)
    return f'"{escaped}"'


def linux_app_exe() -> str | None:
    """What the menu, autostart and links start: the AppImage, else the installed binary.
    None from source or in a test copy (never point the desktop at a throwaway path)."""
    if os.environ.get("DUCKY_SANDBOX"):
        return None
    appimage = os.environ.get("APPIMAGE")
    if appimage and Path(appimage).is_file():
        return appimage
    try:
        from frontend.bundle_root import is_packaged_runtime

        if is_packaged_runtime() and Path(sys.executable).is_file():
            return sys.executable
    except Exception:
        pass
    return None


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


def open_path(path: str | Path) -> bool:
    """Open a file or folder in its default program."""
    if sys.platform == "win32":
        try:
            os.startfile(str(path))  # type: ignore[attr-defined]
            return True
        except OSError:
            return False
    if sys.platform == "darwin":
        return mac_open(str(path))
    return xdg_open(str(path))


def open_url(url: str) -> bool:
    """Open a link in the default browser."""
    if sys.platform == "win32":
        import webbrowser

        return bool(webbrowser.open(url))
    if sys.platform == "darwin":
        return mac_open(url)
    return xdg_open(url)


def show_in_folder(path: str | Path) -> bool:
    """Open the file's folder with the file selected. Linux: the file manager's own
    ``FileManager1.ShowItems`` (Nautilus, Dolphin, Nemo...), else just open the folder."""
    target = Path(path)
    if sys.platform == "win32":
        try:
            subprocess.Popen(["explorer.exe", f"/select,{target}"])
            return True
        except OSError:
            return False
    if sys.platform == "darwin":
        return mac_open("-R", str(target)) if target.exists() else mac_open(str(target.parent))
    if target.exists():
        uri = target.resolve().as_uri()
        if gdbus_call("org.freedesktop.FileManager1", "/org/freedesktop/FileManager1",
                      "org.freedesktop.FileManager1.ShowItems", f"[{gv_str(uri)}]", gv_str("")) is not None:
            return True
    folder = target if target.is_dir() else target.parent
    return xdg_open(str(folder))


def register_linux_url_handler(exe: Path | str | None = None) -> bool:
    """No package installed the menu entry (AppImage, tarball): write it to
    ``~/.local/share/applications`` and make it the ``uefn-ducky://`` handler. Every start
    rewrites it, so a moved AppImage heals. True when an entry is in place."""
    if any(Path(p).is_file() for p in PACKAGED_DESKTOP_FILES):
        return True
    target = str(exe) if exe else linux_app_exe()
    if not target:
        return False
    data = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local" / "share")
    entry = data / "applications" / f"{APP_ID}.desktop"
    text = DESKTOP_ENTRY.format(exec=desktop_exec_quote(target))
    try:
        if not entry.is_file() or entry.read_text(encoding="utf-8") != text:
            entry.parent.mkdir(parents=True, exist_ok=True)
            entry.write_text(text, encoding="utf-8")
    except OSError:
        return False
    mime = shutil.which("xdg-mime")
    if mime:
        try:
            subprocess.run([mime, "default", entry.name, SCHEME_MIME], capture_output=True,
                           timeout=10, env=_clean_env())
        except (OSError, subprocess.SubprocessError):
            pass
    return True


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


def read_living_panel_pid() -> int | None:
    """Return panel.pid when that process is still alive; else None."""
    from frontend.frozen_process import panel_pid_path

    path = panel_pid_path()
    if not path.is_file():
        return None
    try:
        pid = int(path.read_text(encoding="utf-8").strip())
    except (OSError, ValueError):
        return None
    if panel_process_alive(pid):
        return pid
    return None

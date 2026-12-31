"""Desktop windows for the UEFN tools: find UEFN's, start and close it, bring a window to the
front, click and type into it. The launcher streams windows to the phone itself."""

from __future__ import annotations

import json
import os
import shlex
import sys
from pathlib import Path
from typing import Any

_KEYEVENTF_KEYUP = 0x0002


def kind_for(title: str, exe: str = "") -> str:
    blob = f"{title} {exe}".lower().replace("\\", "/")
    base = blob.rsplit("/", 1)[-1]
    if "unrealeditorfortnite" in blob or "unreal editor for fortnite" in blob:
        return "uefn"
    if "blender" in base or "blender" in blob:
        return "blender"
    return "app"


def _view_rect(
    view_id: str,
    *,
    desktop: tuple[int, int, int, int],
    monitors: list[tuple[int, int, int, int]],
) -> tuple[int, int, int, int] | None:
    if view_id == "desktop":
        sl, st, sw, sh = desktop
        return sl, st, sl + sw, st + sh
    if view_id.startswith("monitor:"):
        try:
            i = int(view_id.split(":", 1)[1])
        except ValueError:
            return None
        if 0 <= i < len(monitors):
            left, top, w, h = monitors[i]
            return left, top, left + w, top + h
    return None


def _is_screen_view(view: object) -> bool:
    s = str(view or "").strip()
    return s == "desktop" or s.startswith("monitor:")


def _as_hwnd(view: object) -> int:
    s = str(view or "").strip()
    if s.isdigit() or (s.startswith("-") and s[1:].isdigit()):
        return int(s)
    return 0


_UEFN_EDITOR_EXE = "UnrealEditorFortnite.exe"
_UEFN_SHIPPING_EXE = "UnrealEditorFortnite-Win64-Shipping.exe"
_UEFN_REL_EXES = (
    Path("FortniteGame") / "Binaries" / "Win64" / _UEFN_SHIPPING_EXE,
    Path("Engine") / "Binaries" / "Win64" / _UEFN_EDITOR_EXE,
)
_UEFN_NOT_FOUND = (
    "Unreal Editor for Fortnite not found. Install UEFN from the Epic Games Launcher."
)


def uefnproject_path(root: str | os.PathLike[str] | None = None):
    """Resolve the current island's ``*.uefnproject`` (editor argv, not startfile)."""
    if root is None:
        from frontend.settings import PanelSettings

        raw = (PanelSettings.load().uefn_project_root or "").strip()
        if not raw:
            raise RuntimeError("No project selected")
        root = raw
    p = Path(root)
    if p.is_file() and p.suffix.lower() == ".uefnproject":
        return p
    if p.is_dir():
        matches = sorted(p.glob("*.uefnproject"))
        if matches:
            return matches[0]
    raise RuntimeError(f"No .uefnproject in {p}")


def kill_uefn_cmd() -> list[str]:
    return ["taskkill", "/IM", _UEFN_SHIPPING_EXE, "/IM", _UEFN_EDITOR_EXE, "/F"]


def launch_uefn_cmd(
    exe: object,
    project: object | None = None,
    extra: object = None,
) -> list[str]:
    """Open UEFN through the editor binary.

    A bare ``.uefnproject`` path is ignored (the hub still highlights the last
    island). ``-ValkyrieProject=<path>`` is the switch the shipping editor
    actually opens. Verified: hub selected ExampleProject1, this argv opened Tycoony.
    """
    cmd = [str(exe)]
    if extra:
        cmd.extend(str(a) for a in extra if str(a).strip())
    if project:
        cmd.append(f"-ValkyrieProject={project}")
    return cmd


def fortnite_roots_from_launcher_dat(raw: str) -> list[str]:
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        return []
    out: list[str] = []
    for item in data.get("InstallationList") or []:
        if not isinstance(item, dict):
            continue
        loc = str(item.get("InstallLocation") or "").strip()
        blob = f"{item.get('AppName', '')} {item.get('ArtifactId', '')} {loc}".lower()
        if loc and "fortnite" in blob:
            out.append(loc)
    return out


def fortnite_studio_launch_from_item(raw: str) -> tuple[str, list[str]] | None:
    """Parse one Epic ``.item``; Fortnite Studio only (never the game client)."""
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        return None
    if not isinstance(data, dict):
        return None
    app = str(data.get("AppName") or "")
    display = str(data.get("DisplayName") or "").lower()
    if app != "Fortnite_Studio" and "unreal editor for fortnite" not in display:
        return None
    loc = str(data.get("InstallLocation") or "").strip()
    rel = str(data.get("LaunchExecutable") or "").replace("/", os.sep).strip()
    if not loc or not rel:
        return None
    extra = [a for a in shlex.split(str(data.get("LaunchCommand") or ""), posix=False) if a]
    return str(Path(loc) / rel), extra


def _editor_on_root(root: Path) -> str | None:
    for rel in _UEFN_REL_EXES:
        cand = root / rel
        if cand.is_file():
            return str(cand)
    return None


def _programdata() -> Path:
    return Path(os.environ.get("PROGRAMDATA", r"C:\ProgramData"))


def uefn_editor_launch() -> tuple[str, list[str]]:
    """Studio shipping exe + Epic LaunchCommand args, then legacy editor exe."""
    manifests = _programdata() / "Epic" / "EpicGamesLauncher" / "Data" / "Manifests"
    if manifests.is_dir():
        for item in sorted(manifests.glob("*.item")):
            try:
                raw = item.read_text(encoding="utf-8")
            except OSError:
                continue
            parsed = fortnite_studio_launch_from_item(raw)
            if parsed and Path(parsed[0]).is_file():
                return parsed
    roots: list[str] = [
        str(Path(os.environ.get("PROGRAMFILES", r"C:\Program Files")) / "Epic Games" / "Fortnite")
    ]
    for dat in (
        _programdata() / "Epic" / "UnrealEngineLauncher" / "LauncherInstalled.dat",
        _programdata() / "Epic" / "EpicGamesLauncher" / "Data" / "LauncherInstalled.dat",
    ):
        try:
            raw = dat.read_text(encoding="utf-8")
        except OSError:
            continue
        roots.extend(fortnite_roots_from_launcher_dat(raw))
    seen: set[str] = set()
    for loc in roots:
        key = loc.lower()
        if key in seen:
            continue
        seen.add(key)
        found = _editor_on_root(Path(loc))
        if found:
            return found, []
    raise RuntimeError(_UEFN_NOT_FOUND)


def _kill_uefn_editor() -> bool:
    if sys.platform != "win32":
        return False
    import subprocess

    # taskkill returns non-zero when either image is missing, even if the one
    # that was running got killed. Trust the process check, not the exit code.
    was = _uefn_running()
    subprocess.run(
        kill_uefn_cmd(),
        capture_output=True,
        text=True, errors="replace",
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    if not was:
        return False
    return not _uefn_running()


def _start_uefn(exe: object, project: object | None = None, extra: object = None) -> None:
    import subprocess

    flags = int(getattr(subprocess, "DETACHED_PROCESS", 0)) | int(
        getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
    )
    subprocess.Popen(
        launch_uefn_cmd(exe, project, extra),
        cwd=str(Path(str(exe)).parent),
        close_fds=True,
        creationflags=flags,
    )


UEFN_ON_PC = "UEFN runs on Windows. Open your PC’s Ducky (Duckies → {pc}) and run it there."


def uefn_on_pc() -> dict[str, Any] | None:
    """None where UEFN can run here. On macOS: the answer that sends the job to the account's
    PC. ``open_remote`` lists its online Duckies for ``open_remote_ducky(key_id, name, chat_id)``."""
    if sys.platform != "darwin":
        return None
    pcs: list[dict[str, str]] = []
    try:
        from frontend.ducky_link import list_duckies

        pcs = [{"key_id": d["keyId"], "name": d["name"]} for d in list_duckies().get("devices") or []
               if d.get("live") and not d.get("mine") and d.get("keyId")]
    except Exception:
        pass  # signed out or offline: the message still says where to go
    pc = pcs[0]["name"] if len(pcs) == 1 else "your PC"
    return {"ok": False, "error": UEFN_ON_PC.format(pc=pc), "open_remote": pcs}


def launch_uefn_project(root: str | os.PathLike[str] | None = None) -> dict[str, Any]:
    if (away := uefn_on_pc()) is not None:
        return away
    exe, extra = uefn_editor_launch()
    path = uefnproject_path(root) if root else uefnproject_path()
    _start_uefn(exe, path, extra)
    return {"ok": True, "exe": exe, "path": str(path)}


_WM_CLOSE = 0x0010
_CLOSE_WAIT_S = 30.0
_READY_CAP_S = 300.0


def _request_uefn_close() -> int:
    """Post WM_CLOSE to UEFN's top-level windows. 0 when none are up."""
    if sys.platform != "win32":
        return 0
    try:
        from backend.tools.core.uefn_modal import _enum_uefn_windows
    except Exception:
        return 0
    wins = _enum_uefn_windows()
    mains = [w for w in wins if not w.get("owned")] or list(wins)
    if not mains:
        return 0
    import ctypes

    user32 = ctypes.windll.user32
    posted = 0
    for win in mains:
        if user32.PostMessageW(int(win["hwnd"]), _WM_CLOSE, 0, 0):
            posted += 1
    return posted


def _uefn_running() -> bool:
    if sys.platform != "win32":
        return False
    import subprocess

    flags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    for image in (_UEFN_SHIPPING_EXE, _UEFN_EDITOR_EXE):
        # /FO CSV — the default table truncates the image name, so the shipping
        # exe never matched and a live editor looked already closed.
        r = subprocess.run(
            ["tasklist", "/FI", f"IMAGENAME eq {image}", "/NH", "/FO", "CSV"],
            capture_output=True,
            text=True, errors="replace",
            creationflags=flags,
        )
        if image.lower() in (r.stdout or "").lower():
            return True
    return False


def _wait_uefn_exit(timeout: float) -> bool:
    import time

    try:
        from backend.tools.core.uefn_modal import auto_dismiss_save_modal
    except Exception:
        auto_dismiss_save_modal = None  # type: ignore[assignment]
    deadline = time.time() + max(0.0, float(timeout))
    while time.time() < deadline:
        if not _uefn_running():
            return True
        if auto_dismiss_save_modal is not None:
            try:
                auto_dismiss_save_modal()
            except Exception:
                pass
        time.sleep(0.4)
    return not _uefn_running()


def close_uefn(*, timeout: float = _CLOSE_WAIT_S) -> dict[str, Any]:
    """Ask UEFN to close, press Save if that modal appears, then taskkill.

    Graceful path is WM_CLOSE plus the existing save-modal press. ``taskkill /F``
    runs only when the process is still up after ``timeout`` seconds.
    """
    if (away := uefn_on_pc()) is not None:
        return away
    if _request_uefn_close() and _wait_uefn_exit(timeout):
        return {"ok": True, "graceful": True, "killed": False}
    return {"ok": True, "graceful": False, "killed": _kill_uefn_editor()}


def wait_uefn_ready(
    *,
    timeout: float = 180.0,
    root: str | os.PathLike[str] | None = None,
) -> dict[str, Any]:
    """Poll listener health until it is online and the open island matches."""
    import time

    if (away := uefn_on_pc()) is not None:
        return {**away, "seconds": 0.0, "project_name": "", "project_match": False}

    from backend.bridge.client import listener_get_health
    from backend.bridge.status import _project_from_health
    from frontend.settings import UEFN_LISTENER_PORT, PanelSettings

    cap = min(max(float(timeout or 0), 1.0), _READY_CAP_S)
    started = time.time()
    deadline = started + cap
    if root:
        try:
            selected = str(Path(uefnproject_path(root)).parent)
        except Exception as exc:
            # A bare name that is no folder used to be kept as the "root": it was then
            # classed as a folder project, the match check was skipped, and the call
            # reported ready for an island that was never checked.
            return {
                "ok": False,
                "error": f"Not a UEFN island: {exc}",
                "seconds": 0.0,
                "project_name": "",
                "project_match": False,
            }
    else:
        selected = (PanelSettings.load().uefn_project_root or "").strip()
    last_name = ""
    while time.time() < deadline:
        health = listener_get_health(int(UEFN_LISTENER_PORT), timeout=0.8)
        if isinstance(health, dict) and health.get("status") == "ok":
            _proj_dir, name, match = _project_from_health(
                health, selected_project_root=selected
            )
            last_name = name
            # Health says match=True before a project name exists. Require the name
            # when a project was requested, so "hub, no island" is not ready.
            if match and (name or not selected):
                return {
                    "ok": True,
                    "seconds": round(time.time() - started, 1),
                    "project_name": name,
                    "project_match": True,
                }
        time.sleep(2.0)
    error = "timed out waiting for UEFN"
    if last_name and selected:
        # Say which island the editor reports, and what the panel expected, so a
        # mismatch is visible instead of a bare timeout.
        try:
            from frontend.project_kind import island_mount_name

            expected = island_mount_name(selected) or Path(selected).name
        except Exception:
            expected = Path(selected).name
        error = (
            f"timed out waiting for UEFN: it reports island {last_name!r} open, but the "
            f"panel project {Path(selected).name} is mounted as {expected!r}"
        )
    return {
        "ok": False,
        "error": error,
        "seconds": round(time.time() - started, 1),
        "project_name": last_name,
        "project_match": False,
    }


def restart_uefn_project(
    root: str | os.PathLike[str] | None = None,
    *,
    wait: bool = False,
    timeout: float = 180.0,
) -> dict[str, Any]:
    if (away := uefn_on_pc()) is not None:
        return away
    closed = close_uefn()
    out = launch_uefn_project(root)
    out["killed"] = bool(closed.get("killed"))
    out["graceful"] = bool(closed.get("graceful"))
    if wait:
        ready = wait_uefn_ready(timeout=timeout, root=root)
        out["ready"] = ready
        if not ready.get("ok"):
            out["ok"] = False
            out["error"] = ready.get("error") or "UEFN did not come online"
    return out


def window_box(hwnd: object) -> dict[str, int]:
    """On-screen rect plus virtual/primary metrics for the WebRTC crop."""
    if sys.platform != "win32":
        return {}
    sl, st, sw, sh, pw, ph = _screen_metrics()
    extras = {
        "screen_left": sl,
        "screen_top": st,
        "screen_w": sw,
        "screen_h": sh,
        "primary_w": pw,
        "primary_h": ph,
    }
    vid = str(hwnd or "").strip()
    if _is_screen_view(vid):
        rect = _view_rect(vid, desktop=(sl, st, sw, sh), monitors=_monitors())
        if not rect:
            return {}
        left, top, right, bottom = rect
        return {"left": left, "top": top, "right": right, "bottom": bottom, **extras}
    hid = _as_hwnd(vid)
    if hid <= 0:
        return {}
    box = _window_box(hid)
    if not box:
        return {}
    left, top, right, bottom = box
    return {"left": left, "top": top, "right": right, "bottom": bottom, **extras}


def map_norm_to_screen(box: tuple[int, int, int, int], nx: float, ny: float) -> tuple[int, int]:
    left, top, right, bottom = box
    width = max(1, right - left)
    height = max(1, bottom - top)
    nx = 0.0 if nx < 0 else 1.0 if nx > 1 else float(nx)
    ny = 0.0 if ny < 0 else 1.0 if ny > 1 else float(ny)
    return left + int(nx * (width - 1)), top + int(ny * (height - 1))


# hwnd -> monotonic time of the last forced raise. A viewer that reconnects in
# a loop must not steal focus from the user on every attempt.
_LAST_RAISE: dict[int, float] = {}
RAISE_COOLDOWN_S = 15.0


def _raise_allowed(hwnd: int) -> bool:
    import time

    now = time.monotonic()
    last = _LAST_RAISE.get(hwnd, 0.0)
    if now - last < RAISE_COOLDOWN_S:
        return False
    _LAST_RAISE[hwnd] = now
    return True


def bring_to_front(hwnd: int) -> bool:
    if sys.platform != "win32" or hwnd <= 0 or _is_our_hwnd(hwnd):
        return False
    if _foreground_hwnd() == hwnd:
        return True
    if not _raise_allowed(hwnd):
        return False
    return _raise_window(hwnd)


# MOVE | ABSOLUTE | VIRTUALDESK — click at a pixel without SetCursorPos (which
# un-hides the cursor and a later button event can miss by a move).
_ABS = 0x0001 | 0x8000 | 0x4000
_BUTTON_DOWN = {0: 0x0002, 1: 0x0020, 2: 0x0008}
_BUTTON_UP = {0: 0x0004, 1: 0x0040, 2: 0x0010}


def _abs_xy(x: int, y: int) -> tuple[int, int]:
    sl, st, sw, sh, _pw, _ph = _screen_metrics()
    return int((x - sl) * 65535 / max(1, sw - 1)), int((y - st) * 65535 / max(1, sh - 1))


# A phone finger is a finger on the PC too (InjectTouchInput, Windows 8+): the mouse
# pointer neither moves nor shows, so it is never in the stream. One contact at a time.
_PT_TOUCH = 2
_POINTER_FLAG_INRANGE = 0x00000002
_POINTER_FLAG_INCONTACT = 0x00000004
_POINTER_FLAG_DOWN = 0x00010000
_POINTER_FLAG_UPDATE = 0x00020000
_POINTER_FLAG_UP = 0x00040000
_TOUCH_MASK_ALL = 0x1 | 0x2 | 0x4  # contact area, orientation, pressure
_TOUCH_FEEDBACK_NONE = 0x3  # no Windows touch circles in the stream
_DOUBLE_TAP_GAP_S = 0.04
_touch_ready: bool | None = None
_touch_at: tuple[int, int] | None = None  # the finger, while it is down


def _touch_structs():
    import ctypes
    from ctypes import wintypes

    class PointerInfo(ctypes.Structure):
        _fields_ = [
            ("pointerType", wintypes.DWORD),
            ("pointerId", ctypes.c_uint32),
            ("frameId", ctypes.c_uint32),
            ("pointerFlags", ctypes.c_uint32),
            ("sourceDevice", wintypes.HANDLE),
            ("hwndTarget", wintypes.HWND),
            ("ptPixelLocation", wintypes.POINT),
            ("ptHimetricLocation", wintypes.POINT),
            ("ptPixelLocationRaw", wintypes.POINT),
            ("ptHimetricLocationRaw", wintypes.POINT),
            ("dwTime", wintypes.DWORD),
            ("historyCount", ctypes.c_uint32),
            ("InputData", ctypes.c_int32),
            ("dwKeyStates", wintypes.DWORD),
            ("PerformanceCount", ctypes.c_uint64),
            ("ButtonChangeType", ctypes.c_int),
        ]

    class PointerTouchInfo(ctypes.Structure):
        _fields_ = [
            ("pointerInfo", PointerInfo),
            ("touchFlags", ctypes.c_uint32),
            ("touchMask", ctypes.c_uint32),
            ("rcContact", wintypes.RECT),
            ("rcContactRaw", wintypes.RECT),
            ("orientation", ctypes.c_uint32),
            ("pressure", ctypes.c_uint32),
        ]

    return ctypes, PointerTouchInfo


def _touch_available() -> bool:
    global _touch_ready
    if _touch_ready is None:
        try:
            import ctypes

            _touch_ready = bool(ctypes.windll.user32.InitializeTouchInjection(1, _TOUCH_FEEDBACK_NONE))
        except Exception:
            _touch_ready = False
    return _touch_ready


def _inject_touch(x: int, y: int, flags: int) -> bool:
    try:
        ctypes, PointerTouchInfo = _touch_structs()
        info = PointerTouchInfo()
        info.pointerInfo.pointerType = _PT_TOUCH
        info.pointerInfo.pointerId = 0
        info.pointerInfo.pointerFlags = flags
        info.pointerInfo.ptPixelLocation.x = int(x)
        info.pointerInfo.ptPixelLocation.y = int(y)
        info.touchMask = _TOUCH_MASK_ALL
        info.rcContact.left, info.rcContact.top = int(x) - 2, int(y) - 2
        info.rcContact.right, info.rcContact.bottom = int(x) + 2, int(y) + 2
        info.orientation = 90
        info.pressure = 32000
        return bool(ctypes.windll.user32.InjectTouchInput(1, ctypes.byref(info)))
    except Exception:
        return False


_TOUCH_DOWN = _POINTER_FLAG_DOWN | _POINTER_FLAG_INRANGE | _POINTER_FLAG_INCONTACT
_TOUCH_MOVE = _POINTER_FLAG_UPDATE | _POINTER_FLAG_INRANGE | _POINTER_FLAG_INCONTACT


def _touch_on_box(box: tuple[int, int, int, int], kind: str, nx: float, ny: float) -> bool:
    """A finger down, moved, lifted or double-tapped. False when this PC can't take touch."""
    global _touch_at, _touch_ready
    if not _touch_available():
        return False
    x, y = map_norm_to_screen(box, nx, ny)
    if kind == "down":
        if _touch_at is not None:
            _inject_touch(*_touch_at, _POINTER_FLAG_UP)
        _touch_at = (x, y)
        if _inject_touch(x, y, _TOUCH_DOWN):
            return True
        # Refused: the mouse takes over for the rest of the session, so its up lands too.
        _touch_at = None
        _touch_ready = False
        return False
    if kind == "move":
        # No finger down: nothing to do, and never a mouse move.
        if _touch_at is not None:
            _touch_at = (x, y)
            _inject_touch(x, y, _TOUCH_MOVE)
        return True
    if kind == "up":
        if _touch_at is not None:
            _touch_at = None
            _inject_touch(x, y, _POINTER_FLAG_UP)
        return True
    if kind == "dblclick":
        import time

        for i in range(2):
            if i:
                time.sleep(_DOUBLE_TAP_GAP_S)
            if not _inject_touch(x, y, _TOUCH_DOWN):
                _touch_ready = False
                return i > 0
            _inject_touch(x, y, _POINTER_FLAG_UP)
        return True
    return False


def _pointer_on_box(
    box: tuple[int, int, int, int] | None,
    kind: str,
    nx: float,
    ny: float,
    *,
    button: int = 0,
    delta: int = 0,
    dx: int | None = None,
    dy: int | None = None,
    touch: bool = False,
) -> None:
    if kind == "move" and dx is not None:
        _send_mice([(int(dx), int(dy or 0), 0, 0x0001)])
        return
    if touch and box and kind in ("down", "move", "up", "dblclick") and _touch_on_box(box, kind, nx, ny):
        return
    down = _BUTTON_DOWN.get(int(button), 0x0002)
    up = _BUTTON_UP.get(int(button), 0x0004)
    if kind in ("down", "up") and box is None:
        _send_mice([(0, 0, 0, down if kind == "down" else up)])
        return
    if kind == "wheel" and box is None:
        _send_mice([(0, 0, int(delta) * 120, 0x0800)])
        return
    if not box:
        return
    ax, ay = _abs_xy(*map_norm_to_screen(box, nx, ny))
    if kind == "move":
        _send_mice([(ax, ay, 0, _ABS)])
        return
    if kind == "wheel":
        _send_mice([(ax, ay, 0, _ABS), (0, 0, int(delta) * 120, 0x0800)])
        return
    if kind == "dblclick":
        _send_mice(
            [
                (ax, ay, 0, _ABS | down),
                (ax, ay, 0, _ABS | up),
                (ax, ay, 0, _ABS | down),
                (ax, ay, 0, _ABS | up),
            ]
        )
        return
    if kind == "down":
        _send_mice([(ax, ay, 0, _ABS | down)])
        return
    if kind == "up":
        _send_mice([(ax, ay, 0, _ABS | up)])


def inject_pointer(
    hwnd: int,
    kind: str,
    nx: float,
    ny: float,
    *,
    button: int = 0,
    delta: int = 0,
    dx: int | None = None,
    dy: int | None = None,
    xy: bool = True,
    touch: bool = False,
) -> None:
    if sys.platform != "win32" or hwnd <= 0 or _is_our_hwnd(hwnd):
        return
    if kind == "move" and dx is not None:
        _pointer_on_box(None, kind, nx, ny, dx=dx, dy=dy)
        return
    if not xy and kind in ("down", "up"):
        # Button-only: no teleport, no ALT-raise (look / stuck-LMB clear).
        _pointer_on_box(None, kind, 0.0, 0.0, button=button)
        return
    box = _window_box(hwnd)
    if not box:
        return
    # Raise before a new press, never between down/up or the two clicks of a dblclick.
    if kind not in ("move", "up"):
        bring_to_front(hwnd)
    _pointer_on_box(box, kind, nx, ny, button=button, delta=delta, dx=dx, dy=dy, touch=touch)


def inject_key(hwnd: int, key: str, *, down: bool = True) -> None:
    if sys.platform != "win32" or hwnd <= 0 or _is_our_hwnd(hwnd):
        return
    vk = _vk_for_key(key)
    if not vk:
        return
    if down:
        bring_to_front(hwnd)
    _send_key(vk, down=down)


def _foreground_hwnd() -> int:
    if sys.platform != "win32":
        return 0
    import ctypes

    return int(ctypes.windll.user32.GetForegroundWindow() or 0)


def _raise_window(hwnd: int) -> bool:
    """Bring the target above every other window and, when safe, give it focus.

    getDisplayMedia captures the monitor's actual pixels, so a covered target
    streams whatever sits on top. The TOPMOST→NOTOPMOST flip (NOACTIVATE)
    un-occludes it without touching focus. Focus is only stolen when the
    foreground window is NOT ours: yanking activation away from the Ducky panel
    sends input-synchronous WM_ACTIVATE/WM_KILLFOCUS into our UI thread while
    it may be mid-COM-call into WebView2 — that is the AppHangXProcB1
    (host ↔ msedgewebview2.exe) deadlock that froze the panel. Never
    AttachThreadInput to the foreground thread for the same reason: a shared
    input queue turns one stuck thread into two.
    """
    import ctypes

    user32 = ctypes.windll.user32
    if not user32.IsWindow(hwnd):
        return False
    if user32.IsIconic(hwnd):
        user32.ShowWindow(hwnd, 9)  # SW_RESTORE

    flags = 0x0001 | 0x0002 | 0x0010  # NOSIZE | NOMOVE | NOACTIVATE
    user32.SetWindowPos(hwnd, -1, 0, 0, 0, 0, flags)
    user32.SetWindowPos(hwnd, -2, 0, 0, 0, 0, flags)

    fg = int(user32.GetForegroundWindow() or 0)
    if fg and _is_our_hwnd(fg):
        return True

    # Drop the foreground-lock timeout so SetForegroundWindow is honored.
    try:
        prev = ctypes.c_uint(0)
        user32.SystemParametersInfoW(0x2000, 0, ctypes.byref(prev), 0)  # SPI_GETFOREGROUNDLOCKTIMEOUT
        user32.SystemParametersInfoW(0x2001, 0, ctypes.c_void_p(0), 0)  # SPI_SETFOREGROUNDLOCKTIMEOUT
    except Exception:
        prev = None
    try:
        # ALT tap unlocks SetForegroundWindow for background callers.
        _send_key(0x12, down=True)
        _send_key(0x12, down=False)
        user32.BringWindowToTop(hwnd)
        user32.SetForegroundWindow(hwnd)
    finally:
        if prev is not None:
            try:
                user32.SystemParametersInfoW(0x2001, 0, ctypes.c_void_p(prev.value), 0)
            except Exception:
                pass
    return True


def _monitors() -> list[tuple[int, int, int, int]]:
    """(left, top, width, height), primary first, then left-to-right."""
    if sys.platform != "win32":
        return [(0, 0, 1920, 1080)]
    import ctypes
    from ctypes import wintypes

    class MONITORINFO(ctypes.Structure):
        _fields_ = [
            ("cbSize", wintypes.DWORD),
            ("rcMonitor", wintypes.RECT),
            ("rcWork", wintypes.RECT),
            ("dwFlags", wintypes.DWORD),
        ]

    # Its own user32: the shared ctypes.windll one carries argtypes other modules set for
    # their own MONITORINFO, and this struct then failed the type check, so every PC looked
    # like one 1920x1080 screen.
    user32 = ctypes.WinDLL("user32")
    MONITORENUMPROC = ctypes.WINFUNCTYPE(
        wintypes.BOOL, wintypes.HMONITOR, wintypes.HDC, ctypes.POINTER(wintypes.RECT), wintypes.LPARAM
    )
    found: list[tuple[int, int, int, int, int]] = []

    def _cb(hmon, _hdc, _prect, _lp):
        info = MONITORINFO()
        info.cbSize = ctypes.sizeof(MONITORINFO)
        if user32.GetMonitorInfoW(hmon, ctypes.byref(info)):
            r = info.rcMonitor
            found.append(
                (
                    int(r.left),
                    int(r.top),
                    int(r.right - r.left),
                    int(r.bottom - r.top),
                    0 if info.dwFlags & 1 else 1,
                )
            )
        return True

    user32.EnumDisplayMonitors(0, 0, MONITORENUMPROC(_cb), 0)
    found.sort(key=lambda m: (m[4], m[0], m[1]))
    return [(left, t, w, h) for left, t, w, h, _p in found] or [(0, 0, 1920, 1080)]


def _screen_metrics() -> tuple[int, int, int, int, int, int]:
    if sys.platform != "win32":
        return 0, 0, 1920, 1080, 1920, 1080
    import ctypes

    user32 = ctypes.windll.user32
    return (
        int(user32.GetSystemMetrics(76)),
        int(user32.GetSystemMetrics(77)),
        int(user32.GetSystemMetrics(78) or 1920),
        int(user32.GetSystemMetrics(79) or 1080),
        int(user32.GetSystemMetrics(0) or 1920),
        int(user32.GetSystemMetrics(1) or 1080),
    )


def _window_box(hwnd: int) -> tuple[int, int, int, int] | None:
    import ctypes
    from ctypes import wintypes

    user32 = ctypes.windll.user32
    if not user32.IsWindow(hwnd) or not user32.IsWindowVisible(hwnd) or user32.IsIconic(hwnd):
        return None
    rect = wintypes.RECT()
    if not user32.GetWindowRect(hwnd, ctypes.byref(rect)):
        return None
    return int(rect.left), int(rect.top), int(rect.right), int(rect.bottom)


def _hwnd_pid(hwnd: int) -> int:
    import ctypes
    from ctypes import wintypes

    pid = wintypes.DWORD(0)
    ctypes.windll.user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
    return int(pid.value)


def _our_pids() -> frozenset[int]:
    """This process, plus Ducky-Launcher.exe (our parent) under ``--backend``: its windows
    are the panel's then, and they were watched, typed into and listed as a stranger's."""
    if os.environ.get("UEFN_DUCKY_NATIVE_CHILD") == "1":
        return frozenset((os.getpid(), os.getppid()))
    return frozenset((os.getpid(),))


def _is_our_hwnd(hwnd: int) -> bool:
    try:
        return _hwnd_pid(hwnd) in _our_pids()
    except Exception:
        return True


_user32_private = None


def _user32():
    """Its own user32 with the argtypes these calls need (see _monitors)."""
    global _user32_private
    if _user32_private is None:
        import ctypes
        from ctypes import wintypes

        user32 = ctypes.WinDLL("user32")
        user32.IsWindowVisible.argtypes = [wintypes.HWND]
        user32.InternalGetWindowText.argtypes = [wintypes.HWND, wintypes.LPWSTR, ctypes.c_int]
        user32.SendMessageTimeoutW.argtypes = [
            wintypes.HWND,
            wintypes.UINT,
            wintypes.WPARAM,
            wintypes.LPCWSTR,
            wintypes.UINT,
            wintypes.UINT,
            ctypes.POINTER(ctypes.c_size_t),
        ]
        user32.SendMessageTimeoutW.restype = ctypes.c_size_t
        _user32_private = user32
    return _user32_private


def _window_title(hwnd: int) -> str:
    # Not GetWindowText: for our own windows that sends WM_GETTEXT to the UI thread.
    import ctypes

    buf = ctypes.create_unicode_buffer(512)
    n = int(_user32().InternalGetWindowText(hwnd, buf, 512) or 0)
    return buf.value[:n]


def _input_structs():
    import ctypes

    extra = ctypes.c_ulong(0)

    class Mouse(ctypes.Structure):
        _fields_ = [
            ("dx", ctypes.c_long),
            ("dy", ctypes.c_long),
            ("mouseData", ctypes.c_ulong),
            ("dwFlags", ctypes.c_ulong),
            ("time", ctypes.c_ulong),
            ("dwExtraInfo", ctypes.POINTER(ctypes.c_ulong)),
        ]

    class Key(ctypes.Structure):
        _fields_ = [
            ("wVk", ctypes.c_ushort),
            ("wScan", ctypes.c_ushort),
            ("dwFlags", ctypes.c_ulong),
            ("time", ctypes.c_ulong),
            ("dwExtraInfo", ctypes.POINTER(ctypes.c_ulong)),
        ]

    class Union(ctypes.Union):
        _fields_ = [("mi", Mouse), ("ki", Key)]

    class Input(ctypes.Structure):
        _fields_ = [("type", ctypes.c_ulong), ("union", Union)]

    return ctypes, extra, Mouse, Key, Input


def _send_mice(events: list[tuple[int, int, int, int]]) -> None:
    """One SendInput for N mouse events. Each tuple is (dx, dy, data, flags)."""
    if not events:
        return
    ctypes, _extra, Mouse, _Key, Input = _input_structs()
    n = len(events)
    arr = (Input * n)()
    extras = []
    for i, (dx, dy, data, flags) in enumerate(events):
        extra = ctypes.c_ulong(0)
        extras.append(extra)
        arr[i].type = 0
        arr[i].union.mi = Mouse(int(dx), int(dy), int(data) & 0xFFFFFFFF, int(flags), 0, ctypes.pointer(extra))
    ctypes.windll.user32.SendInput(n, ctypes.byref(arr), ctypes.sizeof(Input))


def _send_key(vk: int, *, down: bool) -> None:
    ctypes, extra, _Mouse, Key, Input = _input_structs()
    inp = Input()
    inp.type = 1
    inp.union.ki = Key(int(vk) & 0xFFFF, 0, 0 if down else _KEYEVENTF_KEYUP, 0, ctypes.pointer(extra))
    ctypes.windll.user32.SendInput(1, ctypes.byref(inp), ctypes.sizeof(Input))


_NAMED_VK = {
    "Enter": 0x0D,
    "Tab": 0x09,
    "Backspace": 0x08,
    "Escape": 0x1B,
    "Esc": 0x1B,
    " ": 0x20,
    "Space": 0x20,
    "ArrowLeft": 0x25,
    "ArrowUp": 0x26,
    "ArrowRight": 0x27,
    "ArrowDown": 0x28,
    "Delete": 0x2E,
    "Home": 0x24,
    "End": 0x23,
    "PageUp": 0x21,
    "PageDown": 0x22,
    "Shift": 0x10,
    "Control": 0x11,
    "Alt": 0x12,
    "Meta": 0x5B,
    "CapsLock": 0x14,
}


def _vk_for_key(key: str) -> int:
    if not key:
        return 0
    if key in _NAMED_VK:
        return _NAMED_VK[key]
    if key.startswith("F") and key[1:].isdigit():
        n = int(key[1:])
        if 1 <= n <= 24:
            return 0x70 + n - 1
    if len(key) == 1:
        if sys.platform != "win32":
            return ord(key.upper())
        import ctypes

        scan = int(ctypes.windll.user32.VkKeyScanW(ord(key)))
        return scan & 0xFF if scan != -1 else 0
    return 0


def _exe_name(pid: int) -> str:
    if pid <= 0:
        return ""
    import ctypes
    from ctypes import wintypes

    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    kernel32 = ctypes.windll.kernel32
    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not handle:
        return ""
    try:
        size = wintypes.DWORD(260)
        buf = ctypes.create_unicode_buffer(260)
        if not kernel32.QueryFullProcessImageNameW(handle, 0, buf, ctypes.byref(size)):
            return ""
        path = buf.value or ""
        return path.replace("\\", "/").rsplit("/", 1)[-1]
    finally:
        kernel32.CloseHandle(handle)

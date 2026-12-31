"""Desktop spotlight: which window and where on it, for the launcher to draw.

UEFN draws its own UI, so nothing can list its buttons. The caller passes a box as
fractions of a window screenshot; it is pinned to the nearest corner of that window, so
the launcher (native_launcher app/src/spotlight.rs) can follow the window across monitors
and resizes.
``ponytail:`` corner pinning is wrong for a panel in the middle of a resized
layout. Re-capture and re-aim on resize when that shows up.

Wayland lets no app draw over other apps, so there the desktop spotlight says so and the
in-app spotlight (our own window) is the only one.
"""

from __future__ import annotations

import ctypes
import io
import re
import threading
from typing import Any

from frontend import platform_info

_MIN_PX = 8

WAYLAND_NOTE = (
    "Wayland does not let an app draw over other apps' windows, so the desktop spotlight "
    "is off here. Ducky can only highlight controls inside its own window."
)


def _wayland() -> bool:
    return platform_info.IS_LINUX and platform_info.session_type() != "x11"

def clean_box(raw: Any) -> dict[str, float] | None:
    """``{x, y, w, h}`` fractions of a window, clamped into 0..1. None if unusable."""
    if not isinstance(raw, dict):
        return None
    try:
        x, y, w, h = (float(raw[key]) for key in ("x", "y", "w", "h"))
    except (KeyError, TypeError, ValueError):
        return None
    if w <= 0 or h <= 0:
        return None

    def clamp(value: float) -> float:
        return min(1.0, max(0.0, value))

    w, h = clamp(w), clamp(h)
    if w <= 0 or h <= 0:
        return None
    x, y = clamp(x), clamp(y)
    if x + w > 1:
        x = 1.0 - w
    if y + h > 1:
        y = 1.0 - h
    return {"x": x, "y": y, "w": w, "h": h}


def anchor_box(box: dict[str, float], win_w: int, win_h: int) -> dict[str, Any]:
    """Pin a fraction box to the nearest window corner, in pixels.

    A toolbar stays on the top-left and a side panel on the right edge when the
    window is resized, instead of stretching with it.
    """
    width = max(int(win_w), 1)
    height = max(int(win_h), 1)
    x = float(box["x"]) * width
    y = float(box["y"]) * height
    w = max(float(_MIN_PX), float(box["w"]) * width)
    h = max(float(_MIN_PX), float(box["h"]) * height)
    if x + w > width:
        x = max(0.0, width - w)
    if y + h > height:
        y = max(0.0, height - h)
    if x + w / 2 <= width / 2:
        ax, ox = "left", x
    else:
        ax, ox = "right", width - (x + w)
    if y + h / 2 <= height / 2:
        ay, oy = "top", y
    else:
        ay, oy = "bottom", height - (y + h)
    return {"ax": ax, "ay": ay, "ox": float(ox), "oy": float(oy), "w": float(w), "h": float(h)}


def resolve_window(spec: str) -> dict[str, Any]:
    """``uefn``, a window title regex, or an hwnd. The largest unowned match wins."""
    name = (spec or "uefn").strip()
    if name.isdigit():
        return _window_info(int(name))
    if name.lower() == "uefn":
        from backend.tools.core.uefn_windows import list_uefn_windows

        listed = list_uefn_windows()
        wins = [row for row in listed.get("windows") or [] if row.get("rect")]
        if not wins:
            return {"ok": False, "error": "UEFN is not open"}
        return {"ok": True, **_largest(wins)}
    try:
        pat = re.compile(name, re.I)
    except re.error as exc:
        return {"ok": False, "error": f"bad window pattern: {exc}"}
    hits = [row for row in _list_top_windows() if pat.search(str(row.get("title") or ""))]
    if not hits:
        return {"ok": False, "error": f"no window matching {name!r}"}
    return {"ok": True, **_largest(hits)}


def prepare_window_show(steps: list[dict[str, Any]], default_window: str = "uefn") -> dict[str, Any]:
    """Resolve the window, pin each box, and screenshot the first box for the agent."""
    if not steps:
        return {"error": "nothing to show"}
    if _wayland():
        return {"error": WAYLAND_NOTE, "reason": "wayland"}
    cache: dict[str, dict[str, Any]] = {}
    prepared: list[dict[str, Any]] = []
    for step in steps:
        spec = str(step.get("window") or default_window or "uefn").strip() or "uefn"
        found = cache.get(spec)
        if found is None:
            found = resolve_window(spec)
            cache[spec] = found
        if not found.get("ok"):
            return {"error": str(found.get("error") or "window not found")}
        rect = found.get("rect") or {}
        anchor = anchor_box(step["box"], int(rect.get("width") or 0), int(rect.get("height") or 0))
        prepared.append(
            {
                "title": str(step.get("title") or ""),
                "body": str(step.get("body") or ""),
                "click": bool(step.get("click")),
                "hwnd": int(found["hwnd"]),
                "anchor": anchor,
            }
        )
    first = cache[str(steps[0].get("window") or default_window or "uefn").strip() or "uefn"]
    preview = _annotate(int(first["hwnd"]), steps[0]["box"])
    label = str(first.get("title") or default_window or "uefn")
    return {
        "rpc": {"hwnd": int(first["hwnd"]), "window": label, "steps": prepared},
        "preview": preview,
    }


def _largest(wins: list[dict[str, Any]]) -> dict[str, Any]:
    unowned = [row for row in wins if not row.get("owned")] or wins

    def area(row: dict[str, Any]) -> int:
        rect = row.get("rect") or {}
        return int(rect.get("width") or 0) * int(rect.get("height") or 0)

    return max(unowned, key=area)


def _window_box(hwnd: int) -> tuple[int, int, int, int] | None:
    if platform_info.IS_LINUX:
        return _x11_box(hwnd)
    from frontend.window_view import _window_box as win_box

    return win_box(hwnd)


def _window_info(hwnd: int) -> dict[str, Any]:
    box = _window_box(int(hwnd))
    if not box:
        return {"ok": False, "error": f"window {hwnd} is not visible"}
    left, top, right, bottom = box
    return {
        "ok": True,
        "hwnd": int(hwnd),
        "title": _window_title(hwnd),
        "rect": {
            "left": left,
            "top": top,
            "right": right,
            "bottom": bottom,
            "width": right - left,
            "height": bottom - top,
        },
        "owned": False,
    }


def _window_title(hwnd: int) -> str:
    if platform_info.IS_LINUX:
        return _x11_title(hwnd)
    user32 = ctypes.windll.user32
    length = int(user32.GetWindowTextLengthW(hwnd) or 0)
    buf = ctypes.create_unicode_buffer(length + 1)
    user32.GetWindowTextW(hwnd, buf, length + 1)
    return buf.value


def _list_top_windows() -> list[dict[str, Any]]:
    if platform_info.IS_LINUX:
        from frontend.native_capture import x11_windows

        return [
            {"hwnd": row["xid"], "title": row["title"], "owned": bool(row["transient_for"]), "rect": row["rect"]}
            for row in x11_windows()
            if row.get("title")
        ]
    user32 = ctypes.windll.user32
    rows: list[dict[str, Any]] = []

    def each(hwnd: int, _lparam: int) -> bool:
        if not user32.IsWindowVisible(hwnd):
            return True
        box = _window_box(int(hwnd))
        if not box:
            return True
        left, top, right, bottom = box
        title = _window_title(int(hwnd))
        if not title:
            return True
        rows.append(
            {
                "hwnd": int(hwnd),
                "title": title,
                "owned": bool(user32.GetWindow(hwnd, 4)),
                "rect": {
                    "left": left,
                    "top": top,
                    "right": right,
                    "bottom": bottom,
                    "width": right - left,
                    "height": bottom - top,
                },
            }
        )
        return True

    from ctypes import wintypes

    proto = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
    callback = proto(each)
    user32.EnumWindows(callback, 0)
    return rows


def _annotate(hwnd: int, box: dict[str, float]) -> dict[str, Any]:
    """Screenshot the window with the box drawn, so the agent can check its aim."""
    rect = _window_box(int(hwnd))
    if not rect:
        return {"capture_error": "window is not visible"}
    try:
        from PIL import ImageDraw, ImageGrab
    except Exception as exc:
        return {"capture_error": f"PIL unavailable: {exc}"}
    try:
        image = ImageGrab.grab(bbox=rect, all_screens=True)
    except TypeError:
        image = ImageGrab.grab(bbox=rect)
    except Exception as exc:
        return {"capture_error": str(exc)}
    width, height = image.size
    x = int(box["x"] * width)
    y = int(box["y"] * height)
    w = max(2, int(box["w"] * width))
    h = max(2, int(box["h"] * height))
    ImageDraw.Draw(image).rectangle((x, y, x + w, y + h), outline=(124, 92, 255), width=4)
    buf = io.BytesIO()
    image.save(buf, format="PNG")
    from frontend.ui_web.tool_captures import save_capture_for_agents

    saved = save_capture_for_agents(buf.getvalue(), prefix="spotlight")
    if not saved.get("ok"):
        return {"capture_error": str(saved.get("error") or "screenshot was not saved")}
    return {
        "path": str(saved.get("path") or ""),
        "capture_path": str(saved.get("capture_path") or saved.get("path") or ""),
        "media_url": saved.get("media_url") or "",
    }


# ---- Linux X11 -------------------------------------------------------------------

_x_disp: Any = None
_x_lock = threading.Lock()


def _xd() -> Any:
    """One shared Xlib connection (python-xlib serialises requests itself)."""
    global _x_disp
    with _x_lock:
        if _x_disp is None:
            from Xlib import display

            _x_disp = display.Display()
        return _x_disp


def _x11_box(xid: int) -> tuple[int, int, int, int] | None:
    from Xlib import X

    d = _xd()
    try:
        win = d.create_resource_object("window", int(xid))
        if win.get_attributes().map_state != X.IsViewable:
            return None
        geo = win.get_geometry()
        pos = d.screen().root.translate_coords(win, 0, 0)
    except Exception:
        return None
    return int(pos.x), int(pos.y), int(pos.x + geo.width), int(pos.y + geo.height)


def _x11_title(xid: int) -> str:
    d = _xd()
    try:
        win = d.create_resource_object("window", int(xid))
        name = win.get_full_property(d.intern_atom("_NET_WM_NAME"), d.intern_atom("UTF8_STRING"))
        return name.value.decode("utf-8", "replace") if name else str(win.get_wm_name() or "")
    except Exception:
        return ""

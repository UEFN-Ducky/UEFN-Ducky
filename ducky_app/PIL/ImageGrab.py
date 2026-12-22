"""The screen as a picture."""

from __future__ import annotations

import ctypes
import sys
from typing import Any

from .Image import Image, frombytes


def _windows(bbox: Any, include_layered_windows: bool, all_screens: bool) -> Image:
    from ctypes import wintypes

    user, gdi = ctypes.WinDLL("user32"), ctypes.WinDLL("gdi32")
    for fn in (user.GetDC, gdi.CreateCompatibleDC, gdi.CreateCompatibleBitmap, gdi.SelectObject):
        fn.restype = ctypes.c_void_p
    x, y, w, h = (user.GetSystemMetrics(i) for i in ((76, 77, 78, 79) if all_screens else (0, 0, 0, 1)))
    if not all_screens:
        x = y = 0
    if bbox:
        x, y, w, h = bbox[0], bbox[1], bbox[2] - bbox[0], bbox[3] - bbox[1]
    if w <= 0 or h <= 0:
        raise ValueError("the part of the screen to grab is empty")

    class Header(ctypes.Structure):
        _fields_ = [("size", wintypes.DWORD), ("w", wintypes.LONG), ("h", wintypes.LONG), ("planes", wintypes.WORD),
                    ("bits", wintypes.WORD), ("rest", wintypes.DWORD * 6)]

    ptr = ctypes.c_void_p
    screen = ptr(user.GetDC(None))
    memory = ptr(gdi.CreateCompatibleDC(screen))
    bitmap = ptr(gdi.CreateCompatibleBitmap(screen, w, h))
    old = ptr(gdi.SelectObject(memory, bitmap))
    try:
        copy = 0x00CC0020 | (0x40000000 if include_layered_windows else 0)  # SRCCOPY | CAPTUREBLT
        if not gdi.BitBlt(memory, 0, 0, w, h, screen, x, y, copy):
            raise OSError("screen grab failed")
        header = Header(ctypes.sizeof(Header), w, -h, 1, 32)  # negative: the top row first
        pixels = ctypes.create_string_buffer(w * h * 4)
        if gdi.GetDIBits(memory, bitmap, 0, h, pixels, ctypes.byref(header), 0) != h:
            raise OSError("screen grab failed")
    finally:
        gdi.SelectObject(memory, old)
        gdi.DeleteObject(bitmap)
        gdi.DeleteDC(memory)
        user.ReleaseDC(None, screen)
    return frombytes("RGB", (w, h), pixels.raw, "raw", "BGRX", 0, 1)


def grab(bbox: Any = None, include_layered_windows: bool = False, all_screens: bool = False, xdisplay: str | None = None,
         window: Any = None) -> Image:
    """The main screen (every screen with ``all_screens``), or the ``bbox`` part of it."""
    if window is not None:
        raise NotImplementedError("ImageGrab.grab(window=...) is not in Ducky's picture library")
    bbox = tuple(int(v) for v in bbox) if bbox else None
    if sys.platform == "win32":
        return _windows(bbox, include_layered_windows, all_screens)
    import mss

    with mss.mss(**({"display": xdisplay} if xdisplay else {})) as sct:
        area: Any = sct.monitors[0 if all_screens or len(sct.monitors) == 1 else 1]
        if bbox:
            area = {"left": bbox[0], "top": bbox[1], "width": bbox[2] - bbox[0], "height": bbox[3] - bbox[1]}
        shot = sct.grab(area)
    return frombytes("RGB", (shot.width, shot.height), bytes(shot.bgra), "raw", "BGRX", 0, 1)


def grabclipboard() -> Any:
    raise NotImplementedError("ImageGrab.grabclipboard is not in Ducky's picture library")

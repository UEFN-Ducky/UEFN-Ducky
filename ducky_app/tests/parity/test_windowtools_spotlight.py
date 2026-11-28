"""Show me on a window (``window_spotlight.prepare_window_show``) against the answers Rust's
``tools_window::spotlight`` tests hold, on the same made-up desk: three titled windows, no
UEFN, and a flat grey capture. No real window is listed, captured or drawn on."""

from __future__ import annotations

import io
from typing import Any

import pytest

RING = (124, 92, 255)


def _rect(w: int, h: int) -> dict[str, int]:
    return {"left": 0, "top": 0, "right": w, "bottom": h, "width": w, "height": h}


TOPS = [
    {"hwnd": 11, "title": "Notepad - a.txt", "owned": False, "rect": _rect(200, 100)},
    {"hwnd": 12, "title": "Notepad small", "owned": False, "rect": _rect(50, 50)},
    {"hwnd": 13, "title": "Notepad dialog", "owned": True, "rect": _rect(1000, 1000)},
]
STEPS = [
    {"window": "notepad", "box": {"x": 0.125, "y": 0.25, "w": 0.25, "h": 0.125}, "title": "Save", "body": "Saves.", "click": True},
    {"window": "notepad", "box": {"x": 0.75, "y": 0.75, "w": 0.125, "h": 0.125}},
]


@pytest.fixture
def desk(monkeypatch) -> dict[str, Any]:
    from PIL import Image, ImageGrab

    from backend.tools.core import uefn_windows
    from frontend.ui_web import tool_captures
    from frontend.ui_web import window_spotlight as ws

    state: dict[str, Any] = {"saved": [], "uefn": []}
    boxes = {row["hwnd"]: (0, 0, row["rect"]["right"], row["rect"]["bottom"]) for row in TOPS}
    titles = {row["hwnd"]: row["title"] for row in TOPS}
    monkeypatch.setattr(ws, "_wayland", lambda: False)
    monkeypatch.setattr(ws, "_list_top_windows", lambda: [dict(row) for row in TOPS])
    monkeypatch.setattr(ws, "_window_box", lambda hwnd: boxes.get(int(hwnd)))
    monkeypatch.setattr(ws, "_window_title", lambda hwnd: titles.get(int(hwnd), ""))
    monkeypatch.setattr(uefn_windows, "list_uefn_windows", lambda: {"windows": state["uefn"]})

    def grab(bbox=None, **_kw):
        left, top, right, bottom = bbox
        return Image.new("RGB", (right - left, bottom - top), (10, 10, 10))

    def save(raw: bytes, prefix: str = "") -> dict[str, Any]:
        assert prefix == "spotlight"
        state["saved"].append(raw)
        return {"ok": True, "path": "/x/spotlight.png", "media_url": "u"}

    monkeypatch.setattr(ImageGrab, "grab", grab)
    monkeypatch.setattr(tool_captures, "save_capture_for_agents", save)
    state["ws"] = ws
    return state


def test_steps_pin_to_the_largest_unowned_match_and_the_first_box_is_drawn(desk) -> None:
    from PIL import Image

    out = desk["ws"].prepare_window_show(STEPS, "uefn")
    assert out == {"rpc": {"hwnd": 11, "window": "Notepad - a.txt", "steps": [
        {"title": "Save", "body": "Saves.", "click": True, "hwnd": 11, "anchor": {"ax": "left", "ay": "top", "ox": 25.0, "oy": 25.0, "w": 50.0, "h": 12.5}},
        {"title": "", "body": "", "click": False, "hwnd": 11, "anchor": {"ax": "right", "ay": "bottom", "ox": 25.0, "oy": 12.5, "w": 25.0, "h": 12.5}},
    ]}, "preview": {"path": "/x/spotlight.png", "capture_path": "/x/spotlight.png", "media_url": "u"}}
    picture = Image.open(io.BytesIO(desk["saved"][0])).convert("RGB")
    for xy in [(25, 25), (28, 30), (75, 37), (50, 34), (72, 26)]:
        assert picture.getpixel(xy) == RING, xy
    for xy in [(24, 25), (50, 30), (76, 37), (50, 38), (29, 29)]:
        assert picture.getpixel(xy) == (10, 10, 10), xy


def test_refusals(desk) -> None:
    ws = desk["ws"]
    assert ws.prepare_window_show([], "uefn") == {"error": "nothing to show"}
    assert ws.prepare_window_show([{"box": {"x": 0, "y": 0, "w": 0.5, "h": 0.5}}], "") == {"error": "UEFN is not open"}
    assert ws.prepare_window_show([{"window": "nomatch", "box": {}}], "uefn") == {"error": "no window matching 'nomatch'"}
    assert ws.prepare_window_show([{"window": "99", "box": {}}], "uefn") == {"error": "window 99 is not visible"}
    desk["uefn"] = [{"hwnd": 21, "title": "Unreal Editor for Fortnite", "owned": False, "rect": _rect(200, 100)},
                    {"hwnd": 22, "title": "", "owned": False, "rect": {}}]
    out = ws.prepare_window_show([{"box": {"x": 0.5, "y": 0.5, "w": 0.25, "h": 0.25}}], "uefn")
    assert out["rpc"]["hwnd"] == 21 and out["rpc"]["window"] == "Unreal Editor for Fortnite"
    assert out["preview"] == {"capture_error": "window is not visible"}

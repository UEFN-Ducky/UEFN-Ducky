"""Desktop spotlight geometry: a box clamped into its window and pinned to a corner."""

from __future__ import annotations

from frontend.ui_web.window_spotlight import anchor_box, clean_box


def test_box_fractions_clamp_into_the_window():
    assert clean_box({"x": 0.1, "y": 0.2, "w": 0.3, "h": 0.4}) == {"x": 0.1, "y": 0.2, "w": 0.3, "h": 0.4}
    assert clean_box({"x": -1, "y": 0.9, "w": 0.5, "h": 2}) == {"x": 0.0, "y": 0.0, "w": 0.5, "h": 1.0}
    assert clean_box({"x": 0, "y": 0, "w": 0, "h": 0.2}) is None
    assert clean_box("nope") is None


def test_a_box_is_pinned_to_its_nearest_corner():
    toolbar = anchor_box({"x": 0.02, "y": 0.01, "w": 0.1, "h": 0.05}, 1000, 800)
    assert (toolbar["ax"], toolbar["ay"], toolbar["ox"], toolbar["oy"]) == ("left", "top", 20.0, 8.0)
    details = anchor_box({"x": 0.75, "y": 0.75, "w": 0.125, "h": 0.125}, 1000, 800)
    assert (details["ax"], details["ay"], details["ox"], details["oy"]) == ("right", "bottom", 125.0, 100.0)


def test_wayland_says_the_desktop_spotlight_is_in_app_only(monkeypatch):
    from frontend.ui_web import window_spotlight as ws

    monkeypatch.setattr(ws.platform_info, "IS_LINUX", True)
    monkeypatch.setattr(ws.platform_info, "session_type", lambda: "wayland")
    out = ws.prepare_window_show([{"box": {"x": 0, "y": 0, "w": 0.1, "h": 0.1}}])
    assert out["reason"] == "wayland" and "own window" in out["error"]

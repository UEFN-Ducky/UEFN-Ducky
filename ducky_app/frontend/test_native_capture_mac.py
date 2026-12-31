"""macOS capture with fake Quartz / ScreenCaptureKit / mss: grabs, the permission prompt."""

from __future__ import annotations

import sys
import types

import pytest

from frontend import native_capture as nc


def _quartz(monkeypatch, allowed: bool, asked: list) -> None:
    q = types.ModuleType("Quartz")
    q.CGPreflightScreenCaptureAccess = lambda: allowed
    q.CGRequestScreenCaptureAccess = lambda: asked.append(True)
    q.CGRectMake = lambda *r: r
    monkeypatch.setitem(sys.modules, "Quartz", q)


def test_retina_frames_come_back_at_the_point_size_asked_for():
    # 2x2 pixels per point, rows padded to 24 bytes: one blue, one red point wide.
    row = bytes([255, 0, 0, 255] * 2 + [0, 0, 255, 255] * 2) + b"\0" * 8
    out = nc._sized_bgra(row * 4, (4, 4), 24, 2, 2)
    assert len(out) == 2 * 2 * 4
    assert out[:4] == bytes([255, 0, 0, 255]) and out[4:8] == bytes([0, 0, 255, 255])
    same = bytes(range(16))
    assert nc._sized_bgra(same, (2, 2), 8, 2, 2) == same


def test_grabber_falls_back_to_mss_without_screencapturekit(monkeypatch):
    _quartz(monkeypatch, True, [])
    monkeypatch.setattr(nc, "_sck_image", lambda *r: None)  # before macOS 15.2
    grabs = []

    class _Mss:
        def grab(self, mon):
            grabs.append(mon)
            return types.SimpleNamespace(raw=bytearray(b"\x01\x02\x03\xff" * 6), size=(3, 2))

        def close(self):
            grabs.append("closed")

    monkeypatch.setitem(sys.modules, "mss", types.SimpleNamespace(MSS=_Mss))
    g = nc.MacGrabber()
    assert g.grab(10, 20, 3, 2) == b"\x01\x02\x03\xff" * 6
    g.close()
    assert grabs == [{"left": 10, "top": 20, "width": 3, "height": 2}, "closed"]


def test_grabber_refuses_without_screen_recording(monkeypatch):
    asked: list = []
    _quartz(monkeypatch, False, asked)
    with pytest.raises(PermissionError, match="Screen Recording"):
        nc.MacGrabber()
    assert asked == [True]  # macOS was asked to show its own prompt

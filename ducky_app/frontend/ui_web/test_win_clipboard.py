"""Host clipboard write used when WebView2 clipboard API fails (Linux: wl-clipboard / xclip)."""

from __future__ import annotations

import pytest

from frontend.ui_web import win_clipboard as clip
from frontend.ui_web.win_clipboard import get_clipboard_text, set_clipboard_text

_NO_LINUX_TOOL = clip.IS_LINUX and clip._linux_cmd(True, "image/png") is None
needs_tool = pytest.mark.skipif(_NO_LINUX_TOOL, reason="no display with wl-clipboard or xclip")


@needs_tool
def test_set_clipboard_text_writes() -> None:
    for text in ("ducky-clip-self-check", "ダッキー ✓"):
        assert set_clipboard_text(text) is True
        assert get_clipboard_text() == text


def test_linux_picks_wayland_then_x11(monkeypatch) -> None:
    monkeypatch.setattr(clip.shutil, "which", lambda name: "/usr/bin/" + name)
    monkeypatch.setenv("WAYLAND_DISPLAY", "wayland-0")
    assert clip._linux_cmd(False, "image/png")[0] == "wl-paste"
    monkeypatch.delenv("WAYLAND_DISPLAY")
    monkeypatch.setenv("DISPLAY", ":0")
    assert clip._linux_cmd(True, "text/plain;charset=utf-8") == [
        "xclip", "-selection", "clipboard", "-t", "UTF8_STRING", "-i"]
    monkeypatch.delenv("DISPLAY")
    assert clip._linux_cmd(True, "image/png") is None


class _FakePasteboard:
    """NSPasteboard's general board: one item of each type, cleared before each write."""

    def __init__(self) -> None:
        self.items: dict[str, object] = {}

    def clearContents(self) -> None:  # noqa: N802
        self.items.clear()

    def setString_forType_(self, s, kind):  # noqa: N802
        self.items[kind] = s
        return True

    def stringForType_(self, kind):  # noqa: N802
        return self.items.get(kind)


def test_mac_text_round_trip(monkeypatch) -> None:
    from types import SimpleNamespace

    board = _FakePasteboard()
    monkeypatch.setattr(clip, "IS_MAC", True)
    monkeypatch.setattr(clip, "IS_LINUX", False)
    monkeypatch.setattr(clip, "_mac_pasteboard", lambda: (SimpleNamespace(NSPasteboardTypeString="public.utf8-plain-text"), board))
    assert set_clipboard_text("ダッキー ✓") is True
    assert get_clipboard_text() == "ダッキー ✓"


def test_mac_without_pyobjc_is_a_quiet_no(monkeypatch) -> None:
    monkeypatch.setattr(clip, "IS_MAC", True)
    monkeypatch.setattr(clip, "IS_LINUX", False)
    monkeypatch.setattr(clip, "_mac_pasteboard", lambda: (None, None))
    assert set_clipboard_text("x") is False and get_clipboard_text() == ""


if __name__ == "__main__":
    raise SystemExit(pytest.main([__file__, "-q"]))

"""The window tools on both backends (Windows): the same call gives the same answer.

Nothing here reaches the person's windows: lookups use titles, apps and handles no real
window has, the one window a test drives is a hidden one the test makes, and the clipboard
holds the test's own text only while the test reads it, then gets the person's back. The
tools that would press a UEFN dialog run only while no UEFN window is open.
"""

from __future__ import annotations

import ctypes
import json
import sys
import uuid
from typing import Any

import pytest

from .test_tools_core import python_call

pytestmark = pytest.mark.skipif(sys.platform != "win32", reason="the window tools run on Windows")


def _rust(rust: Any, name: str, args: dict[str, Any]) -> dict[str, Any]:
    status, reply = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {}})
    assert status == 200, reply
    if reply == {"error": f"{name} is not a Rust tool"}:
        pytest.skip(f"{name} is not registered in tools::table() yet")
    return reply


def same(rust: Any, name: str, args: dict[str, Any]) -> dict[str, Any]:
    theirs = python_call(name, args)
    ours = _rust(rust, name, args)
    assert ours == theirs, (ours, theirs)
    return json.loads(ours["content"][0]["text"])


def _no_uefn() -> bool:
    from backend.tools.core.uefn_modal import _enum_uefn_windows

    return not _enum_uefn_windows()


@pytest.fixture
def hidden_window():
    """A never-shown window with a title no other window has, destroyed after the test."""
    user32 = ctypes.WinDLL("user32", use_last_error=True)
    user32.CreateWindowExW.restype = ctypes.c_void_p
    user32.CreateWindowExW.argtypes = [ctypes.c_uint32, ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_int, ctypes.c_int,
                                       ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p]
    user32.DestroyWindow.argtypes = [ctypes.c_void_p]
    title = f"ducky-parity-hidden-{uuid.uuid4().hex}"
    hwnd = user32.CreateWindowExW(0, "STATIC", title, 0, 0, 0, 200, 100, None, None, None, None)
    assert hwnd, ctypes.get_last_error()
    yield int(hwnd), title
    user32.DestroyWindow(hwnd)


def test_missing_arguments_are_refused(rust_store) -> None:
    assert same(rust_store, "uefn_window_click", {"hwnd": 0, "nx": 0.5, "ny": 0.5}) == {"ok": False, "error": "hwnd required"}
    assert same(rust_store, "uefn_window_key", {"hwnd": 0, "key": "Enter"}) == {"ok": False, "error": "hwnd and key required"}
    assert same(rust_store, "uefn_window_key", {"hwnd": 5, "key": "  "}) == {"ok": False, "error": "hwnd and key required"}


def test_input_to_a_window_that_is_not_uefns_is_refused(rust_store, hidden_window) -> None:
    hwnd, _ = hidden_window
    click = same(rust_store, "uefn_window_click", {"hwnd": hwnd, "nx": 0.5, "ny": 0.5})
    assert click["ok"] is False and "is not a UEFN editor window" in click["error"]
    key = same(rust_store, "uefn_window_key", {"hwnd": hwnd, "key": "Escape"})
    assert key == click


def test_capture_of_a_title_no_window_has(rust_store, hidden_window) -> None:
    _, title = hidden_window
    found = same(rust_store, "uefn_window_capture", {"title_regex": f"^{title}$"})
    assert found == {"ok": False, "fail": "not_found", "error": "no UEFN window matched", "title_regex": f"^{title}$"}
    gone = same(rust_store, "uefn_window_capture", {"hwnd": 1})
    assert gone["ok"] is False and gone["fail"] == "not_found"


def test_popups_of_an_app_that_is_not_running(rust_store) -> None:
    app = f"ducky-parity-{uuid.uuid4().hex}.exe"
    assert same(rust_store, "ducky_app_popups", {"app": app, "press_lone_ok": True}) == {"ok": True, "pressed": [], "popups": [], "count": 0}
    assert same(rust_store, "ducky_app_popups", {"app": "no-such-app-name"}) == {"ok": True, "pressed": [], "popups": [], "count": 0}


def test_pressing_a_popup_that_is_not_there(rust_store) -> None:
    assert same(rust_store, "uefn_popup_press", {"hwnd": 1, "button": 1}) == {"ok": False, "error": "no UEFN popup 1 on screen (uefn_popups lists them)"}
    assert same(rust_store, "ducky_app_popup_press", {"hwnd": 1, "button": 1}) == {"ok": False, "error": "no app popup 1 on screen (ducky_app_popups lists them)"}


def test_uefn_popups_and_save_prompt_with_uefn_closed(rust_store) -> None:
    if not _no_uefn():
        pytest.skip("UEFN is open: these would read or press its dialogs")
    assert same(rust_store, "uefn_popups", {}) == {"ok": True, "popups": [], "count": 0}
    assert same(rust_store, "dismiss_uefn_modal", {}) == {"ok": True, "uefn_windows": 0, "clicked": False, "sent_enter": False, "reason": "no save dialog"}


def test_clipboard_reads_the_tests_own_text(rust_store) -> None:
    from frontend.ui_web.win_clipboard import get_clipboard_text, set_clipboard_text

    kept = get_clipboard_text()
    mine = f"ducky parity é {uuid.uuid4().hex}"
    try:
        assert set_clipboard_text(mine) is not False
        assert same(rust_store, "clipboard_get_text", {}) == {"ok": True, "text": mine}
    finally:
        set_clipboard_text(kept)

"""The window, focus windows and tabs in Rust (``port_window/``): tab ownership matches
``tab_registry.py`` and ``PanelApi.focus_tab``/``claim_tab``; a window's text caret matches
``window_view.text_focus``; focus windows keep their tab groups in Rust; what only the window
can do is sent to it as an event, read here from the backend's own output. No stand-in for a
second program: until 1.2.553 one answered here for a Python window the app no longer had."""

from __future__ import annotations

import json
from typing import Any

import pytest

from .parity_harness import PythonBackend

# Rust's own focus-window calls (``port_window/focus.rs``): any page may make these.
FOCUS = (
    "dock_focus_window_beside_main list_focus_tab_ids notify_focus_tab_active report_focus_window_layout "
    "return_tab_to_main close_focus_window close_all_focus_windows restore_focus_windows close_this_window "
    "is_focus_window focus_window_ready"
).split()
# Only the launcher's own pages make these (over its pipe, never HTTP).
FOCUS_WINDOW_ONLY = [
    "open_focus_window", "open_focus_window_at_point", "open_focus_window_group",
    "adopt_tab_into_this_focus_window", "raise_focus_window", "prepare_focus_window",
]


def _sent_to_the_window(rust, name: str) -> Any:
    """The next ``name`` event the backend sends its window (its output, after the hello)."""
    for _ in range(200):
        line = json.loads(rust.proc.stdout.readline())
        if line.get("t") == "event" and line.get("name") == name:
            return line["data"]
    raise AssertionError(f"the window was never sent {name}")


def _probe(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/port_window/{what}", body)
    assert status == 200, (what, reply)
    return reply


def _result(answer) -> Any:
    status, reply = answer
    assert status == 200 and reply.get("ok") is True, reply
    return reply.get("result")


@pytest.fixture
def registry():
    from frontend.ui_web import tab_registry

    tab_registry._window_tabs.clear()
    tab_registry._tab_claims.clear()
    yield tab_registry
    tab_registry._window_tabs.clear()
    tab_registry._tab_claims.clear()


def test_tab_owners_follow_reports_claims_and_staleness(rust_store, registry):
    import time

    _probe(rust_store, "reset")

    def python_story() -> list:
        registry.report_open_tabs("main", ["chat:a", "file:x", ""])
        registry.report_open_tabs("focus-1", ["chat:b"])
        out = [registry.find_tab_owner("chat:a"), registry.find_tab_owner("chat:a", "main"), registry.find_tab_owner("chat:b")]
        registry.claim_tab("chat:a", "focus-1")
        out += [registry.find_tab_owner("chat:a"), registry.find_tab_owner("chat:a", "focus-1")]
        registry.report_open_tabs("focus-1", ["chat:b"])  # the claimed tab was closed there
        out.append(registry.find_tab_owner("chat:a"))
        registry.report_open_tabs("focus-2", ["chat:c"])
        registry._window_tabs["focus-2"] = (time.time() - 31, {"chat:c"})
        out.append(registry.find_tab_owner("chat:c"))
        registry.drop_window("main")
        out += [registry.find_tab_owner("file:x"), registry.find_tab_owner("nope")]
        return out

    def rust_story() -> list:
        owner = lambda tab, exclude="": _probe(rust_store, "owner", tab_id=tab, exclude=exclude)  # noqa: E731
        _probe(rust_store, "report", window_id="main", tab_ids=["chat:a", "file:x", ""])
        _probe(rust_store, "report", window_id="focus-1", tab_ids=["chat:b"])
        out = [_result(rust_store.call("get_tab_owner", "chat:a")), owner("chat:a", "main"), owner("chat:b")]
        assert _result(rust_store.call("claim_tab", "chat:a", "focus-1")) is None
        out += [owner("chat:a"), owner("chat:a", "focus-1")]
        _probe(rust_store, "report", window_id="focus-1", tab_ids=["chat:b"])
        out.append(owner("chat:a"))
        _probe(rust_store, "report", window_id="focus-2", tab_ids=["chat:c"], age=31)
        out.append(owner("chat:c"))
        _probe(rust_store, "drop", window_id="main")
        out += [owner("file:x"), _result(rust_store.call("get_tab_owner", "nope"))]
        return out

    ours = python_story()
    assert rust_story() == ours
    assert ours == ["main", "", "focus-1", "focus-1", "", "main", "", "", ""]


def test_focus_tab_and_claim_answer_as_python(rust_store, registry, monkeypatch):
    from frontend.ui_web import focus_windows

    python = PythonBackend()
    pushed: list = []
    python.api._push = pushed.append
    python.api._window = None
    monkeypatch.setattr(focus_windows, "raise_window", lambda _wid: None)
    _probe(rust_store, "reset")

    def story(call, report) -> list:
        report("focus-1", ["chat:b"])
        out = [
            _result(call("focus_tab", "chat:b", "main")),
            _result(call("focus_tab", "chat:b", "focus-1")),
            _result(call("focus_tab", "chat:z")),
            _result(call("claim_tab", "chat:z", "")),
            _result(call("get_tab_owner", "chat:z")),
            _result(call("focus_tab", "chat:z", "focus-1")),
        ]
        return out

    ours = story(python.call, registry.report_open_tabs)
    theirs = story(rust_store.call, lambda wid, tabs: _probe(rust_store, "report", window_id=wid, tab_ids=tabs))
    assert theirs == ours
    assert ours[0] == {"ok": True, "window_id": "focus-1"} and ours[1]["ok"] is False and ours[4] == "main"
    assert [p["type"] for p in pushed] == ["tab_focus_request", "tab_claimed", "tab_focus_request"]


def test_a_window_caret_reads_as_python(rust_store):
    from frontend.window_view import text_focus

    for hwnd in ("1", "999999999", "-"):
        assert _result(rust_store.call("window_text_focus", hwnd)) == text_focus(hwnd), hwnd


def test_exit_reaches_the_window_that_ends_ducky(rust_store):
    """Settings > General > Exit, and Force close on a stuck update. From 1.2.534 to 1.2.553
    the call went in a circle, answered yes, and nothing closed."""
    assert _result(rust_store.call("exit_all")) is True
    assert _sent_to_the_window(rust_store, "exit") == {}


def test_window_views_are_rusts_and_list_the_screens_as_python(rust_store):
    """The native app has no desktop shell: a forwarded list reached nobody and the phone
    saw no screens or windows (Dec 2026)."""
    import sys

    from frontend.window_view import list_window_views

    got = _result(rust_store.call("list_window_views"))
    assert isinstance(got, list)
    if sys.platform == "win32":
        screens = [r for r in got if r["kind"] in ("desktop", "monitor")]
        assert screens == [r for r in list_window_views() if r["kind"] in ("desktop", "monitor")]
        assert screens[0]["id"] == "desktop"


def test_reach_matches_pythons_deny_lists(rust_store):
    from frontend.duckyos_account import OFF_PC_DENY, REMOTE_DENY

    status, reaches = rust_store.request("/__rs/api/methods")
    assert status == 200
    ours = ["exit_all", *FOCUS, "claim_tab", "get_tab_owner", "focus_tab", "window_text_focus", "list_window_views"]
    for method in ours:
        assert method not in REMOTE_DENY | OFF_PC_DENY
        assert reaches.get(method) == "anyone", method
    for method in FOCUS_WINDOW_ONLY:
        assert method in REMOTE_DENY
        assert reaches.get(method) == "window", method


def test_focus_windows_keep_their_tab_groups(rust_store):
    """``focus_windows.py``'s groups: restore, close a tab, hand one back, close them all."""

    def call(method: str, *args: Any) -> Any:
        return _result(rust_store.call(method, *args))

    call("close_all_focus_windows")
    call("restore_focus_windows", [{"birthTabId": "file:b", "tabIds": ["chat:a", "file:b", "terminal:t"], "titles": {"chat:a": "A"}}])
    assert call("list_focus_tab_ids") == ["file:b", "chat:a", "terminal:t"]
    assert call("return_tab_to_main", "terminal:t", "T", "") is False
    assert call("return_tab_to_main", "chat:a", "A", "focus-other") is False
    assert call("return_tab_to_main", "chat:a", "A", "") is True
    assert call("close_focus_window", "file:b", "", "") is None
    assert call("list_focus_tab_ids") == ["terminal:t"]
    assert (call("is_focus_window"), call("dock_focus_window_beside_main")) == (False, None)
    assert call("focus_window_ready", "no-such-window", "hooks") is None
    call("close_all_focus_windows")
    assert call("list_focus_tab_ids") == []

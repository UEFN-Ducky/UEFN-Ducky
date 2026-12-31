"""The window, focus windows and tabs in Rust (``port_window/``): tab ownership and
claims; a window's text caret; focus windows keep their tab groups; what only the window can do is sent to it as an event, read here from the backend's own output. No stand-in for a
second program: until 1.2.553 one answered here for a Python window the app no longer had."""

from __future__ import annotations

import json
from typing import Any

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


def test_tab_owners_follow_reports_claims_and_staleness(rust_store):
    owner = lambda tab, exclude="": _probe(rust_store, "owner", tab_id=tab, exclude=exclude)  # noqa: E731
    _probe(rust_store, "reset")
    _probe(rust_store, "report", window_id="main", tab_ids=["chat:a", "file:x", ""])
    _probe(rust_store, "report", window_id="focus-1", tab_ids=["chat:b"])
    assert [_result(rust_store.call("get_tab_owner", "chat:a")), owner("chat:a", "main"), owner("chat:b")] == ["main", "", "focus-1"]
    assert _result(rust_store.call("claim_tab", "chat:a", "focus-1")) is None
    assert [owner("chat:a"), owner("chat:a", "focus-1")] == ["focus-1", ""]
    _probe(rust_store, "report", window_id="focus-1", tab_ids=["chat:b"])  # the claimed tab was closed there
    assert owner("chat:a") == "main"
    _probe(rust_store, "report", window_id="focus-2", tab_ids=["chat:c"], age=31)
    assert owner("chat:c") == ""
    _probe(rust_store, "drop", window_id="main")
    assert [owner("file:x"), _result(rust_store.call("get_tab_owner", "nope"))] == ["", ""]


def test_focus_tab_and_claim(rust_store):
    _probe(rust_store, "reset")
    _probe(rust_store, "report", window_id="focus-1", tab_ids=["chat:b"])
    call = lambda method, *args: _result(rust_store.call(method, *args))  # noqa: E731
    assert call("focus_tab", "chat:b", "main") == {"ok": True, "window_id": "focus-1"}
    assert call("focus_tab", "chat:b", "focus-1")["ok"] is False
    assert call("focus_tab", "chat:z")["ok"] is False
    call("claim_tab", "chat:z", "")
    assert call("get_tab_owner", "chat:z") == "main"
    assert call("focus_tab", "chat:z", "focus-1") == {"ok": True, "window_id": "main"}


def test_no_caret_in_a_window_that_is_none(rust_store):
    for hwnd in ("1", "999999999", "-"):
        assert _result(rust_store.call("window_text_focus", hwnd)) is False, hwnd


def test_exit_reaches_the_window_that_ends_ducky(rust_store):
    """Settings > General > Exit, and Force close on a stuck update. From 1.2.534 to 1.2.553
    the call went in a circle, answered yes, and nothing closed."""
    assert _result(rust_store.call("exit_all")) is True
    assert _sent_to_the_window(rust_store, "exit") == {}


def test_window_views_list_the_screens(rust_store):
    """The native app has no desktop shell: a forwarded list reached nobody and the phone
    saw no screens or windows (Dec 2026)."""
    import sys

    got = _result(rust_store.call("list_window_views"))
    assert isinstance(got, list)
    if sys.platform == "win32":
        assert got[0] == {"id": "desktop", "title": "Entire desktop", "kind": "desktop"}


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

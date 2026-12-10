"""Browser panes the Windows launcher hosts: ``browser_overlay`` asks the window's page for them.

Dec 10 2026: with the Browser tab open, browser_status said 0 panes and the Apps menu's Open
never showed its page. The panes had moved into the launcher; Python still looked in itself."""

from __future__ import annotations

import types

import pytest

from frontend.native_host import launcher_panes as lp
from frontend.ui_web import browser_overlay as bo

TAB = "plugin:browser:browser"
LOCAL, MAIL = f"{TAB}::t1", f"{TAB}::t2"
PANES = [
    {"pane_id": LOCAL, "url": "http://localhost:5199/", "ready": True, "visible": False},
    {"pane_id": MAIL, "url": "https://mail.google.com/", "ready": True, "visible": True},
]


@pytest.fixture
def asked(monkeypatch) -> list[tuple[str, list]]:
    """The launcher behind the window's page: what it was asked, as (page method, arguments)."""
    calls: list[tuple[str, list]] = []

    def panel_rpc(method: str, params: dict | None = None, *, timeout: float = 30.0) -> dict:
        assert method == "browser_pane"
        fn, args = params["fn"], params["args"]
        calls.append((fn, args))
        if fn == "browser_pane_list":
            return {"ok": True, "panes": PANES}
        if fn == "browser_pane_state":
            pane = next((p for p in PANES if p["pane_id"] == args[0]), None)
            return {"ok": True, **pane} if pane else {"ok": False, "error": "pane not open"}
        if args[1:2] == ["devtools"]:
            return {"ok": True, "reply": {"result": {"value": 4}}}
        return {"ok": True}

    monkeypatch.setattr("backend.panel.rpc.panel_rpc", panel_rpc)
    monkeypatch.setattr(bo, "agent_sites", lambda: [])
    return calls


def test_the_launchers_panes_are_listed_and_picked(asked) -> None:
    assert [p["pane_id"] for p in lp.list_panes()] == [LOCAL, MAIL]
    assert lp.pick_pane_id() == MAIL  # the page tab on screen
    assert lp.pick_pane_id(TAB, allow_fallback=False) == MAIL
    assert lp.pick_pane_id(LOCAL) == LOCAL
    # The tab Ducky just opened has no page yet: no other tab's pane stands in for it.
    assert lp.pick_pane_id("plugin:browser:browser#2", allow_fallback=False) == ""
    assert lp.get_state(LOCAL)["url"] == "http://localhost:5199/"


def test_a_page_goes_where_it_is_sent(asked) -> None:
    assert lp.navigate(LOCAL, "localhost:49386") == {"ok": True}
    assert lp.command(LOCAL, " Reload ") == {"ok": True}
    assert lp.render_behind(LOCAL, 90) == {"ok": True}
    assert asked[-3:] == [
        ("browser_pane_navigate", [LOCAL, "localhost:49386"]),
        ("browser_pane_command", [LOCAL, "reload"]),
        ("browser_pane_command", [LOCAL, "behind", 90.0]),
    ]


def test_scripts_and_devtools_run_only_on_pages_agents_may_use(asked) -> None:
    assert lp.evaluate(LOCAL, "2 + 2") == {"ok": True, "value": 4}
    script = {"expression": "2 + 2", "awaitPromise": True, "returnByValue": True}
    assert asked[-1] == ("browser_pane_command", [LOCAL, "devtools", {"method": "Runtime.evaluate", "params": script}])

    del asked[:]
    assert "only runs" in lp.devtools(MAIL, "Page.captureScreenshot")["error"]  # a site the person uses
    assert lp.devtools("gone", "Input.insertText")["error"] == "pane not open"
    assert "unknown command" in lp.command(LOCAL, "devtools")["error"]  # not by the command door either
    assert all(fn == "browser_pane_state" for fn, _ in asked)


def test_a_tab_ask_reaches_the_browser_tabs_page_as_an_event(monkeypatch) -> None:
    pushed: list[dict] = []
    monkeypatch.setattr("frontend.ui_web.agent_turns.push.push_ui_event", pushed.append)
    assert lp.push_tab_command(TAB, "new", url="https://example.com", tab="a1") == {"ok": True}
    assert pushed == [{"type": "browser_tab_command", "pane_id": TAB, "action": "new",
                       "url": "https://example.com", "tab": "a1"}]


def test_a_closed_window_is_said_plainly(monkeypatch) -> None:
    monkeypatch.setattr("backend.panel.rpc.panel_rpc", lambda *a, **k: {"error": "panel not open"})
    assert lp.get_state(LOCAL) == {"ok": False, "error": "Ducky's window isn't open"}
    assert lp.list_panes() == [] and lp.pick_pane_id() == ""
    assert lp.devtools(LOCAL, "Page.captureScreenshot")["error"] == "Ducky's window isn't open"
    monkeypatch.setattr("backend.panel.rpc.panel_rpc", lambda *a, **k: {"error": "timeout", "timed_out": True})
    assert lp.navigate(LOCAL, "example.com") == {"ok": False, "error": "Ducky's window didn't answer"}


def test_the_launcher_is_asked_only_by_a_process_that_hosts_no_pane(monkeypatch) -> None:
    fake = types.SimpleNamespace(_main_window=None, _panes={})
    for name in lp._NAMES:
        setattr(fake, name, lambda *a, _name=name, **k: f"own {_name}")
    monkeypatch.setattr(lp, "_bo", lambda: fake)
    monkeypatch.setattr("backend.panel.rpc.panel_rpc", lambda *a, **k: {"ok": True, "panes": PANES})
    lp.install(fake)
    assert set(fake._webview2) == set(lp._NAMES)  # the originals, for browser_overlay's own tests
    assert [p["pane_id"] for p in fake.list_panes()] == [LOCAL, MAIL]
    fake._panes["p"] = object()  # a pane of its own (the Python window, a test with fakes)
    assert fake.list_panes() == "own list_panes"
    fake._panes.clear()
    fake._main_window = object()
    assert fake.get_state("p") == "own get_state"
    lp.install(fake)  # a second import: still the same originals underneath
    assert fake.get_state("p") == "own get_state"


def test_browser_overlay_is_wired_on_windows() -> None:
    import sys

    wired = getattr(bo.list_panes, "__wrapped__", None) is not None
    assert wired == (sys.platform == "win32")

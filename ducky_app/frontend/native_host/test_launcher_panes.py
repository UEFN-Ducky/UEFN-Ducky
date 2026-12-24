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


def test_a_saved_login_is_used_by_its_id_only(asked) -> None:
    assert lp.saved_logins() == {"ok": True}
    assert lp.sign_in(f" {LOCAL} ", "a1") == {"ok": True}
    assert asked == [("browser_pane_command", ["", "accounts"]), ("browser_pane_command", [LOCAL, "sign_in", "a1"])]


def test_devtools_follows_the_launchers_word_for_the_page(asked, monkeypatch) -> None:
    # The person let agents use the mail page; the address rule alone would refuse it.
    monkeypatch.setitem(PANES[1], "agents", True)
    monkeypatch.setitem(PANES[0], "agents", False)
    assert lp.devtools(MAIL, "Page.captureScreenshot")["ok"] is True
    refused = lp.devtools(LOCAL, "Page.captureScreenshot")  # localhost, yet not allowed
    assert refused == {"ok": False, "error": "DevTools only runs on sites the person lets agents use"}
    assert [fn for fn, _ in asked] == ["browser_pane_state", "browser_pane_command", "browser_pane_state"]


class Sites:
    """The backend's site list behind the window's page; ``answers`` play one list reply per poll."""

    def __init__(self, monkeypatch, answers: list[dict]) -> None:
        self.calls: list[dict] = []
        self.answers = answers
        self.slept = 0
        monkeypatch.setattr("backend.panel.rpc.panel_rpc", self.rpc)
        monkeypatch.setattr(lp.time, "sleep", self.sleep)

    def rpc(self, method: str, params: dict | None = None, *, timeout: float = 30.0) -> dict:
        assert method == "browser_sites"
        self.calls.append(params)
        if params["action"] == "list":
            return self.answers.pop(0) if len(self.answers) > 1 else self.answers[0]
        return {"ok": True, "pending": True} if params["action"] == "ask" else {"ok": True}

    def sleep(self, seconds: float) -> None:
        assert seconds == 1.0
        self.slept += 1


def _listed(sites: list[str], pending: list[str], all_until: float = 0) -> dict:
    return {"ok": True, "all_until": all_until, "sites": [{"host": h, "at": 1, "chat": ""} for h in sites], "pending": pending}


def test_ask_site_waits_for_the_persons_yes(monkeypatch) -> None:
    sites = Sites(monkeypatch, [_listed([], ["example.com"]), _listed([], ["example.com"]), _listed(["example.com"], [])])
    # The backend drops "www.": waiting for it under that name would end before the person answers.
    assert lp.ask_site(" www.Example.com. ", "c1") == ""
    assert sites.calls[0] == {"action": "ask", "host": "example.com", "conv_id": "c1"}
    assert sites.slept == 2  # polled every second while the box was up


def test_a_site_below_an_allowed_one_is_allowed(monkeypatch) -> None:
    Sites(monkeypatch, [_listed(["example.com"], [])])
    assert lp.ask_site("docs.example.com", "c1") == ""
    assert "didn't let agents use notexample.com" in lp.ask_site("notexample.com", "c1")


def test_ask_site_says_no_when_the_person_did(monkeypatch) -> None:
    Sites(monkeypatch, [_listed([], ["example.com"]), _listed(["other.com"], [])])
    assert lp.ask_site("example.com").startswith("The person didn't let agents use example.com.")


def test_a_question_that_cant_be_put_up_says_why(monkeypatch) -> None:
    why = "Sign in to Ducky to let agents use sites."
    monkeypatch.setattr("backend.panel.rpc.panel_rpc", lambda *a, **k: {"ok": False, "error": why})
    assert lp.ask_site("example.com", "c1") == why


def test_ask_site_ends_when_the_window_is_gone(monkeypatch) -> None:
    sites = Sites(monkeypatch, [_listed([], ["example.com"]), {"error": "timeout"}, {"error": "panel not open"}])
    assert lp.ask_site("example.com") == "Ducky's window isn't open"
    assert sites.slept == 2  # a late answer is waited out; a closed window is not


def test_agent_sites_and_remove_site(monkeypatch) -> None:
    import time

    sites = Sites(monkeypatch, [_listed(["a.com", "b.com"], ["c.com"])])
    assert lp.agent_sites() == ["a.com", "b.com"]
    sites.answers = [_listed(["a.com"], [], all_until=time.time() + 600)]
    assert lp.agent_sites() == ["*"]
    sites.answers = [_listed(["a.com"], [], all_until=(time.time() + 600) * 1000)]  # milliseconds too
    assert lp.agent_sites() == ["*"]
    assert lp.remove_site("A.com") == "" and sites.calls[-1] == {"action": "remove", "host": "a.com"}
    monkeypatch.setattr("backend.panel.rpc.panel_rpc", lambda *a, **k: {"error": "panel not open"})
    assert lp.remove_site("a.com") == "Ducky's window isn't open"
    assert lp.agent_sites() == []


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

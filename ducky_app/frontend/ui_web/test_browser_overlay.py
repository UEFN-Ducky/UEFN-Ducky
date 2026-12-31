"""The Browser's page tabs: address rules, and the asks that reach the launcher's panes.

Dec 10 2026: with the Browser tab open, browser_status said 0 panes and the Apps menu's Open
never showed its page. The panes had moved into the launcher; Python still looked in itself."""

from __future__ import annotations

import json
import time
from pathlib import Path
from unittest.mock import patch

import pytest

from frontend.ui_web import browser_overlay as bo
from frontend.ui_web.panel_httpd import PANEL_UI_HTTP_PORT

TAB = "plugin:browser:browser"
LOCAL, MAIL = f"{TAB}::t1", f"{TAB}::t2"
PANES = [
    {"pane_id": LOCAL, "url": "http://localhost:5199/", "ready": True, "visible": False},
    {"pane_id": MAIL, "url": "https://mail.google.com/", "ready": True, "visible": True},
]


def test_normalize_url() -> None:
    assert bo.normalize_url("") == ""
    assert bo.normalize_url("  ") == ""
    assert bo.normalize_url("https://duckduckgo.com") == "https://duckduckgo.com"
    assert bo.normalize_url("http://example.com/path") == "http://example.com/path"
    assert bo.normalize_url("about:blank") == "about:blank"
    assert bo.normalize_url("duckduckgo.com") == "https://duckduckgo.com"
    assert bo.normalize_url("not a url") == ""
    assert bo.normalize_url("no dots here") == ""


def test_is_app_ui_url() -> None:
    assert bo.is_app_ui_url(f"http://127.0.0.1:{PANEL_UI_HTTP_PORT}/")
    assert bo.is_app_ui_url(f"http://localhost:{PANEL_UI_HTTP_PORT}/plugin-ui/browser/")
    assert bo.is_app_ui_url("http://127.0.0.1:5173/")
    assert not bo.is_app_ui_url("https://duckduckgo.com")
    assert not bo.is_app_ui_url("http://example.com:5173/")
    with patch.object(bo, "urlparse", side_effect=RuntimeError("boom")):
        assert not bo.is_app_ui_url("http://127.0.0.1:1/")


def test_scripts_only_on_pages_agents_may_use(monkeypatch) -> None:
    """No script or capture on a signed-in site (Gmail, X) until the person allows it."""
    monkeypatch.setattr(bo, "agent_sites", lambda: [])
    for url in ("https://mail.google.com/", "https://x.com/home", "https://evilyoutube.com/",
                f"http://127.0.0.1:{PANEL_UI_HTTP_PORT}/", "about:blank", ""):
        assert not bo.script_allowed(url), url
    assert bo.script_allowed("https://consent.youtube.com/m")
    assert bo.script_allowed("http://localhost:3000/")
    monkeypatch.setattr(bo, "agent_sites", lambda: ["x.com"])
    assert bo.script_allowed("https://x.com/home") and not bo.script_allowed("https://mail.google.com/")
    assert bo.site_of("https://www.x.com/home") == "x.com"
    monkeypatch.setattr(bo, "agent_sites", lambda: ["*"])
    assert bo.script_allowed("https://www.linkedin.com/feed/")
    assert not bo.script_allowed("https://accounts.google.com/signin")  # account pages stay the person's
    assert not bo.script_allowed("https://myaccount.google.com/security")
    assert not bo.script_allowed(f"http://127.0.0.1:{PANEL_UI_HTTP_PORT}/")  # never Ducky's own UI


def test_account_and_payment_pages_are_the_persons_only() -> None:
    """The launcher's own check (api/browser_sites.rs) runs the same table."""
    table = json.loads(Path(__file__).with_name("test_browser_never_hosts.json").read_text(encoding="utf-8"))
    assert {url: bo.sensitive_site(url) for url in table} == table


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
    assert [p["pane_id"] for p in bo.list_panes()] == [LOCAL, MAIL]
    assert bo.pick_pane_id() == MAIL  # the page tab on screen
    assert bo.pick_pane_id(TAB, allow_fallback=False) == MAIL
    assert bo.pick_pane_id(LOCAL) == LOCAL
    # The tab Ducky just opened has no page yet: no other tab's pane stands in for it.
    assert bo.pick_pane_id("plugin:browser:browser#2", allow_fallback=False) == ""
    assert bo.get_state(LOCAL)["url"] == "http://localhost:5199/"


def test_a_page_goes_where_it_is_sent(asked) -> None:
    assert bo.navigate(LOCAL, "localhost:49386") == {"ok": True}
    assert bo.command(LOCAL, " Reload ") == {"ok": True}
    assert bo.render_behind(LOCAL, 90) == {"ok": True}
    assert bo.close_pane(f" {LOCAL} ") == {"ok": True}
    assert asked[-4:] == [
        ("browser_pane_navigate", [LOCAL, "localhost:49386"]),
        ("browser_pane_command", [LOCAL, "reload"]),
        ("browser_pane_command", [LOCAL, "behind", 90.0]),
        ("browser_pane_close", [LOCAL]),
    ]


def test_scripts_and_devtools_run_only_on_pages_agents_may_use(asked) -> None:
    assert bo.evaluate(LOCAL, "2 + 2") == {"ok": True, "value": 4}
    script = {"expression": "2 + 2", "awaitPromise": True, "returnByValue": True}
    assert asked[-1] == ("browser_pane_command", [LOCAL, "devtools", {"method": "Runtime.evaluate", "params": script}])

    del asked[:]
    assert "only runs" in bo.devtools(MAIL, "Page.captureScreenshot")["error"]  # a site the person uses
    assert bo.devtools("gone", "Input.insertText")["error"] == "pane not open"
    assert "unknown command" in bo.command(LOCAL, "devtools")["error"]  # not by the command door either
    assert all(fn == "browser_pane_state" for fn, _ in asked)


def test_a_saved_login_is_used_by_its_id_only(asked) -> None:
    assert bo.saved_logins() == {"ok": True}
    assert bo.sign_in(f" {LOCAL} ", "a1") == {"ok": True}
    assert asked == [("browser_pane_command", ["", "accounts"]), ("browser_pane_command", [LOCAL, "sign_in", "a1"])]


def test_devtools_follows_the_launchers_word_for_the_page(asked, monkeypatch) -> None:
    # The person let agents use the mail page; the address rule alone would refuse it.
    monkeypatch.setitem(PANES[1], "agents", True)
    monkeypatch.setitem(PANES[0], "agents", False)
    assert bo.devtools(MAIL, "Page.captureScreenshot")["ok"] is True
    refused = bo.devtools(LOCAL, "Page.captureScreenshot")  # localhost, yet not allowed
    assert refused == {"ok": False, "error": "DevTools only runs on sites the person lets agents use"}
    assert [fn for fn, _ in asked] == ["browser_pane_state", "browser_pane_command", "browser_pane_state"]


class Sites:
    """The backend's site list behind the window's page; ``answers`` play one list reply per poll."""

    def __init__(self, monkeypatch, answers: list[dict]) -> None:
        self.calls: list[dict] = []
        self.answers = answers
        self.slept = 0
        monkeypatch.setattr("backend.panel.rpc.panel_rpc", self.rpc)
        monkeypatch.setattr(bo.time, "sleep", self.sleep)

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
    assert bo.ask_site(" www.Example.com. ", "c1") == ""
    assert sites.calls[0] == {"action": "ask", "host": "example.com", "conv_id": "c1"}
    assert sites.slept == 2  # polled every second while the box was up


def test_a_site_below_an_allowed_one_is_allowed(monkeypatch) -> None:
    Sites(monkeypatch, [_listed(["example.com"], [])])
    assert bo.ask_site("docs.example.com", "c1") == ""
    assert "didn't let agents use notexample.com" in bo.ask_site("notexample.com", "c1")


def test_ask_site_says_no_when_the_person_did(monkeypatch) -> None:
    Sites(monkeypatch, [_listed([], ["example.com"]), _listed(["other.com"], [])])
    assert bo.ask_site("example.com").startswith("The person didn't let agents use example.com.")


def test_a_question_that_cant_be_put_up_says_why(monkeypatch) -> None:
    why = "Sign in to Ducky to let agents use sites."
    monkeypatch.setattr("backend.panel.rpc.panel_rpc", lambda *a, **k: {"ok": False, "error": why})
    assert bo.ask_site("example.com", "c1") == why


def test_ask_site_ends_when_the_window_is_gone(monkeypatch) -> None:
    sites = Sites(monkeypatch, [_listed([], ["example.com"]), {"error": "timeout"}, {"error": "panel not open"}])
    assert bo.ask_site("example.com") == "Ducky's window isn't open"
    assert sites.slept == 2  # a late answer is waited out; a closed window is not


def test_agent_sites_and_remove_site(monkeypatch) -> None:
    sites = Sites(monkeypatch, [_listed(["a.com", "b.com"], ["c.com"])])
    assert bo.agent_sites() == ["a.com", "b.com"]
    sites.answers = [_listed(["a.com"], [], all_until=time.time() + 600)]
    assert bo.agent_sites() == ["*"]
    sites.answers = [_listed(["a.com"], [], all_until=(time.time() + 600) * 1000)]  # milliseconds too
    assert bo.agent_sites() == ["*"]
    assert bo.remove_site("A.com") == "" and sites.calls[-1] == {"action": "remove", "host": "a.com"}
    monkeypatch.setattr("backend.panel.rpc.panel_rpc", lambda *a, **k: {"error": "panel not open"})
    assert bo.remove_site("a.com") == "Ducky's window isn't open"
    assert bo.agent_sites() == []


def test_a_tab_ask_reaches_the_browser_tabs_page_as_an_event(monkeypatch) -> None:
    pushed: list[dict] = []
    monkeypatch.setattr("frontend.ui_web.agent_turns.push.push_ui_event", pushed.append)
    assert bo.push_tab_command(TAB, "new", url="https://example.com", tab="a1") == {"ok": True}
    assert pushed == [{"type": "browser_tab_command", "pane_id": TAB, "action": "new",
                       "url": "https://example.com", "tab": "a1"}]


def test_a_closed_window_is_said_plainly(monkeypatch) -> None:
    monkeypatch.setattr("backend.panel.rpc.panel_rpc", lambda *a, **k: {"error": "panel not open"})
    assert bo.get_state(LOCAL) == {"ok": False, "error": "Ducky's window isn't open"}
    assert bo.list_panes() == [] and bo.pick_pane_id() == ""
    assert bo.devtools(LOCAL, "Page.captureScreenshot")["error"] == "Ducky's window isn't open"
    cdp = bo.cdp_info()
    assert cdp["cdp_enabled"] is False and cdp["hint"] == "Ducky's window isn't open"
    monkeypatch.setattr("backend.panel.rpc.panel_rpc", lambda *a, **k: {"error": "timeout", "timed_out": True})
    assert bo.navigate(LOCAL, "example.com") == {"ok": False, "error": "Ducky's window didn't answer"}

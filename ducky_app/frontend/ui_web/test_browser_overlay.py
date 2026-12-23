"""Self-check: browser overlay URL policy + bounds scale guard."""

from __future__ import annotations

from unittest.mock import patch

import pytest


@pytest.fixture(autouse=True)
def _webview2_host(monkeypatch) -> None:
    """These tests drive the WebView2 host with fakes. On Linux gtk_panes put the WebKitGTK
    host in its place (tested in native_host/test_pane_host_linux.py): put WebView2 back."""
    from frontend.ui_web import browser_overlay as bo

    for name, fn in getattr(bo, "_webview2", {}).items():
        monkeypatch.setattr(bo, name, fn)


def test_linux_host_refuses_scripts_and_devtools_on_sites_the_person_uses(monkeypatch) -> None:
    """The WebKitGTK host keeps the Windows refusals; they come before any GTK call."""
    from frontend.native_host import gtk_panes
    from frontend.ui_web import browser_overlay as bo

    monkeypatch.setattr(bo, "agent_sites", lambda: [])
    monkeypatch.setitem(bo._panes, "ev", bo._Pane(pane_id="ev", window=None, control=object(), ready=True,
                                                  url="https://mail.google.com/"))
    assert "only run" in gtk_panes.evaluate("ev", "document.cookie")["error"]
    assert "only run" in gtk_panes.devtools("ev", "Page.captureScreenshot")["error"]
    assert gtk_panes.devtools("missing", "Input.insertText")["error"] == "pane not open"


def test_normalize_url() -> None:
    from frontend.ui_web.browser_overlay import normalize_url

    assert normalize_url("") == ""
    assert normalize_url("  ") == ""
    assert normalize_url("https://duckduckgo.com") == "https://duckduckgo.com"
    assert normalize_url("http://example.com/path") == "http://example.com/path"
    assert normalize_url("about:blank") == "about:blank"
    assert normalize_url("duckduckgo.com") == "https://duckduckgo.com"
    assert normalize_url("not a url") == ""
    assert normalize_url("no dots here") == ""


def test_is_app_ui_url_panel_port() -> None:
    from frontend.ui_web.browser_overlay import is_app_ui_url
    from frontend.ui_web.panel_httpd import PANEL_UI_HTTP_PORT

    assert is_app_ui_url(f"http://127.0.0.1:{PANEL_UI_HTTP_PORT}/")
    assert is_app_ui_url(f"http://localhost:{PANEL_UI_HTTP_PORT}/plugin-ui/browser/")
    assert is_app_ui_url("http://127.0.0.1:5173/")
    assert is_app_ui_url("http://localhost:5173/vite/")
    assert not is_app_ui_url("https://duckduckgo.com")
    assert not is_app_ui_url("http://example.com:5173/")


def test_is_app_ui_url_fallback_port() -> None:
    from frontend.ui_web import browser_overlay as bo

    with patch.object(bo, "urlparse", side_effect=RuntimeError("boom")):
        assert not bo.is_app_ui_url("http://127.0.0.1:1/")


def test_sane_scale_rejects_bad_values() -> None:
    from frontend.ui_web.browser_overlay import sane_scale

    assert sane_scale(1.0, 1.0) == (1.0, 1.0)
    assert sane_scale(0.5, 0.5) == (0.5, 0.5)
    assert sane_scale(2.0, 2.0) == (2.0, 2.0)
    assert sane_scale(0.1, 0.1) == (1.0, 1.0)
    assert sane_scale(5.0, 5.0) == (1.0, 1.0)
    assert sane_scale(1.0, 2.0) == (1.0, 1.0)


def test_is_allowed_url_blocks_app_ui() -> None:
    from frontend.ui_web.browser_overlay import _is_allowed_url
    from frontend.ui_web.panel_httpd import PANEL_UI_HTTP_PORT

    assert _is_allowed_url("https://duckduckgo.com")
    assert _is_allowed_url("http://example.com")
    assert _is_allowed_url("about:blank")
    assert not _is_allowed_url(f"http://127.0.0.1:{PANEL_UI_HTTP_PORT}/")
    assert not _is_allowed_url("http://localhost:5173/")
    assert not _is_allowed_url("file:///etc/passwd")
    assert not _is_allowed_url("javascript:alert(1)")


def test_await_cookie_task_never_blocks_on_hang() -> None:
    """Padlock used to GetResult() on the UI thread and deadlocked → bridge timeout."""
    import time

    from frontend.ui_web.browser_overlay import _await_cookie_task

    class _HangTask:
        @property
        def Result(self) -> None:
            time.sleep(10)
            return None

    t0 = time.perf_counter()
    rows, err = _await_cookie_task(_HangTask(), timeout_s=0.2)
    elapsed = time.perf_counter() - t0
    assert rows == []
    assert "timed out" in err
    assert elapsed < 2.0


def test_cookie_rows_skips_bad_entries() -> None:
    from frontend.ui_web.browser_overlay import _cookie_rows

    class _C:
        def __init__(self, name: str, domain: str = ".example.com") -> None:
            self.Name = name
            self.Domain = domain
            self.Path = "/"
            self.IsSecure = True
            self.IsHttpOnly = False
            self.IsSession = True

    class _Bad:
        @property
        def Name(self) -> str:
            raise RuntimeError("boom")

    rows = _cookie_rows([_C("a"), _Bad(), _C("b", ".x.test")])
    assert [r["name"] for r in rows] == ["a", "b"]
    assert rows[0]["secure"] is True


def test_hide_all_panes_empty() -> None:
    from frontend.ui_web.browser_overlay import hide_all_panes

    assert hide_all_panes() == {"ok": True, "hidden": 0}


def test_cdp_off_by_default_and_no_pref_turns_it_on(monkeypatch, tmp_path) -> None:
    from frontend.ui_web import browser_overlay as bo

    monkeypatch.delenv("UEFN_DUCKY_BROWSER_CDP", raising=False)
    monkeypatch.setattr("backend.skills.discovery.appdata_dir", lambda: tmp_path)
    monkeypatch.setattr(
        "frontend.ui_web.plugin_host_api.prefs_plugin_get",
        lambda _pid: {"enableCdp": True},
    )
    assert bo.cdp_enabled() is False
    assert bo.additional_browser_arguments() == ""
    assert bo.runtime_info()["cdp_enabled"] is False


def test_a_written_agent_sites_pref_changes_nothing(monkeypatch) -> None:
    """Any plugin can write prefs: only the launcher's list lets agents use a site."""
    from frontend.ui_web import browser_overlay as bo

    monkeypatch.setattr(
        "frontend.ui_web.plugin_host_api.prefs_plugin_get",
        lambda _pid: {"agentSites": "*"},
    )
    # On Windows these names ask the launcher; here this process's own answers count.
    own = {name: getattr(bo, "_webview2", {}).get(name, getattr(bo, name))
           for name in ("agent_sites", "ask_site", "remove_site")}
    assert own["agent_sites"]() == []
    monkeypatch.setattr(bo, "agent_sites", own["agent_sites"])
    assert not bo.script_allowed("https://x.com/home")
    assert bo.script_allowed("https://www.youtube.com/watch?v=1")
    assert own["ask_site"]("x.com", "chat-1") == "The Browser needs Windows for now"
    assert own["remove_site"]("x.com") == "The Browser needs Windows for now"


def test_pages_hosted_here_are_private_in_a_folder_without_logins(monkeypatch, tmp_path) -> None:
    from frontend.ui_web import browser_overlay as bo

    monkeypatch.setattr("backend.skills.discovery.appdata_dir", lambda: tmp_path)
    monkeypatch.setattr(
        "frontend.ui_web.plugin_host_api.prefs_plugin_get",
        lambda _pid: {"keepLogins": True},
    )
    assert bo.user_data_dir() == str(tmp_path / "webview2_browser_private")
    assert not hasattr(bo, "profile_mode") and not hasattr(bo, "_mode")
    info = bo.runtime_info()
    assert info["logins"] == "private"
    assert "Logins kept in memory only (InPrivate), nothing written to disk" in info["protections"]


def test_cdp_enabled_via_env(monkeypatch) -> None:
    from frontend.ui_web import browser_overlay as bo

    monkeypatch.setenv("UEFN_DUCKY_BROWSER_CDP", "1")
    assert bo.cdp_enabled() is True
    assert "remote-debugging-port=0" in bo.additional_browser_arguments()


def test_clear_refuses_disk_wipe_while_profile_locked(monkeypatch) -> None:
    """MCP clear while WebView2 holds Cookies was freezing the WinForms UI."""
    from frontend.ui_web import browser_overlay as bo

    _reset_overlay_env_state(bo)
    monkeypatch.setattr(bo, "profile_locked", lambda: True)
    try:
        res = bo.clear_browsing_data("cookies")
        assert res["ok"] is False
        assert "locked" in (res.get("error") or "").lower()
    finally:
        _reset_overlay_env_state(bo)


def test_ui_sync_times_out_instead_of_deadlock() -> None:
    import time

    from frontend.ui_web.browser_overlay import _ui_sync

    class _Native:
        InvokeRequired = True

        def BeginInvoke(self, _action) -> None:
            # Never run the action — simulates a wedged UI pump.
            return None

    class _Window:
        native = _Native()

    t0 = time.perf_counter()
    try:
        _ui_sync(_Window(), lambda: "ok", timeout_s=0.2)
        raise AssertionError("expected timeout")
    except RuntimeError as exc:
        assert "timed out" in str(exc).lower()
    assert time.perf_counter() - t0 < 2.0


def _reset_overlay_env_state(bo) -> None:
    bo._shared_env = None
    bo._pending_env_panes.clear()
    bo._panes.clear()
    bo._env_bootstrap_started = False
    bo._ensure_inflight = False
    bo._ensure_owner = None


def test_second_pane_queues_while_first_boots() -> None:
    """Two WebView2s on one UserDataFolder without a shared Environment freeze WinForms."""
    from frontend.ui_web import browser_overlay as bo

    class _FakeWindow:
        native = None

    first = bo._Pane(pane_id="a", window=_FakeWindow(), control=object(), ready=False)
    second = bo._Pane(pane_id="b", window=_FakeWindow())
    _reset_overlay_env_state(bo)
    bo._panes["a"] = first
    bo._panes["b"] = second
    try:
        bo._create_control(second)
        assert second.control is None
        assert second in bo._pending_env_panes
    finally:
        _reset_overlay_env_state(bo)


def test_second_pane_queues_while_first_ready_without_env() -> None:
    """Ready sibling still owns the profile — never open CreationProperties again."""
    from frontend.ui_web import browser_overlay as bo

    class _FakeWindow:
        native = None

    first = bo._Pane(pane_id="a", window=_FakeWindow(), control=object(), ready=True)
    second = bo._Pane(pane_id="b", window=_FakeWindow())
    _reset_overlay_env_state(bo)
    bo._panes["a"] = first
    bo._panes["b"] = second
    try:
        bo._create_control(second)
        assert second.control is None
        assert second in bo._pending_env_panes
    finally:
        _reset_overlay_env_state(bo)


def test_second_pane_queues_while_ensure_inflight() -> None:
    """Serialize EnsureCoreWebView2Async even when Environment is already shared."""
    from frontend.ui_web import browser_overlay as bo

    class _FakeWindow:
        native = None

    second = bo._Pane(pane_id="b", window=_FakeWindow())
    _reset_overlay_env_state(bo)
    bo._shared_env = object()
    bo._ensure_inflight = True
    bo._panes["b"] = second
    try:
        bo._create_control(second)
        assert second.control is None
        assert second in bo._pending_env_panes
    finally:
        _reset_overlay_env_state(bo)


def _ui_window():
    from types import SimpleNamespace

    return SimpleNamespace(native=SimpleNamespace(InvokeRequired=False, Controls=SimpleNamespace(Remove=lambda c: None)))


def test_closing_a_starting_pane_frees_the_slot(monkeypatch) -> None:
    """A tab closed while its WebView2 started never fires on_init: the slot stayed taken and
    every later tab sat on 'Connecting to the browser pane…' for the rest of the run."""
    from types import SimpleNamespace

    from frontend.ui_web import browser_overlay as bo

    started: list = []
    monkeypatch.setattr(bo, "_create_control", started.append)
    win = _ui_window()
    _reset_overlay_env_state(bo)
    first = bo._Pane(pane_id="a", window=win, control=SimpleNamespace(Dispose=lambda: None))
    second = bo._Pane(pane_id="b", window=win)
    bo._panes.update(a=first, b=second)
    bo._ensure_inflight, bo._ensure_owner, bo._env_bootstrap_started = True, first, True
    bo._pending_env_panes.append(second)
    try:
        bo.close_pane("a")
        assert not bo._ensure_inflight and bo._ensure_owner is None
        assert not bo._env_bootstrap_started  # nobody opened the profile: the next pane does
        assert started == [second]
    finally:
        _reset_overlay_env_state(bo)


def test_closing_a_ready_pane_leaves_another_panes_start_alone(monkeypatch) -> None:
    from types import SimpleNamespace

    from frontend.ui_web import browser_overlay as bo

    win = _ui_window()
    _reset_overlay_env_state(bo)
    done = bo._Pane(pane_id="a", window=win, control=SimpleNamespace(Dispose=lambda: None), ready=True)
    booting = bo._Pane(pane_id="b", window=win, control=object())
    bo._panes.update(a=done, b=booting)
    bo._ensure_inflight, bo._ensure_owner = True, booting
    try:
        bo.close_pane("a")
        assert bo._ensure_inflight and bo._ensure_owner is booting
    finally:
        _reset_overlay_env_state(bo)


def test_a_pane_that_never_starts_times_out_and_opens_again(monkeypatch) -> None:
    from types import SimpleNamespace

    from frontend.ui_web import browser_overlay as bo

    pushed: list = []
    started: list = []
    monkeypatch.setattr(bo, "_push_state", pushed.append)
    monkeypatch.setattr(bo, "_create_control", started.append)
    win = _ui_window()
    monkeypatch.setattr(bo, "_window_for_wid", lambda _wid: win)
    monkeypatch.setattr(bo.sys, "platform", "win32")
    _reset_overlay_env_state(bo)
    pane = bo._Pane(pane_id="a", window=win, control=SimpleNamespace(Dispose=lambda: None),
                    pending_url="https://uefnducky.org")
    bo._panes["a"] = pane
    bo._ensure_inflight, bo._ensure_owner = True, pane
    try:
        bo._boot_timed_out(pane)
        assert pane.control is None and "didn't start" in pane.failed and pushed == [pane]
        assert not bo._ensure_inflight and bo._ensure_owner is None
        res = bo.open_pane("a", "")  # the page reconnects (tab shown again, new tab, reload)
        assert res["ok"] and started == [pane] and pane.failed == ""
        assert pane.pending_url == "https://uefnducky.org"
    finally:
        _reset_overlay_env_state(bo)


def test_open_pane_refuses_a_window_with_no_form(monkeypatch) -> None:
    """A pane registered with nothing to start it in sat on 'Connecting…' with no error."""
    from types import SimpleNamespace

    from frontend.ui_web import browser_overlay as bo

    monkeypatch.setattr(bo, "_window_for_wid", lambda _wid: SimpleNamespace(native=None))
    monkeypatch.setattr(bo.sys, "platform", "win32")
    _reset_overlay_env_state(bo)
    try:
        assert bo.open_pane("a", "https://uefnducky.org")["ok"] is False
        assert "a" not in bo._panes
    finally:
        _reset_overlay_env_state(bo)


def _evaluate_pane(reply: object) -> object:
    from types import SimpleNamespace

    class _Task:
        def __init__(self, value: object) -> None:
            self.value = value

        def GetAwaiter(self) -> object:
            return SimpleNamespace(GetResult=lambda: self.value)

    calls: list[tuple[str, str]] = []

    def call(method: str, params: str) -> _Task:
        calls.append((method, params))
        return _Task(reply)

    core = SimpleNamespace(CallDevToolsProtocolMethodAsync=call)
    window = SimpleNamespace(native=None)
    return calls, SimpleNamespace(window=window, control=SimpleNamespace(CoreWebView2=core))


def test_evaluate_awaits_the_page_promise_over_devtools() -> None:
    """Plugins read a page (a video frame) through the control's own DevTools channel."""
    import json

    from frontend.ui_web import browser_overlay as bo

    calls, fake = _evaluate_pane(json.dumps({"result": {"type": "object", "value": {"ok": True, "w": 1080}}}))
    pane = bo._Pane(pane_id="ev", window=fake.window, control=fake.control, ready=True,
                    url="http://127.0.0.1:8123/")
    bo._panes["ev"] = pane
    try:
        assert bo.evaluate("ev", "(async () => ({ok: true}))()") == {"ok": True, "value": {"ok": True, "w": 1080}}
        method, params = calls[0]
        assert method == "Runtime.evaluate"
        assert json.loads(params) == {"expression": "(async () => ({ok: true}))()", "awaitPromise": True,
                                      "returnByValue": True}
        bo._panes["ev"] = bo._Pane(pane_id="ev", window=fake.window, control=_evaluate_pane(json.dumps(
            {"exceptionDetails": {"text": "Uncaught", "exception": {"description": "ReferenceError: x"}}}))[1].control,
            ready=True, url="https://www.youtube.com/watch?v=x")
        assert bo.evaluate("ev", "x") == {"ok": False, "error": "ReferenceError: x"}
        assert bo.evaluate("missing", "1")["error"] == "pane not open"
    finally:
        bo._panes.pop("ev", None)


def test_page_tabs_belong_to_their_browser_tab() -> None:
    """Agents get the page tab on screen; closing the Browser tab closes its page tabs."""
    from frontend.ui_web import browser_overlay as bo

    app = "plugin:browser:browser"
    panes = {
        f"{app}::t1": bo._Pane(pane_id=f"{app}::t1", window=None, visible=False),
        f"{app}::t2": bo._Pane(pane_id=f"{app}::t2", window=None, visible=True, css_bounds=(0, 0, 800, 600)),
        "plugin:other:x": bo._Pane(pane_id="plugin:other:x", window=None),
    }
    saved = dict(bo._panes)
    bo._panes.clear()
    bo._panes.update(panes)
    try:
        assert bo.pick_pane_id(app, allow_fallback=False) == f"{app}::t2"
        assert bo.pick_pane_id(f"{app}::t1") == f"{app}::t1"
        assert bo.pick_pane_id("plugin:browser:gone", allow_fallback=False) == ""
        assert bo._state_dict(panes[f"{app}::t2"])["visible"] is True
        assert bo.close_pane(app) == {"ok": True, "closed": True}
        assert list(bo._panes) == ["plugin:other:x"]
    finally:
        bo._panes.clear()
        bo._panes.update(saved)


def test_a_hidden_pane_says_why(monkeypatch) -> None:
    """Nov 1 2026: an agent-opened page stayed blank on screen and nothing said why."""
    from frontend.ui_web import browser_overlay as bo

    monkeypatch.setattr(bo, "_ui", lambda window, fn: None)
    pane = bo._Pane(pane_id="why", window=None)
    monkeypatch.setitem(bo._panes, "why", pane)
    bo.set_bounds("why", 0, 0, 800, 600, 1000, 800, False, "covered_by div.modal-backdrop")
    assert bo._state_dict(pane)["hidden_why"] == "covered_by div.modal-backdrop"
    bo.set_bounds("why", 0, 0, 800, 600, 1000, 800, False)
    assert bo._state_dict(pane)["hidden_why"] == "hidden"
    bo.set_bounds("why", 0, 0, 800, 600, 1000, 800, True)
    assert bo._state_dict(pane)["hidden_why"] == ""


def test_devtools_refuses_sites_the_person_uses(monkeypatch) -> None:
    """No script or capture on a signed-in site (Gmail, X) until the person allows it."""
    from frontend.ui_web import browser_overlay as bo
    from frontend.ui_web.panel_httpd import PANEL_UI_HTTP_PORT

    calls, fake = _evaluate_pane("{}")
    monkeypatch.setattr(bo, "agent_sites", lambda: [])
    try:
        for url in ("https://mail.google.com/", "https://x.com/home", "https://evilyoutube.com/",
                    f"http://127.0.0.1:{PANEL_UI_HTTP_PORT}/", "about:blank", ""):
            bo._panes["ev"] = bo._Pane(pane_id="ev", window=fake.window, control=fake.control, ready=True, url=url)
            assert "only runs on" in bo.evaluate("ev", "document.cookie")["error"], url
        assert calls == []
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
    finally:
        bo._panes.pop("ev", None)


def test_account_and_payment_pages_are_the_persons_only() -> None:
    """The launcher's own check (api/browser_sites.rs) runs the same table."""
    import json
    from pathlib import Path

    from frontend.ui_web import browser_overlay as bo

    table = json.loads(Path(__file__).with_name("test_browser_never_hosts.json").read_text(encoding="utf-8"))
    assert {url: bo.sensitive_site(url) for url in table} == table


def _fake_pane(monkeypatch):
    """A pane on a fake WinForms form (no pythonnet): its control records focus / front / back."""
    import sys
    import types
    from types import SimpleNamespace

    import frontend.ui_web.browser_overlay as bo

    drawing = types.ModuleType("System.Drawing")
    drawing.Point = lambda x, y: (x, y)
    drawing.Size = lambda w, h: SimpleNamespace(Width=w, Height=h)
    forms = types.ModuleType("System.Windows.Forms")
    forms.AnchorStyles = SimpleNamespace(Top=1, Left=4)
    for name, module in {"System": types.ModuleType("System"), "System.Drawing": drawing,
                         "System.Windows": types.ModuleType("System.Windows"), "System.Windows.Forms": forms}.items():
        monkeypatch.setitem(sys.modules, name, module)

    class _Control:
        def __init__(self) -> None:
            self.Visible = False
            self.Size = SimpleNamespace(Width=1, Height=1)
            self.Location = (0, 0)
            self.calls: list[str] = []

        def Focus(self) -> None:
            self.calls.append("focus")

        def BringToFront(self) -> None:
            self.calls.append("front")

        def SendToBack(self) -> None:
            self.calls.append("back")

    class _Controls(list):
        def SetChildIndex(self, control: object, index: int) -> None:
            pass

    control = _Control()
    host = SimpleNamespace(ClientSize=SimpleNamespace(Width=1600, Height=900), Left=0, Top=0)
    form = SimpleNamespace(webview=host, Visible=True, WindowState="Normal", Controls=_Controls([host, control]))
    return bo._Pane(pane_id="p", window=SimpleNamespace(native=form), control=control, ready=True), control


def test_render_behind_draws_a_hidden_pane_under_the_app_page(monkeypatch) -> None:
    """An agent's pane whose tab is off screen draws full size under Ducky's own page, never on
    top and never focused, and hides again when its time is up."""
    from types import SimpleNamespace

    import frontend.ui_web.browser_overlay as bo

    timers: list[float] = []
    monkeypatch.setattr(bo.threading, "Timer", lambda s, fn: SimpleNamespace(daemon=True, start=lambda: timers.append(s)))
    pane, control = _fake_pane(monkeypatch)
    pane.visible, pane.css_bounds, pane.last_size = False, (0.0, 0.0, 0.0, 0.0), (1200, 700)
    bo._panes["p"] = pane
    try:
        assert bo.render_behind("p", 30)["on_screen"] is False
        assert control.Visible is True and (control.Size.Width, control.Size.Height) == (1200, 700)
        assert control.calls == ["back"] and timers == [30.5]

        pane.behind_until = 0.0  # time is up: hidden again
        bo._apply_bounds(pane)
        assert control.Visible is False and "focus" not in control.calls

        pane.visible, pane.css_bounds, pane.css_viewport = True, (10.0, 10.0, 800.0, 600.0), (1600.0, 900.0)
        bo._apply_bounds(pane)  # the person shows the tab: on top as before
        assert control.Visible is True and control.calls[-2:] == ["front", "focus"] and pane.last_size == (800, 600)
        assert bo.render_behind("missing")["ok"] is False
    finally:
        bo._panes.pop("p", None)


def test_closing_a_pane_disposes_it_even_when_a_step_fails(monkeypatch) -> None:
    import frontend.ui_web.browser_overlay as bo

    pane, control = _fake_pane(monkeypatch)
    control.Dispose = lambda: control.calls.append("dispose")
    pane.window.native.Controls.Remove = None  # a failing step must not skip the dispose
    bo._panes["p"] = pane
    try:
        assert bo.close_pane("p") == {"ok": True, "closed": True}
        assert control.calls == ["dispose"]
    finally:
        bo._panes.pop("p", None)


def test_split_drag_and_cover_lift_never_take_focus(monkeypatch) -> None:
    """Nov 7 2026: dragging the split line beside a Browser tab stopped at once. Every frame of
    the drag moved the pane, each move focused it, the page blurred and pointerResize ended the
    drag on blur. Focus comes only with a new pane or its tab shown again."""
    import frontend.ui_web.browser_overlay as bo

    pane, control = _fake_pane(monkeypatch)
    bo._panes["p"] = pane
    try:
        bo.set_bounds("p", 10, 10, 800, 600, 1600, 900)
        assert control.calls.count("focus") == 1  # a new pane on screen
        for x in range(12, 400, 7):  # the drag, both ways
            bo.set_bounds("p", x, 10, 800 - x, 600, 1600, 900)
        for x in range(400, 12, -7):
            bo.set_bounds("p", x, 10, 800 - x, 600, 1600, 900)
        bo.set_bounds("p", 10, 10, 800, 600, 1600, 900, False, "covered_by div[role=tooltip]")
        bo.set_bounds("p", 10, 10, 800, 600, 1600, 900)  # the hover card went away
        assert control.Visible is True and control.calls.count("focus") == 1
        bo.set_bounds("p", 10, 10, 800, 600, 1600, 900, False, "panel_hidden")
        bo.set_bounds("p", 10, 10, 800, 600, 1600, 900)  # the person opened the tab again
        assert control.calls.count("focus") == 2
    finally:
        bo._panes.pop("p", None)

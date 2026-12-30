"""Team sync runs by itself again: the shared host asks for its rounds as it starts and on a
sign-in, and sends what still waits when the app closes. Signed out, nothing is asked."""

from __future__ import annotations

import sys
import types

import pytest

from backend.uefn_plugins import scopes, spaces, sync_scheduler
from backend.uefn_plugins.plugin_host import sidecar, team_sync


@pytest.fixture
def calls(monkeypatch: pytest.MonkeyPatch) -> dict[str, list]:
    """The engine's start and flush, recorded; account listeners and the spaces switch
    stubbed (each test signs in or out itself)."""
    from frontend import duckyos_account

    seen: dict[str, list] = {"start": [], "flush": []}
    monkeypatch.setattr(sync_scheduler, "start", lambda: seen["start"].append(True) or True, raising=False)
    monkeypatch.setattr(sync_scheduler, "flush", lambda timeout: seen["flush"].append(timeout) or 2, raising=False)
    monkeypatch.setattr(duckyos_account, "tell_account_listeners", lambda before, after: None)
    monkeypatch.setattr(spaces, "on_account_change", lambda before, after: None)
    monkeypatch.setitem(team_sync._STATE, "runs_sync", False)
    monkeypatch.setitem(team_sync._STATE, "thread", None)
    return seen


def _sign_in(monkeypatch: pytest.MonkeyPatch, signed_in: bool) -> None:
    monkeypatch.setattr(scopes, "account_id", lambda: "a_0123456789abcdef" if signed_in else scopes.LOCAL)


def _run_main(monkeypatch: pytest.MonkeyPatch, argv: list[str]) -> None:
    """``sidecar.main`` up to its request loop, with nothing loaded and no pipe read; the
    team sync start it made has finished when this returns."""
    from backend.uefn_plugins.plugin_host import boot, events, panel_methods
    from frontend import notifications
    from frontend.native_host import headless

    monkeypatch.setattr(sys, "stdout", sys.stdout)  # main points it at stderr
    monkeypatch.setattr(notifications, "to_app", None)  # main points it at the app
    monkeypatch.setattr(panel_methods, "emit", getattr(panel_methods, "emit", None), raising=False)
    monkeypatch.setattr(events, "push_ui_event", getattr(events, "push_ui_event", None), raising=False)
    monkeypatch.setitem(sys.modules, "backend.tools.panel", types.ModuleType("backend.tools.panel"))
    monkeypatch.setattr(boot, "ensure_plugins_loaded_async", lambda: None)
    monkeypatch.setattr(sidecar, "_start_tool_server", lambda: None)
    monkeypatch.setattr(sidecar, "_only_these", lambda only, skip: None)
    monkeypatch.setattr(headless, "private_stdin", lambda: None)
    monkeypatch.setattr(sidecar.Host, "serve", lambda self, lines: None)
    before = sys.getswitchinterval()
    try:
        assert sidecar.main(argv) == 0
        # A turn's short reads never wait long behind another agent's thread, and a waiting
        # thread really waits: under a millisecond Windows doesn't, it spins.
        assert sys.getswitchinterval() == pytest.approx(0.001)
    finally:
        sys.setswitchinterval(before)
    thread = team_sync._STATE["thread"]
    if thread is not None:
        thread.join(5)
        assert not thread.is_alive()


def test_the_shared_hosts_start_asks_for_the_rounds_once(monkeypatch, calls) -> None:
    _sign_in(monkeypatch, True)
    _run_main(monkeypatch, ["--plugin-host"])
    assert calls["start"] == [True]


def test_the_host_hands_its_notifications_to_the_app(monkeypatch, calls) -> None:
    from frontend import notifications

    _sign_in(monkeypatch, False)
    _run_main(monkeypatch, ["--plugin-host"])
    assert notifications.to_app is not None, "it has no window of its own to show them with"


def test_an_isolated_plugins_host_never_runs_the_rounds(monkeypatch, calls) -> None:
    _sign_in(monkeypatch, True)
    _run_main(monkeypatch, ["--plugin-host", "--only", "blender"])
    assert team_sync._STATE["thread"] is None
    assert sidecar._account_changed({"before": "", "after": "site|a@b.c"}) == {"told": True}
    assert calls["start"] == []


def test_signed_out_the_host_asks_for_nothing(monkeypatch, calls) -> None:
    _sign_in(monkeypatch, False)
    _run_main(monkeypatch, ["--plugin-host"])
    assert sidecar.handlers(set(), set())["team_sync_flush"]({"timeout": 5.0}) == {"sent": 0}
    assert calls["start"] == [] and calls["flush"] == []


def test_a_sign_in_asks_for_the_rounds_and_a_sign_out_does_not(monkeypatch, calls) -> None:
    monkeypatch.setitem(team_sync._STATE, "runs_sync", True)
    _sign_in(monkeypatch, True)
    sidecar._account_changed({"before": "", "after": "site|a@b.c"})
    assert calls["start"] == [True]
    sidecar._account_changed({"before": "site|a@b.c", "after": "site|a@b.c"})  # Refresh: same account
    _sign_in(monkeypatch, False)
    sidecar._account_changed({"before": "site|a@b.c", "after": ""})
    assert calls["start"] == [True]


def test_the_close_sends_what_waits_for_at_most_five_seconds(monkeypatch, calls) -> None:
    _sign_in(monkeypatch, True)
    flush = sidecar.handlers(set(), set())["team_sync_flush"]
    assert flush({"timeout": 5.0}) == {"sent": 2}
    assert flush({"timeout": 30}) == {"sent": 2}
    assert flush({"timeout": "nan"}) == {"sent": 2}
    assert flush({}) == {"sent": 2}
    assert calls["flush"] == [5.0, 5.0, 5.0, 5.0]

"""Live groups with no engine (``team_engine.live``'s defaults, ``live/mod.rs``'s
``fallback``): every live panel method answers the same on both backends. No provider,
no account: the peers are made-up device ids and nothing leaves 127.0.0.1."""

from __future__ import annotations

import pytest

CALLS = [
    ("plugin_live_join", "p1", ""),
    ("plugin_live_join", "p1", "h:peer-b"),
    ("plugin_live_leave", "p1"),
    ("live_overview",),
    ("live_team_join", "_local", "team-1", ""),
    ("live_team_invite", "_local", "team-1", "peer-b"),
    ("live_team_leave", "_local", "team-1"),
    ("plugin_live_send", "p1", "cursor", {"x": 1}, "peer-b", True),
    ("plugin_live_hold", "p1", "slider", True, 1.5, "main"),
    ("plugin_live_holds", "p1"),
    ("plugin_live_set_my_state", "p1", {"tool": "brush"}),
    ("plugin_live_share", "p1", "k", 1),
    ("plugin_live_shared", "p1"),
    ("plugin_live_member_states", "p1"),
    ("plugin_live_status", "p1"),
]


@pytest.fixture
def no_engine(monkeypatch):
    from backend.uefn_plugins import team_engine

    monkeypatch.setattr(team_engine, "engine", lambda: None)


@pytest.mark.parametrize("call", CALLS, ids=[c[0] + str(i) for i, c in enumerate(CALLS)])
def test_a_live_method_without_an_engine_answers_the_same(call, python, rust, no_engine) -> None:
    method, *args = call
    status, theirs = python.call(method, *args)
    assert status == 200 and theirs["ok"] is True, theirs
    got, ours = rust.request("/__rs/live/fallback", {"method": method})
    assert got == 200 and ours == theirs["result"], method


def test_the_constants_are_the_engines(rust) -> None:
    from backend.uefn_plugins.team_engine import live

    assert rust.request("/__rs/live/constants", {}) == (
        200, {"HOST_PREFIX": live.HOST_PREFIX, "START": live.START, "DATA_V": live.DATA_V})


def test_not_a_live_method_has_no_fallback(rust) -> None:
    assert rust.request("/__rs/live/fallback", {"method": "plugin_cache_get"}) == (200, None)

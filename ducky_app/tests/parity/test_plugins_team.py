"""Team sync's core part from both backends (``plugins/team.rs``, ``plugins/ledger.rs``):
the device id both read, the push after a round, the timing settings and who someone is.
Skips until the backend serves ``/__rs/plugins/team/...``."""

from __future__ import annotations

import pytest

from backend.uefn_plugins import ledger, team_engine


def _rust(rust_store, function: str, **body):
    status, reply = rust_store.request(f"/__rs/plugins/team/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/plugins/team yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


def test_both_read_one_device_id(rust_store) -> None:
    made = _rust(rust_store, "device_id")
    assert len(made) == 32 and made == _rust(rust_store, "device_id")
    assert team_engine.device_id() == made


@pytest.mark.parametrize("out", [
    {},
    {"changed": ["a", "b"]},
    {"changed": ["a"], "keys": {"a": ["x", 1], "b": ["y"]}},
    {"changed": [], "keys": {}},
])
def test_the_round_event_matches(rust_store, out) -> None:
    assert _rust(rust_store, "synced_event", out=out) == team_engine.synced_event(out)


@pytest.mark.parametrize("delay,poll", [
    (5, 120), (-3, 9999), ("abc", None), ("nan", " 45 "), (True, "inf"), ("12.5", [1]), (61, 29),
])
def test_settings_clamp_the_same(rust_store, delay, poll) -> None:
    assert _rust(rust_store, "clamp_team_settings", delay=delay, poll=poll) == list(team_engine.clamp_team_settings(delay, poll))


@pytest.mark.parametrize("names", [
    ["", "0f8fad5b-d9cb-469f-a165-70867728950e", "  Sam "],
    ["0f8fad5bd9cb469fa16570867728950e"],
    ["0f8fad5b-d9cb469f-a165-70867728950e"],
    [None, 0],
    ["Ana", "Bo"],
])
def test_a_person_reads_the_same(rust_store, names) -> None:
    assert _rust(rust_store, "person", names=names, fallback="nobody") == ledger.person(*names, fallback="nobody")

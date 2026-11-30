"""Team sync's background rounds, core's side, from both backends (``team_sync/scheduler.rs``,
``uefn_plugins/sync_scheduler.py``): with no engine every call answers the same default.
Skips until the backend serves ``/__rs/team_sync/scheduler/...``."""

from __future__ import annotations

import pytest

from backend.uefn_plugins import sync_scheduler


def _rust(rust_store, function: str, **body):
    status, reply = rust_store.request(f"/__rs/team_sync/scheduler/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/team_sync/scheduler yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


@pytest.mark.parametrize("force,pull,push_only", [(True, [], False), (False, ["p1", "p2"], True)])
def test_a_round_answers_the_same(rust_store, force, pull, push_only) -> None:
    py = sync_scheduler.run_round("acct", "space", force=force, pull=tuple(pull), push_only=push_only)
    assert _rust(rust_store, "run_round", account="acct", space="space", force=force, pull=pull, push_only=push_only) == py


def test_wake_active_flush_and_start_answer_the_same(rust_store) -> None:
    assert _rust(rust_store, "wake", account="a", space="s", plugin="p") is sync_scheduler.wake("a", "s", "p")
    assert _rust(rust_store, "space_active", account="a", space="s") is sync_scheduler.space_active("a", "s")
    assert _rust(rust_store, "flush", timeout=2.0) == sync_scheduler.flush(timeout=2.0)
    assert _rust(rust_store, "start") is sync_scheduler.start()


def test_the_round_event_and_settings_match(rust_store) -> None:
    out = {"changed": ["a"], "keys": {"a": ["x"], "b": ["y"]}}
    assert _rust(rust_store, "synced_event", out=out) == sync_scheduler.synced_event(out)
    assert _rust(rust_store, "clamp_team_settings", delay="abc", poll=9999) == list(sync_scheduler.clamp_team_settings("abc", 9999))


def test_the_constants_match(rust_store) -> None:
    got = _rust(rust_store, "constants")
    assert set(got["SLOW_STATES"]) == set(sync_scheduler.SLOW_STATES)
    assert got["IDLE_EVERY_S"] == sync_scheduler.IDLE_EVERY_S

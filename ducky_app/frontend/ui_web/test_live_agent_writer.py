"""Which agent a file edit on disk is credited to while agents run."""

from __future__ import annotations

import pytest

from frontend.ui_web import live_agent_runs


@pytest.fixture(autouse=True)
def _clean():
    live_agent_runs.reset_for_tests()
    yield
    live_agent_runs.reset_for_tests()


def test_two_live_agents_pin_a_disk_edit_to_neither() -> None:
    """Oct 25 2026: with several agents live, a build's files went to the last one started."""
    live_agent_runs.set_live_writer("r1", {"run_id": "r1", "ducky_name": "Builder"})
    assert live_agent_runs.recent_agent_writer()["ducky_name"] == "Builder"
    live_agent_runs.add_live_run_id("r2")
    assert live_agent_runs.recent_agent_writer() is None
    live_agent_runs.discard_live_run_id("r2")
    assert live_agent_runs.recent_agent_writer()["ducky_name"] == "Builder"


def test_a_late_edit_after_the_stop_is_still_the_agents() -> None:
    live_agent_runs.set_live_writer("ld-2", {"run_id": "ld-2", "ducky_name": "Level Designer"})
    live_agent_runs.discard_live_run_id("ld-2")
    assert live_agent_runs.recent_agent_writer()["ducky_name"] == "Level Designer"

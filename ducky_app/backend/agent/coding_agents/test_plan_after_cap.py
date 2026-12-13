"""A step's ``after`` keeps every prerequisite it was given, up to AFTER_MAX."""

from __future__ import annotations

from backend.agent.coding_agents.plans import AFTER_MAX, _normalize_after


def test_after_keeps_more_than_twenty_prerequisites() -> None:
    # Dec 13 2026: a final check behind 30 build steps came back waiting for 20 of them.
    ids = [f"s{i}" for i in range(250)]
    assert _normalize_after(ids[:30], own_id="x") == ids[:30]
    assert len(_normalize_after(ids, own_id="x")) == AFTER_MAX == 200

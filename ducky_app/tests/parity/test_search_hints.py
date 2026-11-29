"""Skill hints for a user turn (``backend.search.hints.skill_hint``): the same hint, or
none, from both backends over the same index of temp packs."""

from __future__ import annotations

import pytest

from .test_search import _probe, packs  # noqa: F401  (``packs`` is the fixture)

_TEXTS = [
    "how do I set up spawn pads for each team",
    "make the smoke emitter use the GPU. Reply in three lines.",
    "wallet gold and shop refunds for players",
    "continue",
    "did you finish?",
    "ok",
    "[Ducky] Your task: set up spawn pads for each team",
    "split this between a team of 2 Verse Coders: spawn pads and respawn timing",
    "   spaced    out   request about   respawn   timing   rules  ",
]


@pytest.mark.parametrize("text", _TEXTS)
def test_hints_are_pythons(packs, text):  # noqa: F811
    from backend.search import hints, indexer

    rust, entries = packs
    indexer.index_packs(indexer.pack_sources_from_dirs(entries), prune=False)
    assert _probe(rust, "skill_hint", text=text) == hints.skill_hint(text)


def test_a_workflow_prompt_gets_no_hint(packs):  # noqa: F811
    rust, _entries = packs
    assert _probe(rust, "skill_hint", text="how do I set up spawn pads for each team", from_workflow=True) == ""

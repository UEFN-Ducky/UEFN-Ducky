"""The swarm builder card's methods (``panel_api_swarm``) from both backends: the same
preview cards, refusals and plan suggestions."""

from __future__ import annotations

import json
from typing import Any

import pytest

from .test_panel_misc import _result as _ask

_JOBS = [
    {"name": "Verse: combat", "purpose": "fight loop", "steps": ["Damage", "Respawn"], "paths": ["Content/Verse/Combat/**"]},
    {"name": "UI: shop HUD", "steps": ["Buttons"], "paths": ["Content/UI/**"]},
    {"name": " "},
]

_PREVIEWS: list[tuple[Any, ...]] = [
    (" ", _JOBS),
    ("Ship", []),
    ("Ship", [{"name": " "}, "x"]),
    (" Shop island ", _JOBS),
    ("Shop island", _JOBS, 3, 1, 0, 2),
    ("Shop island", _JOBS, None, "auto", 8, 5, [{"rename": "UI: shop HUD", "to": "HUD"}]),
    ("Shop island", _JOBS, 2, "auto", 8, 5, [{"drop": "nobody-here"}]),
]


@pytest.mark.parametrize("args", _PREVIEWS, ids=[str(i) for i in range(len(_PREVIEWS))])
def test_the_preview_card_is_pythons(rust_store, python, args) -> None:
    theirs, ours = (_ask(b, "swarm_preview", json.loads(json.dumps(args))) for b in (python, rust_store))
    assert ours == theirs, f"rust {ours} != python {theirs}"


def _section(name: str, files: str, assignee: str = "") -> dict:
    return {"id": name, "content": f" {name} ", "status": "pending", "kind": "subplan", "assignee": assignee,
            "body_markdown": f"Why it matters.\n**Files:** {files}",
            "children": [{"id": f"{name}-1", "content": f"{name} step", "status": "pending", "kind": "step", "body_markdown": "Do it", "children": []}]}


_PLANS = [
    {"title": "Shop island", "nodes": [_section("Combat", "`Content/Verse/Combat/**`"), _section("HUD", "Content/UI/**; Content/UI/x.uasset"),
                                       _section("Taken", "docs/**", assignee="m1")]},
    {"title": " ", "nodes": [{"id": "g", "content": "Group", "children": [_section("A", "a/**"), _section("B", "b/**")]}]},
    {"title": "Overlap", "nodes": [_section("A", "src/**"), _section("B", "src/**")]},
    {"title": "One", "nodes": [_section("A", "a/**")]},
    None,
]


@pytest.mark.parametrize("plan", _PLANS, ids=[str(i) for i in range(len(_PLANS))])
def test_the_suggestion_from_a_chats_plan_is_pythons(rust_store, python, tmp_path, plan) -> None:
    from backend.store import db
    from backend.store.repos import plans as repo

    conn = db.connect()
    with db.write_txn(conn):
        conn.execute("DELETE FROM plans WHERE kind='project'")
    if plan is not None:
        doc = {"id": "p1", "kind": "project", "chat_id": "lead", "overview": "Why", "status": "open",
               "created_at": 100.0, "updated_at": 100.0, "template_id": None, **plan}
        repo.plan_put("_no_project", "lead", "project", doc)
    island = str(tmp_path)
    theirs, ours = (_ask(b, "swarm_suggest", ("lead", island)) for b in (python, rust_store))
    assert ours == theirs, f"rust {ours} != python {theirs}"
    assert ours["ok"] is True
    assert (ours["suggestion"] is None) == (plan is None or plan["title"] in ("Overlap", "One")), ours

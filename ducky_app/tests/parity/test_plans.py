"""Plans: a plan saved by one backend reads and edits the same in the other, and every
plan edit leaves the same rows and the same answer. Tests taking ``account`` run signed
out and signed in."""

from __future__ import annotations

import json
import re
from typing import Any

import pytest

from backend.store import db
from backend.store.repos import chats
from backend.store.repos import plans as repo

from .parity_harness import plain

_LIST = "_no_project"


def _chat(conv_id: str, **fields: Any) -> dict:
    return {"id": conv_id, "title": "Chat " + conv_id, "folder_id": "", "created": 10.0, "updated": 20.0, "sort_order": 1.0, **fields}


_CHATS = [
    _chat("lead"),
    _chat("hub", is_group=True, leader_conv_id="lead", title="Kit — Builders", group_members=[{"member_conv_id": "m1"}]),
    _chat("m1", parent_conv_id="hub"),
    _chat("other"),
]


def _step(node_id: str, content: str, status: str = "pending", **fields: Any) -> dict:
    return {"id": node_id, "content": content, "status": status, "kind": "step", "body_markdown": "", "children": [], **fields}


_PLAN = {
    "id": "p1", "kind": "project", "chat_id": "lead", "title": "Ship é", "overview": "Why", "body_markdown": "Notes",
    "status": "open", "created_at": 100.0, "updated_at": 100.0, "template_id": None,
    "nodes": [
        {"id": "s", "content": "Build", "status": "pending", "kind": "subplan", "body_markdown": "", "assignee": "m1",
         "children": [_step("a1", "First"), _step("a2", "Second", "completed")]},
        _step("v", "Verify the build", after=["s"]),
        _step("w", "Builders write the docs"),
    ],
}

# (method, *args) as the panel sends them, positionally.
_EDITS = [
    ("plan_update_node", "lead", "a1", "", "in_progress", ""),
    ("plan_update_node", "lead", "a1", "", "completed", ""),  # the section rolls up
    ("plan_update_node", "lead", "s", "", "completed", ""),  # refused: a step is open
    ("plan_update_node", "lead", "v", "", "in_progress", ""),  # the person's start skips `after`
    ("plan_update_node", "lead", "a2", "", "completed", ""),  # a resend to a done step
    ("plan_update_node", "lead", "a1", "Renamed", "", ""),
    ("plan_update_node", "lead", "a2", "", "", "", "", "", "x" * 3000),  # long notes go to a file
    ("plan_update_node", "lead", "a2", "", "", "", "", "", None, "nobody"),  # no such chat
    ("plan_update_node", "lead", "a2", "", "", "", "", "", None, "other"),
    ("plan_update_node", "m1", "a1", "", "completed", ""),  # lands in its lead's plan
    ("plan_update_node", "other", "a1", "", "completed", ""),  # no plan here
    ("plan_update_node", "lead", "zz", "", "completed", ""),
    ("plan_add_node", "lead", "Fix it", "build", None, ""),  # a section by its title
    ("plan_add_node", "lead", "Top", "", 0, ""),
    ("plan_add_node", "lead", "Lost", "nope", None, ""),
    ("plan_add_node", "lead", "", "", None, ""),
    ("plan_delete_node", "lead", "a2", ""),
    ("plan_delete_node", "lead", "zz", ""),
    ("update_plan", "lead", None, "New title", "", "", True, "finished", ""),
    ("update_plan", "lead", [{"id": "a1", "content": "A1", "status": "completed"}, {"id": "n", "content": "New"}], "", "", "", True, "", ""),
    ("update_plan", "other", None, "T", "", "", True, "", ""),
    ("create_plan", "other", "Mine", "Why", "Body", None, "", [{"content": "One"}, {"content": "Two", "children": [{"content": "2a"}]}]),
    ("copy_plan", "lead", "other", "", ""),
    ("delete_plan", "lead", ""),
    ("delete_plan", "other", ""),
]

_STAMPS = ("updated_at", "nudged_at", "created_at")
_RANDOM_ID = re.compile(r'"[0-9a-f]{10}(?:[0-9a-f]{2})?"')


def _scrub(value: Any) -> Any:
    """Without what differs by nature: when it was saved, and the ids a call made up."""
    def walk(v: Any) -> Any:
        if isinstance(v, dict):
            return {k: ("T" if k in _STAMPS and v[k] not in (None, "", 0) else walk(x)) for k, x in v.items()}
        if isinstance(v, list):
            return [walk(x) for x in v]
        return v

    return json.loads(_RANDOM_ID.sub('"new"', json.dumps(walk(plain(value)))))


@pytest.fixture
def seeded(rust_store, python, account):
    """The chats and the lead's plan, as the app stores them; ``reset()`` puts the plan back."""
    from frontend.ui_web.chats import store

    store._repo()
    for doc in _CHATS:
        chats.conv_save(_LIST, dict(doc), messages=None)

    def reset() -> None:
        conn = db.connect()
        with db.write_txn(conn):
            conn.execute("DELETE FROM plans WHERE kind='project'")
        repo.plan_put(_LIST, "lead", "project", json.loads(json.dumps(_PLAN)))

    reset()
    return reset


def _rows() -> list:
    return [[key, doc] for key, doc in repo.plan_docs(_LIST, "project")]


def _both(python: Any, rust: Any, reset: Any, method: str, *args: Any) -> list:
    """The same edit by each backend on the same plan: its answer and the rows it left."""
    from backend.agent.coding_agents import plans

    seen = []
    for backend in (python, rust):
        reset()
        answer = backend.call(method, *args)
        plans.drain_after_save()
        seen.append(_scrub([answer, _rows()]))
    return seen


@pytest.mark.parametrize("edit", _EDITS, ids=[f"{i}-{e[0]}" for i, e in enumerate(_EDITS)])
def test_every_plan_edit_is_the_same(seeded, python, rust_store, edit) -> None:
    theirs, ours = _both(python, rust_store, seeded, *edit)
    assert ours == theirs, f"{edit[0]}{str(edit[1:])[:200]}: rust {ours} != python {theirs}"
    assert theirs[0][0] == 200, theirs


def test_a_plan_saved_by_one_backend_is_read_and_edited_by_the_other(seeded, python, rust_store) -> None:
    from backend.agent.coding_agents import plans

    def same(method: str, *args: Any) -> Any:
        theirs, ours = plain(python.call(method, *args)), plain(rust_store.call(method, *args))
        assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"
        assert theirs[0] == 200 and theirs[1]["ok"] is True, theirs
        return theirs[1]["result"]

    from frontend.ui_web import panel_api_plan_progress

    for chat_id in ("lead", "m1", "hub", "other", ""):
        same("get_plan", chat_id, "")
    view = same("get_plan", "m1", "")["plan"]
    assert view["title"] == "Your sub plan in “Ship é”" and view["assigned_from"]["chat_id"] == "lead"
    assert same("get_plan", "lead", "")["plan"]["nodes"][2]["assignee_inferred"] == "hub"
    panel_api_plan_progress._cache.clear()
    same("plan_progress", ["lead", " m1 ", "other", "lead", ""], "")
    same("list_plans")

    # Rust edits what Python saved; Python reads it back; then the other way round.
    assert rust_store.call("plan_update_node", "m1", "a1", "", "in_progress", "")[1]["result"]["ok"] is True
    after_rust = same("get_plan", "lead", "")
    assert after_rust["plan"]["nodes"][0]["children"][0]["status"] == "in_progress"
    assert python.call("plan_add_node", "lead", "Python's", "s", None, "")[1]["result"]["ok"] is True
    plans.drain_after_save()
    assert [n["content"] for n in same("get_plan", "lead", "")["plan"]["nodes"][0]["children"]] == ["First", "Second", "Python's"]
    panel_api_plan_progress._cache.clear()
    same("plan_progress", ["lead", "m1"], "")


def test_templates_are_the_same(seeded, python, rust_store) -> None:
    def same(method: str, *args: Any) -> Any:
        theirs, ours = plain(python.call(method, *args)), plain(rust_store.call(method, *args))
        assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"
        assert theirs[0] == 200, theirs
        return theirs[1]["result"]

    # Rust seeds the two built-in templates; Python finds them there.
    assert rust_store.call("list_plan_templates")[1]["result"]["ok"] is True
    rows = same("list_plan_templates")["templates"]
    assert {r["template_id"] for r in rows} == {"demo-getting-started", "verify-loop"}
    same("get_plan_template", "verify-loop")
    same("get_plan_template", "nope")
    made = python.call("create_plan_template", "Mine é", "ov", "", [{"content": "A", "status": "completed"}, {"content": "B"}])[1]["result"]
    tid = made["template"]["id"]
    same("get_plan_template", tid)
    assert rust_store.call("update_plan_template", tid, "Renamed", "", "", None)[1]["result"]["ok"] is True
    assert same("get_plan_template", tid)["template"]["title"] == "Renamed"
    assert rust_store.call("plan_add_node", "", "C", "", None, "", tid)[1]["result"]["progress"] is None
    assert [n["content"] for n in same("get_plan_template", tid)["template"]["nodes"]] == ["A", "B", "C"]

    for edit in (("instantiate_plan_template", tid, "other", ""), ("instantiate_plan_template", "nope", "other", ""), ("save_plan_as_template", "lead", "")):
        theirs, ours = _both(python, rust_store, seeded, *edit)
        assert ours == theirs, f"{edit}: rust {ours} != python {theirs}"
    assert rust_store.call("delete_plan_template", tid)[1]["result"] == {"ok": True, "deleted": True}
    assert same("delete_plan_template", tid) == {"ok": True, "deleted": False}
    same("delete_plan_template", "")

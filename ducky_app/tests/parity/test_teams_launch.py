"""Launch team and the planned owner on both backends, on a temp island: a planned owner is
set and cleared and starts nobody, and a launch with nothing to seat, or with a plan its
checks refuse, answers as Python's and makes no group. No turn starts here."""

from __future__ import annotations

import json
from typing import Any

import pytest

from backend.store import db
from backend.store.repos import chats
from backend.store.repos import plans as repo

from .parity_harness import plain
from .test_teams_tools import _chat, _stable

_LIST = "_no_project"


def _sec(sid: str, files: str = "`src/a/**`", planned: str = "", assignee: str = "", name: str = "") -> dict:
    return {"id": sid, "content": name or sid, "status": "pending", "kind": "subplan", "body_markdown": f"Files: {files}",
            "planned_assignee": planned, "assignee": assignee,
            "children": [{"id": f"{sid}1", "content": f"{sid} step", "status": "pending", "kind": "step", "body_markdown": "", "children": []}]}


def _plan(*nodes: dict) -> dict:
    return {"id": "p1", "kind": "project", "chat_id": "lead", "title": "Ship", "overview": "", "body_markdown": "",
            "status": "open", "created_at": 100.0, "updated_at": 100.0, "template_id": None, "nodes": list(nodes)}


_PLANS = {
    "none planned": _plan(_sec("s"), _sec("t", "`docs/**`")),
    "already seated": _plan(_sec("s", planned="developer", assignee="m1")),
    "group with none": _plan({"id": "g", "content": "Art", "status": "pending", "kind": "subplan", "body_markdown": "",
                              "children": [_sec("s", assignee="m1"), _sec("t", "`docs/**`")]}),
    "lane outside": _plan(_sec("s", "`../escape/**`", planned="developer")),
    "same name": _plan(_sec("s", planned="developer", name="Twin"), _sec("t", "`docs/**`", planned="developer", name="Twin")),
    "same files": _plan(_sec("s", planned="developer"), _sec("t", planned="developer")),
    "hands over": _plan({**_sec("s", planned="developer"), "body_markdown": "Files: `src/a/**`\nHands over: `src/a/x.py` → Nobody"}),
}


@pytest.fixture
def isle(rust_store, python, account, tmp_path, monkeypatch):
    """The lead and a member, and ``reset(plan)``: those chats and the lead's plan put back."""
    from frontend.settings import PanelSettings
    from frontend.ui_web.chats import store

    island = tmp_path / "isle"
    island.mkdir()
    monkeypatch.setenv("UEFN_DUCKY_PROJECT_ROOT", str(island))
    monkeypatch.delenv("DUCKY_CONV_ID", raising=False)
    settings = PanelSettings.load()
    settings.uefn_project_root = str(island)
    settings.save()
    store._repo()

    def reset(plan: dict) -> None:
        conn = db.connect()
        with db.write_txn(conn):
            conn.execute("DELETE FROM conversations")
            conn.execute("DELETE FROM folders")
            conn.execute("DELETE FROM plans WHERE kind='project'")
        for doc in (_chat("lead"), _chat("m1")):
            chats.conv_save(_LIST, doc, messages=None)
        repo.plan_put(_LIST, "lead", "project", json.loads(json.dumps(plan)))

    return reset


def _seen(answer: Any) -> Any:
    def strip(value: Any) -> Any:
        if isinstance(value, dict):
            return {k: strip(v) for k, v in value.items() if not k.endswith("_at")}
        if isinstance(value, list):
            return [strip(v) for v in value]
        return value

    return strip(_stable(plain(answer)))


def _stored(node_id: str) -> Any:
    plan = repo.plan_get(_LIST, "lead") or {}
    found = [n for n in plan.get("nodes") or [] if n.get("id") == node_id]
    return {k: found[0].get(k) for k in ("planned_assignee", "assignee", "status")} if found else None


def _groups() -> int:
    return sum(1 for c in chats.conv_list(_LIST) if c.get("is_group"))


def test_a_planned_owner_is_set_and_cleared_and_starts_nobody(isle, python, rust_store) -> None:
    seen = {}
    for backend in (python, rust_store):
        isle(_PLANS["none planned"])
        rows = []
        for args in (("lead", "s", " developer "), ("lead", "s", ""), ("lead", "nope", "dev"), ("nobody", "s", "dev")):
            rows.append(_seen(backend.call("plan_set_planned_assignee", *args)))
            rows.append(_stored("s"))
        backend.call("plan_set_planned_assignee", "lead", "t", "m1")
        rows.append([_stored("t"), _groups()])  # a chat as the planned owner: still nobody started
        seen[backend.name] = rows
    assert seen["rust"] == seen["python"], f"rust {seen['rust']} != python {seen['python']}"
    assert seen["rust"][1]["planned_assignee"] == "developer" and not seen["rust"][1]["assignee"], seen["rust"]
    planned, groups = seen["rust"][-1]
    assert planned["planned_assignee"] == "m1" and not planned["assignee"] and groups == 0, seen["rust"]


@pytest.mark.parametrize("case", list(_PLANS), ids=list(_PLANS))
def test_a_launch_that_seats_nobody_answers_as_python(isle, python, rust_store, case) -> None:
    seen = {}
    for backend in (python, rust_store):
        isle(_PLANS[case])
        seen[backend.name] = [_seen(backend.call("plan_launch", " lead ")), _seen(backend.call("plan_launch", "nobody")), _groups()]
    assert seen["rust"] == seen["python"], f"{case}: rust {seen['rust']} != python {seen['python']}"
    assert seen["rust"][-1] == 0, f"{case}: a refused launch made a group"


def test_a_seat_whose_steps_all_wait_gets_its_chat_and_its_part_but_no_turn(isle, rust_store) -> None:
    """Rust only: a team is built there. The chats that must wait are there with their parts and
    run nothing; saving the plan again and again, or launching twice, makes no second chat."""
    docs = {"id": "g", "content": "Docs", "status": "pending", "kind": "subplan", "body_markdown": "Start after: `b1`",
            "children": [_sec("d", "`docs/**`", planned="developer")]}
    isle(_plan(_sec("b", "`src/**`", assignee="m1"), {**_sec("t", "`tests/**`", planned="developer"), "after": ["b"]}, docs))

    first = plain(rust_store.call("plan_launch", "lead"))[1]["result"]
    assert first["ok"] is True and first["seated"] == ["t", "d"], first
    assert first["waiting"] == ["b", "b1"] and [s["status"] for s in _seats(first["tree"])] == ["waiting", "waiting"], first
    nodes = (repo.plan_get(_LIST, "lead") or {})["nodes"]
    tests, docs = nodes[1], nodes[2]["children"][0]
    assert docs["after"] == ["b1"] and tests["after"] == ["b"], nodes
    assert "Outputs: .ducky/swarms/" in tests["body_markdown"] and tests["body_markdown"].startswith("Files: "), tests

    made = {tests["assignee"], docs["assignee"]}
    chats_now = {c["id"] for c in chats.conv_list(_LIST)}
    assert len(made) == 2 and made <= chats_now, (made, chats_now)
    assert plain(rust_store.call("plan_launch", "lead"))[1]["result"]["seated"] == [], "a second launch seats nobody"
    for n in range(20):
        assert plain(rust_store.call("plan_update_node", "lead", "b1", f"b step {n}", "", ""))[1]["result"]["ok"] is True
    assert {c["id"] for c in chats.conv_list(_LIST)} == chats_now
    for cid in made:
        assert not (chats.conv_get(cid, project_id=_LIST, with_messages=True) or {}).get("messages"), f"{cid} was started"


def _seats(nodes: list[dict]) -> list[dict]:
    return [s for n in nodes for s in (_seats(n["seats"] + n["groups"]) if "group" in n else [n])]

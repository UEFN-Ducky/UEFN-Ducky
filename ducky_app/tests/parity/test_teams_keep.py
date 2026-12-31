"""The team keeper on the real chats and plans, with fake agents: both backends keep the
same plans, wake the idle owner, hold the running one, skip the one whose `after` is
unmet, and tell the lead of a blocked member once."""

from __future__ import annotations

import json
import time
from typing import Any

from backend.store import db
from backend.store.repos import chats
from backend.store.repos import plans as repo

_LIST = "_no_project"


def _chat(conv_id: str, **fields: Any) -> dict:
    return {"id": conv_id, "title": "Chat " + conv_id, "folder_id": "", "created": 10.0, "updated": 20.0, "sort_order": 1.0, **fields}


_ROSTER = [{"member_conv_id": m} for m in ("lead", "m1", "m2", "m3")]
_CHATS = [_chat("lead"), _chat("hub", is_group=True, leader_conv_id="lead", group_members=_ROSTER),
          *(_chat(m, parent_conv_id="hub") for m in ("m1", "m2", "m3"))]


def _section(sid: str, owner: str, **fields: Any) -> dict:
    step = {"id": sid + "a", "content": "Do " + sid, "status": "pending", "kind": "step", "body_markdown": "", "children": []}
    return {"id": sid, "content": "Part " + sid, "status": "pending", "kind": "subplan", "body_markdown": "Own " + sid,
            "assignee": owner, "children": [step], **fields}


def _plan(now: float) -> dict:
    gate = {"id": "gate", "content": "Gate", "status": "pending", "kind": "step", "body_markdown": "", "children": [], "assignee": "lead"}
    return {"id": "p1", "kind": "project", "chat_id": "lead", "title": "Ship", "overview": "Why", "body_markdown": "Notes",
            "status": "open", "created_at": now, "updated_at": now, "template_id": None,
            "nodes": [_section("s1", "m1"), _section("s2", "m2"), _section("s3", "m3", after=["gate"]), gate]}


_BLOCKED = {"m1": ["Tried.\nBLOCKED: needs the API key", 2]}


def _ticks(now: float) -> list[dict]:
    return [{"now": now, "running": ["m2"], "replies": {}},
            {"now": now + 100, "running": [], "replies": _BLOCKED},
            {"now": now + 200, "running": [], "replies": _BLOCKED}]


def test_a_plan_save_wakes_holds_and_skips_the_same(rust_store, python, account, tmp_path) -> None:
    from frontend.settings import PanelSettings
    from frontend.ui_web.chats import store

    island = tmp_path / "isle"
    island.mkdir()
    settings = PanelSettings.load()
    settings.uefn_project_root = str(island)
    settings.save()
    store._repo()
    for doc in _CHATS:
        chats.conv_save(_LIST, json.loads(json.dumps(doc)), messages=None)
    now = time.time()
    conn = db.connect()
    with db.write_txn(conn):
        conn.execute("DELETE FROM plans WHERE kind='project'")
    repo.plan_put(_LIST, "lead", "project", _plan(now))

    ticks = _ticks(now)
    theirs = python.old("keeper")
    ours = []
    for i, tick in enumerate(ticks):
        status, seen = rust_store.request("/__rs/agent/teams/keep", {**tick, "fresh": ["lead"] if i == 0 else []})
        assert status == 200, seen
        ours.append(seen)
    assert ours == theirs, f"rust {ours} != python {theirs}"

    first = theirs[0]
    assert first["kept"] == ["lead"] and "m1" in first["woke"], first
    assert "m2" not in first["woke"] and "m3" not in first["woke"], first
    notices = [row for t in theirs for row in t["log"] if row[0] == "notice"]
    assert [row[1:3] for row in notices] == [["m1", "lead"]], notices

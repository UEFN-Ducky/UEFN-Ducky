"""The team keeper's members: both backends start a member on its sub plan, start it again
when a turn ends with points left, hold one whose `after` is unmet, and send the same
BLOCKED notice to the lead (then the person) in the same order, over the same ticks."""

from __future__ import annotations

import pytest

_SPEC = "Build the ledger.\n\n## Secrets\nNo keys in git.\n\n## Layout\n" + "Folders stay as named. " * 60 + "\n\n## Notes\n" + "Extra. " * 400


def _plan(*, a_status="pending", b_body="Make it glow.", nudged=0.0, after_done=False, section="sec", owner="builder",
          extra=None) -> dict:
    nodes = [
        {"id": section, "content": "Effects", "assignee": owner, "status": "in_progress", "body_markdown": "Own the fx files.",
         "children": [{"id": "fx", "content": "Glow", "status": a_status, "body_markdown": b_body, "nudged_at": nudged},
                      {"id": "blur", "content": "Blur", "status": "pending"}]},
        {"id": "later", "content": "Ship", "assignee": "shipper", "status": "pending", "after": ["gate"]},
        {"id": "gate", "content": "Gate", "status": "completed" if after_done else "pending", "assignee": "person"},
        {"id": "own", "content": "Lead's own", "assignee": "coord", "status": "pending"},
    ]
    return {"chat_id": "coord", "id": "p1", "title": "Ship it", "status": "open", "overview": "Build the ledger.",
            "body_markdown": _SPEC, "nodes": nodes + (extra or [])}


def _world(**kw) -> dict:
    return {"chats": {}, "waiting": [], "work_blocked": [], "refuse": [], "replies": {}, **kw}


def _tick(plan, now, busy=(), **world) -> dict:
    return {"plans": [plan], "busy": list(busy), "now": now, "world": _world(**world)}


_BLOCK = {"builder": ["Did glow.\nBLOCKED: needs the API key", 3]}
_BLOCK_AGAIN = {"builder": ["Tried again.\nBLOCKED: needs the API key", 5]}
_COMMITTED = {"builder": ["Committed abc1234 and pushed.", 2]}

_CASES = {
    "start_continue_tries": [_tick(_plan(), 0), _tick(_plan(), 60), _tick(_plan(), 95), _tick(_plan(), 200),
                             _tick(_plan(), 300), _tick(_plan(), 600), _tick(_plan(), 900)],
    "block_lead_then_person": [_tick(_plan(), 0), _tick(_plan(), 100, replies=_BLOCK), _tick(_plan(), 400, replies=_BLOCK),
                               _tick(_plan(b_body="Use the test key."), 500, replies=_BLOCK),
                               _tick(_plan(b_body="Use the test key."), 700, replies=_BLOCK),
                               _tick(_plan(b_body="Use the test key."), 800, replies=_BLOCK_AGAIN)],
    "block_then_point_done": [_tick(_plan(), 0, replies=_BLOCK), _tick(_plan(), 100, replies=_BLOCK),
                              _tick(_plan(a_status="completed"), 200, replies=_BLOCK_AGAIN)],
    "busy_waiting_refused": [_tick(_plan(), 0, busy=["builder"]), _tick(_plan(), 50, waiting=["builder"]),
                             _tick(_plan(), 100, work_blocked=["builder"]), _tick(_plan(), 150, refuse=["builder"]),
                             _tick(_plan(), 200), _tick(_plan(), 260, busy=["builder"]), _tick(_plan(), 400)],
    "after_held_then_free": [_tick(_plan(), 0, replies={"shipper": ["BLOCKED: waits on gate", 1]}),
                             _tick(_plan(after_done=True), 100, replies={"shipper": ["BLOCKED: waits on gate", 1]}),
                             _tick(_plan(after_done=True), 300, replies={"shipper": ["BLOCKED: waits on gate", 1]})],
    "nudged_resumes": [_tick(_plan(), 0, replies=_BLOCK), _tick(_plan(), 100, replies=_BLOCK),
                       _tick(_plan(nudged=150.0), 150, replies=_BLOCK), _tick(_plan(nudged=150.0), 260, replies=_BLOCK_AGAIN)],
    "new_section_and_shape": [_tick(_plan(), 0), _tick(_plan(extra=[{"id": "x", "content": "More", "assignee": "builder", "status": "pending"}]), 10),
                              _tick(_plan(section="sec2"), 20)],
    "unticked_commit": [_tick(_plan(), 0), _tick(_plan(), 100, replies=_COMMITTED), _tick(_plan(a_status="completed"), 300, replies=_COMMITTED)],
    "group_chat_one_task": [_tick(_plan(extra=[{"id": "g", "content": "Docs", "assignee": "grp", "status": "pending"}]), 0,
                                  chats={"grp": "builder", "shipper": ""})],
}


@pytest.mark.parametrize("case", sorted(_CASES))
def test_members_wake_like_python(rust_store, python, case) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/keeper", {"ticks": _CASES[case]})
    assert status == 200, ours
    assert ours == python.old("keeper")

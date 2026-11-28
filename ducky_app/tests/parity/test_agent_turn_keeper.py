"""The team keeper's members: both backends start a member on its sub plan, start it again
when a turn ends with points left, hold one whose `after` is unmet, and send the same
BLOCKED notice to the lead (then the person) in the same order, over the same ticks."""

from __future__ import annotations

import copy

import pytest

from backend.agent import a2a_broker, a2a_client
from backend.memory import project as memory_project
from backend.memory import scope as memory_scope
from frontend import notifications
from frontend.ui_web import team_keeper as keeper
from frontend.ui_web.chats import conversations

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


def _python(ticks, monkeypatch) -> dict:
    keeper._members.clear()
    keeper._lead_told.clear()
    keeper._person_told.clear()
    keeper._had_work.clear()
    world: dict = {}
    log: list = []
    listed = lambda key, m: m in world[key]  # noqa: E731
    monkeypatch.setattr(keeper, "_member_chat", lambda owner, root: world["chats"].get(owner, owner))
    monkeypatch.setattr(keeper, "_waiting", lambda m: listed("waiting", m))
    monkeypatch.setattr(a2a_broker, "automatic_work_blocked", lambda m: listed("work_blocked", m))
    monkeypatch.setattr(keeper, "_last_reply", lambda m: (world["replies"].get(m, ["", 0])[0].strip(), world["replies"].get(m, ["", 0])[1]))
    monkeypatch.setattr(keeper, "_inherit_lead", lambda m, lead: log.append(["inherit", m, lead]))
    monkeypatch.setattr(keeper, "_resume", lambda m: log.append(["resume", m]))

    def wake(member, text, _wake, plan=None, work=None, new_section=False):
        log.append(["wake", member, text, new_section])
        return member not in world["refuse"]

    monkeypatch.setattr(keeper, "_wake_member", wake)
    monkeypatch.setattr(conversations, "load_conversation", lambda *a, **k: None)
    monkeypatch.setattr(a2a_client, "send_notice", lambda sender_conv_id, receiver_conv_id, body, **k: log.append(
        ["notice", sender_conv_id, receiver_conv_id, body]))
    monkeypatch.setattr(notifications, "alert", lambda who, status, **k: log.append(["alert", who, status, k.get("target_id"), k.get("detail")]))
    monkeypatch.setattr(memory_scope, "memory_root", lambda **k: "")
    monkeypatch.setattr(memory_project, "list_entries", lambda *a, **k: [])
    monkeypatch.setattr(memory_project, "suggest_entries", lambda *a, **k: [])
    out = []
    for tick in ticks:
        world.clear()
        world.update(tick["world"])
        log.clear()
        woke, movable = keeper._dispatch_members(copy.deepcopy(tick["plans"]), set(tick["busy"]), tick["now"], lambda m, t: None)
        out.append({"woke": woke, "movable": sorted(movable), "log": list(log)})
    return {"ticks": out, "lead_told": dict(keeper._lead_told), "person_told": dict(keeper._person_told)}


@pytest.mark.parametrize("case", sorted(_CASES))
def test_members_wake_like_python(rust_store, monkeypatch, case) -> None:
    ticks = _CASES[case]
    status, ours = rust_store.request("/__rs/agent/turn/keeper", {"ticks": ticks})
    assert status == 200, ours
    assert ours == _python(ticks, monkeypatch)

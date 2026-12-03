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

_STAMPS = ("updated_at", "nudged_at", "created_at", "lane_set_at", "set_at", "enqueued_at")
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
    # long notes keep as much text as fits beside the notes file's path, whose length is the OS temp folder's
    theirs, ours = (json.loads(re.sub(r"x{100,}", "x…", json.dumps(side))) for side in (theirs, ours))
    assert ours == theirs, f"{edit[0]}{str(edit[1:])[:200]}: rust {ours} != python {theirs}"
    assert theirs[0][0] == 200, theirs


def test_a_plan_saved_by_one_backend_is_read_and_edited_by_the_other(seeded, python, rust_store) -> None:
    from backend.agent.coding_agents import plans

    def same(method: str, *args: Any) -> Any:
        theirs, ours = plain(python.call(method, *args)), plain(rust_store.call(method, *args))
        assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"
        assert theirs[0] == 200 and theirs[1]["ok"] is True, theirs
        return theirs[1]["result"]

    for chat_id in ("lead", "m1", "hub", "other", ""):
        same("get_plan", chat_id, "")
    view = same("get_plan", "m1", "")["plan"]
    assert view["title"] == "Your sub plan in “Ship é”" and view["assigned_from"]["chat_id"] == "lead"
    assert same("get_plan", "lead", "")["plan"]["nodes"][2]["assignee_inferred"] == "hub"
    same("plan_progress", ["lead", " m1 ", "other", "lead", ""], "")
    same("list_plans")

    # Rust edits what Python saved; Python reads it back; then the other way round.
    assert rust_store.call("plan_update_node", "m1", "a1", "", "in_progress", "")[1]["result"]["ok"] is True
    after_rust = same("get_plan", "lead", "")
    assert after_rust["plan"]["nodes"][0]["children"][0]["status"] == "in_progress"
    assert python.call("plan_add_node", "lead", "Python's", "s", None, "")[1]["result"]["ok"] is True
    plans.drain_after_save()
    assert [n["content"] for n in same("get_plan", "lead", "")["plan"]["nodes"][0]["children"]] == ["First", "Second", "Python's"]
    # updated_at is when this run edited it: Python's recorded answer was another run
    progress = [plain(b.call("plan_progress", ["lead", "m1"], "")) for b in (python, rust_store)]
    for _, reply in progress:
        for row in reply["result"]["progress"].values():
            assert row.pop("updated_at")
    assert progress[1] == progress[0]


def test_a_finished_section_tells_its_lead_and_hands_over_the_same(seeded, python, rust_store, tmp_path, monkeypatch) -> None:
    """m1 ticks its last step: the lead hears of it, the section's files move to m2's lane,
    and a hand-over to a chat in no group becomes a point for the lead."""
    from backend.agent import a2a_broker as broker
    from backend.agent.coding_agents import plans
    from frontend.settings import PanelSettings

    from frontend.ui_web.agent_turns import push

    monkeypatch.setattr(broker, "_kick_delivery", lambda conv_id: None)
    monkeypatch.setattr(broker, "_show_in_group_chat", lambda *a: None)
    # Python's report goes to the window's broker; Rust is the window.
    monkeypatch.setattr(push, "get_panel_push", lambda: (lambda *a, **k: None))
    island = tmp_path / "isle"
    (island / ".ducky" / "swarms" / "x").mkdir(parents=True)
    (island / ".ducky" / "swarms" / "x" / "swarm.json").write_text(json.dumps({"plan_id": "p1", "waiting": [], "handovers": [
        {"from_section": "s", "to_section": "t", "paths": ["Content/Shared/**"]},
        {"from_section": "a1", "to_section": "v", "paths": ["Content/Gone/**"]},  # v's owner is in no group
    ]}))
    settings = PanelSettings.load()
    settings.uefn_project_root = str(island)
    settings.save()
    roster = [
        {"member_conv_id": "lead"},
        {"member_conv_id": "m1", "write_allowed": ["Content/A/**", "Content/Shared/**"], "lane_set_by": "user"},
        {"member_conv_id": "m2", "write_allowed": ["Content/B/**"], "lane_set_by": "user"},
    ]
    team = [_chat("hub", is_group=True, leader_conv_id="lead", group_members=roster), _chat("m2", parent_conv_id="hub")]
    plan = {**_PLAN, "nodes": [
        _PLAN["nodes"][0],
        {"id": "t", "content": "Next", "status": "pending", "kind": "subplan", "body_markdown": "", "assignee": "m2", "children": [_step("b1", "Then")]},
        _step("v", "Verify", assignee="other"),
    ]}

    seen = []
    for backend in (python, rust_store):
        for name in ("_inbox", "_ring", "_threads", "_sent_log", "_closed_unanswered", "_held", "_reports"):
            getattr(broker, name).clear()
        # Rust's inbox keeps what Python's replayed tick filed there (the mirror): skip those
        before = len(rust_store.call("agent_broker_call", "read_inbox", ["lead"])[1]["result"]["value"]) if backend is rust_store else 0
        for doc in team:
            chats.conv_save(_LIST, dict(doc), messages=None)
        seeded()
        repo.plan_put(_LIST, "lead", "project", json.loads(json.dumps(plan)))
        answer = backend.call("plan_update_node", "m1", "a1", "", "completed", "")
        plans.drain_after_save()
        lanes = backend.call("group_get_lanes", "hub")
        inbox = plain(backend.call("agent_broker_call", "read_inbox", ["lead"]))
        inbox[1]["result"]["value"] = inbox[1]["result"]["value"][before:]
        seen.append(_scrub([answer, _rows(), lanes, inbox]))
    theirs, ours = seen
    assert ours == theirs, f"rust {ours} != python {theirs}"
    points = [n["content"] for n in theirs[1][0][1]["nodes"]]
    assert "Move lane by hand: Content/Gone/** from m1 to other" in points, points
    assert theirs[3][1]["result"]["value"], "the lead heard nothing"


_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


def _new_ids(value: Any) -> Any:
    """``value`` with each new chat's uuid as ``new0``, ``new1``... in the order it first shows."""
    text = json.dumps(value, sort_keys=True)  # as Python's golden was saved: both number alike
    for n, found in enumerate(dict.fromkeys(_UUID.findall(text))):
        text = text.replace(found, f"new{n}")
    return json.loads(text)


@pytest.mark.parametrize("profile", ["verse-coder", "no-such-profile"])
def test_a_met_after_seats_the_waiting_seat_the_same(seeded, python, rust_store, tmp_path, monkeypatch, profile) -> None:
    """m1 finishes step a1, which a swarm's Docs seat waits on: it is invited into the hub,
    started (a fake agent: the ping always answers) and handed its sub plan. An invite that
    fails seats nobody, keeps the seat waiting and gives the lead Python's point."""
    from backend.agent import a2a_broker as broker
    from backend.agent.coding_agents import plans
    from backend.tools.panel import swarm_build
    from frontend.settings import PanelSettings

    monkeypatch.setattr(broker, "_kick_delivery", lambda conv_id: None)
    monkeypatch.setattr(broker, "_show_in_group_chat", lambda *a: None)
    monkeypatch.setattr(swarm_build.PanelSwarmApi, "ping", lambda self, *a, **k: {"ok": True})
    island = tmp_path / "isle"
    record_file = island / ".ducky" / "swarms" / "x" / "swarm.json"
    record_file.parent.mkdir(parents=True)
    seat = {"name": "Docs", "job": "Docs", "kind": "", "profile": profile, "model": "", "paths": [], "start_after": "a1",
            "status": "waiting", "outputs": ".ducky/swarms/x/outputs/2-docs",
            "sub_plan": {"id": "t", "title": "Docs", "done": 0, "total": 1, "steps": [{"id": "b1", "content": "Then", "body_markdown": ""}]}}
    record = {"id": "x", "dir": ".ducky/swarms/x", "goal": "Ship", "lead": "lead", "plan_id": "p1", "handovers": [],
              "waiting": [{"after": "a1", "group_id": "hub", "seat": seat}]}
    settings = PanelSettings.load()
    settings.uefn_project_root = str(island)
    settings.save()
    kept = [f for f in chats.folders_get(_LIST) if f.get("id") != "f-hub"]
    chats.folders_replace(_LIST, [*kept, {"id": "f-hub", "name": "Team", "parent_id": "", "sort_order": 1.0, "group_hub_id": "hub"}])
    roster = [{"member_conv_id": "lead"}, {"member_conv_id": "m1"}]
    plan = {**_PLAN, "nodes": [
        _PLAN["nodes"][0],
        {"id": "t", "content": "Docs", "status": "pending", "kind": "subplan", "body_markdown": "", "children": [_step("b1", "Then")]},
    ]}

    seen = []
    for backend in (python, rust_store):
        seeded()
        chats.conv_save(_LIST, _chat("hub", is_group=True, leader_conv_id="lead", group_members=roster, folder_id="f-hub"), messages=None)
        repo.plan_put(_LIST, "lead", "project", json.loads(json.dumps(plan)))
        record_file.write_text(json.dumps(record, indent=1))
        answer = backend.call("plan_update_node", "m1", "a1", "", "completed", "")
        plans.drain_after_save()
        hub = chats.conv_get("hub", project_id=_LIST, with_messages=False) or {}
        members = [{k: m.get(k) for k in ("member_conv_id", "profile_id", "name", "write_allowed")} for m in hub.get("group_members") or []]
        seen.append(_new_ids(_scrub([answer, _rows(), json.loads(record_file.read_text()), members])))
    theirs, ours = seen
    assert ours == theirs, f"rust {ours} != python {theirs}"
    nodes = theirs[1][0][1]["nodes"]
    if profile == "verse-coder":
        assert nodes[1]["assignee"] == "new0" and theirs[2]["waiting"] == [], theirs
    else:
        assert nodes[-1]["content"] == "Start the seats waiting on a1 by hand" and theirs[2]["waiting"], theirs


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

"""The team agent tools on both backends, with fake agents (stored chats, no turns) and a
temp island: rosters, lanes, leaders, stops, and agent mail with Python's refusals word for
word (a member works alone, a lead uses its plan, archived or missing receivers)."""

from __future__ import annotations

import json
import re
import subprocess
import time
from typing import Any

import pytest

from backend.store import db
from backend.store.repos import chats
from backend.store.repos import plans as repo

from .parity_harness import plain
from .test_tools_core import python_call

_LIST = "_no_project"


def _chat(conv_id: str, **fields: Any) -> dict:
    return {"id": conv_id, "title": "Chat " + conv_id, "folder_id": "", "created": 10.0, "updated": 20.0, "sort_order": 1.0, **fields}


_ROSTER = [{"member_conv_id": "lead"}, {"member_conv_id": "m1"}, {"member_conv_id": "m2"}]
_CHATS = [
    _chat("lead"),
    _chat("hub", is_group=True, leader_conv_id="lead", title="Kit — Builders", group_members=_ROSTER),
    _chat("m1", parent_conv_id="hub"),
    _chat("m2", parent_conv_id="hub"),
    _chat("old", folder_id="archive"),
    _chat("loner"),
]
_PLAN = {
    "id": "p1", "kind": "project", "chat_id": "lead", "title": "Ship", "overview": "Why", "body_markdown": "Notes",
    "status": "open", "created_at": 100.0, "updated_at": 100.0, "template_id": None,
    "nodes": [{"id": "s", "content": "Build", "status": "pending", "kind": "subplan", "body_markdown": "", "assignee": "m1",
               "children": [{"id": "a", "content": "First", "status": "pending", "kind": "step", "body_markdown": "", "children": []}]}],
}

@pytest.fixture(autouse=True)
def _project_roots(monkeypatch):
    """test_files_writer's lanes.reset_for_tests() leaves no project roots; put the app's back."""
    from backend.workspace import lanes

    monkeypatch.setattr(lanes, "_roots_source", lanes._default_project_roots)


_CALLS = [
    ("ducky_group_members", {"group_id": " hub "}),
    ("ducky_group_members", {"group_id": "loner"}),
    ("ducky_group_get_lanes", {"group_id": "hub"}),
    ("ducky_group_set_lane", {"group_id": "hub", "member_conv_id": "m1", "write_allowed": ["Content/A/**"]}),
    ("ducky_group_set_lane", {"group_id": "hub", "member_conv_id": "m2", "write_allowed": ["Content/A/x.verse"]}),
    ("ducky_group_set_leader", {"group_id": "hub", "member_conv_id": "m2"}),
    ("ducky_group_stop", {"group_id": "hub"}),
    ("ducky_agent_send", {"to": "m1", "message": "   ", "sender": "lead"}),
    ("ducky_agent_send", {"to": "nobody", "message": "hi", "sender": "lead"}),
    ("ducky_agent_send", {"to": "old", "message": "hi", "sender": "lead"}),
    ("ducky_agent_send", {"to": "lead", "message": "hi", "sender": "lead"}),
    ("ducky_agent_send", {"to": "m2", "message": "status?", "sender": "m1"}),
    ("ducky_agent_send", {"to": "m1", "message": "also do X", "sender": "lead"}),
    ("ducky_agent_inbox", {"conv_id": "m1"}),
    ("ducky_group_create", {"name": " Scouts "}),
    ("ducky_create_folder", {"name": ""}),
    ("ducky_group_add_member", {"group_id": "hub", "conv_id": "loner"}),
    ("ducky_group_add_member", {"group_id": "loner", "conv_id": "m1"}),
    ("ducky_group_add_member", {"group_id": "hub", "conv_id": "nobody"}),
    ("ducky_group_invite", {"group_id": "hub", "ducky": "no-such-ducky"}),
    ("ducky_group_invite", {"group_id": "hub", "ducky": "   "}),
    ("ducky_team_status", {"plugin": "../bad"}),
    ("ducky_team_lock", {"plugin": "../bad", "unit": "x"}),
    ("ducky_agent_list", {"sender": "lead"}),
    ("ducky_agent_list", {}),
    ("ducky_agent_transcript", {"conv_id": " nobody "}),
    ("ducky_agent_transcript", {"conv_id": "m1"}),
    ("ducky_agent_stop", {"conv_id": "nobody"}),
    ("ducky_agent_stop", {"conv_id": "m1", "cascade": True}),
    ("ducky_append_chat_message", {"conv_id": "m1", "role": "assistant", "content": "   "}),
    ("ducky_append_chat_message", {"conv_id": "nobody", "role": "user", "content": "note"}),
    ("ducky_append_chat_message", {"conv_id": "m1", "role": "user", "content": "note"}),
    # Refusals only: nothing here starts a turn.
    ("ducky_send_chat_message", {"conv_id": "m1", "message": "  "}),
    ("ducky_send_chat_message", {"conv_id": "nobody", "message": "hi"}),
    ("ducky_send_chat_message", {"conv_id": "old", "message": "hi"}),
    ("ducky_spawn_chat", {"message": " "}),
    ("ducky_spawn_chat", {"message": "go", "ducky": "x", "group_id": "nobody-at-all"}),
    ("ducky_spawn_chat", {"message": "go", "ducky": "x", "folder_id": "no-folder"}),
    ("ducky_spawn_chat", {"message": "go", "ducky": "x"}),
    ("ducky_spawn_chat", {"message": "go", "ducky": "no-such-ducky", "group_id": "hub"}),
    ("ducky_recycle_member", {"conv_id": " "}),
    ("ducky_recycle_member", {"conv_id": "nobody"}),
    ("ducky_recycle_member", {"conv_id": "hub"}),
    ("ducky_recycle_member", {"conv_id": "loner"}),
    ("ducky_finish_team", {"chat_id": "nobody"}),
    ("ducky_finish_team", {"chat_id": "lead"}),
    ("ducky_swarm_create", {"from_plan": True}),
    ("ducky_swarm_create", {"goal": " "}),
    ("ducky_swarm_create", {"goal": "Ship", "jobs": [{"name": " "}, "x"]}),
]

_TIMES = ("ts", "updated", "created", "observed_at", "lane_set_at", "set_at")
# Python answers these from the window's broker and run list; Rust is the window.
_WINDOW_CALLS = ("ducky_group_members", "ducky_agent_inbox")
_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{32}")


@pytest.fixture
def team(rust_store, python, account, tmp_path, monkeypatch):
    """The team's chats and the lead's plan, as the app stores them; ``reset()`` puts them back."""
    from backend.workspace import identity
    from frontend.settings import PanelSettings
    from frontend.ui_web.chats import store

    # Rust is called with no identity: Python's caller is nobody too, whatever run an
    # earlier test on this worker left bound.
    unbound = identity._ctx.set(None)
    island = tmp_path / "isle"
    island.mkdir()
    monkeypatch.setenv("UEFN_DUCKY_PROJECT_ROOT", str(island))
    monkeypatch.delenv("DUCKY_CONV_ID", raising=False)
    settings = PanelSettings.load()
    settings.uefn_project_root = str(island)
    settings.save()
    store._repo()

    def reset() -> None:
        conn = db.connect()
        with db.write_txn(conn):  # groups a call made, and notes it appended
            conn.execute("DELETE FROM messages")
            conn.execute("DELETE FROM conversations")
            conn.execute("DELETE FROM folders")
        for doc in _CHATS:
            chats.conv_save(_LIST, json.loads(json.dumps(doc)), messages=None)
        conn = db.connect()
        with db.write_txn(conn):
            conn.execute("DELETE FROM plans WHERE kind='project'")
        repo.plan_put(_LIST, "lead", "project", json.loads(json.dumps(_PLAN)))
        from backend.workspace import lanes
        from frontend.ui_web.chats.conversations import invalidate_all_projects_conversation_caches

        # A lane the last run set is not this roster's: Python's cached chats and lanes forget it.
        invalidate_all_projects_conversation_caches()
        lanes.invalidate_lane_cache()

    reset()
    yield reset
    identity._ctx.reset(unbound)


def _rust(rust: Any, name: str, args: dict) -> dict:
    status, reply = rust.request("/__rs/agent/teams/tool", {"name": name, "args": args, "identity": {}})
    assert status == 200, reply
    return reply


def _stable(value: Any) -> Any:
    """New ids and times differ between the two runs; agent rows in id order."""
    if isinstance(value, dict):
        out = {k: ("<t>" if k in _TIMES else _stable(v)) for k, v in value.items()}
        if isinstance(out.get("agents"), list):
            out["agents"] = sorted(out["agents"], key=lambda row: str(row.get("id")))
        return out
    if isinstance(value, list):
        return [_stable(v) for v in value]
    if isinstance(value, str):
        return _UUID.sub("<id>", value)
    return value


def _shown(result: dict) -> Any:
    text = result["content"][0]["text"]
    try:
        return [result.get("isError", False), _stable(json.loads(text))]
    except ValueError:
        return [result.get("isError", False), _stable(text)]


@pytest.mark.parametrize("call", _CALLS, ids=[f"{i}-{c[0]}" for i, c in enumerate(_CALLS)])
def test_each_team_tool_answers_the_same(team, rust_store, call, monkeypatch) -> None:
    from backend.agent import a2a_broker as broker
    from frontend.ui_web.agent_turns import push

    name, args = call
    if name in _WINDOW_CALLS:
        monkeypatch.setattr(push, "get_panel_push", lambda: (lambda *a, **k: None))
    seen = []
    for run in (lambda: python_call(name, dict(args)), lambda: _rust(rust_store, name, dict(args))):
        for state in ("_inbox", "_ring", "_threads", "_sent_log", "_closed_unanswered", "_held", "_reports"):
            getattr(broker, state).clear()
        team()
        seen.append(plain(_shown(run())))
    theirs, ours = seen
    assert ours == theirs, f"{name}{args}: rust {ours} != python {theirs}"


def test_a_ducky_is_invited_by_its_unique_name(team, rust_store) -> None:
    """A shipped ducky's name (any case) finds it: the group then answers, not the name lookup."""
    from frontend.agent_profiles import list_agent_profiles_available

    names = [str(p.get("name") or "").strip() for p in list_agent_profiles_available()]
    name = next(n for n in names if n and names.count(n) == 1)
    args = {"group_id": "loner", "ducky": name.upper()}
    theirs = plain(_shown(python_call("ducky_group_invite", dict(args))))
    team()
    ours = plain(_shown(_rust(rust_store, "ducky_group_invite", dict(args))))
    assert ours == theirs, f"rust {ours} != python {theirs}"
    assert "No ducky named" not in json.dumps(ours), ours


def test_the_finish_card_counts_a_seats_commits_and_open_files(team, rust_store, tmp_path, monkeypatch) -> None:
    """m1's lane in a temp git island: one commit since the plan began, one uncommitted file."""
    from backend.workspace import lanes as lane_engine
    from frontend.ui_web.lanes import RosterLaneProvider

    island = tmp_path / "isle"
    # The window's lane reader and project list, as the app installs them.
    monkeypatch.setattr(lane_engine, "_roots_source", lambda: [str(island)])
    monkeypatch.setattr(lane_engine, "_providers", [RosterLaneProvider()])
    git = ["git", "-C", str(island), "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
    subprocess.run([*git, "init", "-q"], check=True)
    (island / "Content" / "A").mkdir(parents=True)
    (island / "Content" / "A" / "a.txt").write_text("one\n")
    (island / "other.txt").write_text("not the lane\n")
    subprocess.run([*git, "add", "-A"], check=True)
    subprocess.run([*git, "commit", "-q", "-m", "first"], check=True)
    (island / "Content" / "A" / "b.txt").write_text("open\n")
    # The plan began an hour ago: git can't read a tiny `--since=@100` as a time.
    began = {**json.loads(json.dumps(_PLAN)), "created_at": time.time() - 3600}
    seen = []
    for run in (lambda: python_call("ducky_finish_team", {"chat_id": "lead"}), lambda: _rust(rust_store, "ducky_finish_team", {"chat_id": "lead"})):
        team()
        repo.plan_put(_LIST, "lead", "project", json.loads(json.dumps(began)))
        laned = [{**m, "write_allowed": ["Content/A/**"]} if m["member_conv_id"] == "m1" else m for m in _ROSTER]
        hub = next(c for c in _CHATS if c["id"] == "hub")
        chats.conv_save(_LIST, {**json.loads(json.dumps(hub)), "group_members": laned}, messages=None)
        lane_engine.invalidate_lane_cache()
        seen.append(plain(_shown(run())))
    theirs, ours = seen
    assert ours == theirs, f"rust {ours} != python {theirs}"
    assert ours[1]["totals"] == {"seats": 1, "commits": 1, "uncommitted": 1}, ours


def _section(name: str, files: str, steps: int = 1) -> dict:
    return {"id": name, "content": name, "body_markdown": f"Why.\n**Files:** {files}",
            "children": [{"id": f"{name}{i}", "content": f"{name} step {i}"} for i in range(steps)]}


_SUGGEST_PLANS = [
    {"title": "Shop island", "nodes": [
        _section("Verse: combat", "`Content/Verse/Combat/**`"), _section("UI: shop HUD", "Content/UI/**; Content/UI/x.uasset"),
        _section("Modeling: props", "Content/Meshes/**"), _section("Tester: playtest", "tests/**")]},
    {"title": " ", "nodes": [_section("Docs", "docs/**", steps=6), _section("API — café", "api/**", steps=5)]},
    {"nodes": [{"id": str(i), "content": f"s{i}"} for i in range(4)]},
    {"nodes": [_section("A", "src/**"), _section("B", "src/**"), _section("C", "docs/**")]},
    {"nodes": [_section("A", "a/**"), _section("B", "b/**")]},
    {},
]


@pytest.mark.parametrize("plan", _SUGGEST_PLANS, ids=[str(i) for i in range(len(_SUGGEST_PLANS))])
def test_the_swarm_suggestion_is_pythons(rust_store, plan) -> None:
    from backend.tools.panel.ducky_swarm import suggest_swarm

    status, ours = rust_store.request("/__rs/agent/teams/suggest", {"plan": plan})
    assert status == 200, ours
    assert ours == suggest_swarm(json.loads(json.dumps(plan))), ours


def test_a_members_question_card_names_its_hubs_while_its_group_turn_runs(rust_store) -> None:
    """``panel_ui.ducky_ask_user``'s hub fields: only while the member is registered, and only
    the parts it has (no answer is made up here: the card itself is the broker's)."""
    from frontend.ui_web import group_orchestrator as go

    def python_card(conv_id: str) -> dict:
        payload: dict = {"questions": [{"id": "q"}], "conv_id": conv_id}
        hub = go.lookup_member_hub(conv_id)
        if hub:
            group_ids, author = hub
            if group_ids:
                payload["group_ids"] = group_ids
            if author:
                payload["author"] = author
        return payload

    author = {"name": "Seat", "member_conv_id": "m1", "group_path": ["Kit"]}
    for member, ids, badge in (("m1", [" hub ", "", "inner"], author), ("m2", [], {})):
        go.register_member_hub(member, ids, badge)
        try:
            theirs = python_card(member)
        finally:
            go.unregister_member_hub(member)
        status, ours = rust_store.request("/__rs/agent/teams/hub", {
            "register": {"member_id": member, "group_ids": ids, "author": badge}, "unregister": True,
            "conv_id": member, "payload": {"questions": [{"id": "q"}], "conv_id": member}})
        assert status == 200 and ours == theirs, f"rust {ours} != python {theirs}"
    status, ours = rust_store.request("/__rs/agent/teams/hub", {"conv_id": "m1", "payload": {"conv_id": "m1"}})
    assert go.lookup_member_hub("m1") is None and ours == {"conv_id": "m1"}, "a member in no group turn adds nothing"


def test_the_refusals_are_pythons_words(team, rust_store) -> None:
    from backend.tools.panel import ducky_panel

    alone = _shown(_rust(rust_store, "ducky_agent_send", {"to": "m2", "message": "status?", "sender": "m1"}))[1]
    assert alone == {"status": "not_sent", "sender": "m1", "reason": ducky_panel.WORK_ALONE}, alone
    team()
    lead = _shown(_rust(rust_store, "ducky_agent_send", {"to": "m1", "message": "also do X", "sender": "lead"}))[1]
    assert lead == {"status": "not_sent", "sender": "lead", "reason": ducky_panel.LEAD_USES_PLAN}, lead

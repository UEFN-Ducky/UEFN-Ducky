"""Teams: the lane editor's checks refuse what Python refuses, and agent mail gets the
same answers (sent, held back as a repeat or a burst, a reply refused or closing its
thread). Tests taking ``account`` run signed out and signed in."""

from __future__ import annotations

import json
import re
import uuid
from typing import Any

import pytest

from backend.store.repos import chats

from .parity_harness import check_same, plain

_LIST = "_no_project"
_RID = re.compile(r'"[0-9a-f]{12}"')


def _chat(conv_id: str, **fields: Any) -> dict:
    return {"id": conv_id, "title": "Chat " + conv_id, "folder_id": "", "created": 10.0, "updated": 20.0, "sort_order": 1.0, **fields}


@pytest.fixture
def team(rust_store, python, account, monkeypatch):
    """A group (lead, m1, m2) with lanes, under fresh ids; Python's broker starts empty
    and wakes nobody."""
    from backend.agent import a2a_broker as broker
    from frontend.ui_web.chats import store

    for name in ("_inbox", "_ring", "_threads", "_sent_log", "_closed_unanswered", "_held", "_reports"):
        getattr(broker, name).clear()
    monkeypatch.setattr(broker, "_kick_delivery", lambda conv_id: None)
    monkeypatch.setattr(broker, "_show_in_group_chat", lambda *a: None)

    tag = uuid.uuid4().hex[:6]
    ids = {k: f"{k}-{tag}" for k in ("hub", "lead", "m1", "m2", "out")}
    store._repo()
    roster = [
        {"member_conv_id": ids["lead"], "name": "Lead"},
        {"member_conv_id": ids["m1"], "name": "One", "write_allowed": ["Content/A/**"], "lane_set_by": "user", "lane_set_at": 5.0},
        {"member_conv_id": ids["m2"], "write_allowed": ["Content/B/*/x.verse"]},
        "junk",
    ]
    for doc in (
        _chat(ids["hub"], is_group=True, leader_conv_id=ids["lead"], group_members=roster),
        _chat(ids["lead"]), _chat(ids["m1"], parent_conv_id=ids["hub"]), _chat(ids["m2"], parent_conv_id=ids["hub"]), _chat(ids["out"]),
    ):
        chats.conv_save(_LIST, dict(doc), messages=None)
    return ids


def _lane_checks(ids: dict) -> list:
    hub, m1, m2 = ids["hub"], ids["m1"], ids["m2"]
    return [
        (hub, m2, ["Content/A/Shop"]),  # contains m1's lane
        (hub, m2, "Content/A/x.verse, Content/C"),  # an exact file inside m1's folder
        (hub, m1, ["Content/B"]),  # maybe: m2's mid-path wildcard
        (hub, m1, ["Content/A/**", "./Content/A/"]),  # duplicates fold
        (hub, m1, ["../escape"]),
        (hub, m1, [" "]),
        (hub, m1, None),
        (hub, m1, []),
        (hub, "newcomer", ["Content/A/**"]),
        (m1, m1, ["Content/A"]),  # not a group
        ("nope", m1, []),
    ]


def test_lane_checks_refuse_as_python_does(team, python, rust_store) -> None:
    for args in _lane_checks(team):
        check_same(python, rust_store, "group_check_lane", *args)
    for gid in (team["hub"], team["m1"], "nope"):
        check_same(python, rust_store, "group_get_lanes", gid)


def _seen(answer: Any) -> Any:
    """A roster read without when it was read and the runner's view (Python's test panel
    has none)."""
    status, reply = plain(answer)
    for row in (reply.get("result") or {}).get("members") or []:
        row["observation"].pop("observed_at", None)
        row["observation"].pop("runtime", None)
    return status, reply


def test_the_roster_read_and_stop_team_are_the_same(team, python, rust_store) -> None:
    for gid in (team["hub"], team["m1"], "nope"):
        # Python first: its read may file the roster back with its folder, then both read that.
        theirs = _seen(python.call("group_members", gid))
        assert _seen(rust_store.call("group_members", gid)) == theirs, gid
    for gid in (team["hub"], team["m1"], "nope"):
        check_same(python, rust_store, "group_stop", gid)


def _scrub(answer: Any) -> Any:
    return json.loads(_RID.sub('"rid"', json.dumps(plain(answer))))


def test_agent_mail_gets_the_same_answers(team, python, rust_store) -> None:
    lead, m1, out = team["lead"], team["m1"], team["out"]
    seen: dict[str, list] = {}
    for backend in (python, rust_store):
        rows = []

        def call(*args: Any) -> Any:
            status, reply = backend.call(*args)
            assert status == 200, reply
            rows.append(_scrub(reply["result"]))
            return reply["result"]

        # Each backend under its own senders, so neither sees the other's mail.
        p = backend.name
        a, b = f"{lead}-{p}", f"{out}-{p}"
        ask = call("agent_send", a, b, "Can you check this?", True, "")
        rid = ask["value"]["response_id"]
        again = call("agent_send", a, b, "And this too?", True, "")
        assert again["value"]["response_id"] == rid  # one open request per pair
        call("agent_send", a, b, "both", True, rid)
        call("agent_send", a, b, "bad id", False, "0123456789ab")
        call("agent_send", f"{m1}-{p}", b, "stranger", False, rid)
        call("agent_send", a, b, "more on that", False, rid)  # a follow-up keeps it open
        call("agent_send", b, a, "Checked.", False, rid)  # the answer closes it
        call("agent_send", b, a, "Checked again.", False, rid)
        call("agent_send", a, b, "  can you CHECK this?  ")  # a repeat, held back
        call("agent_broker_call", "read_inbox", [b])
        call("agent_broker_call", "open_threads_for_receiver", [b])
        call("agent_broker_call", "nope", [])
        # When each was sent differs by nature.
        seen[p] = [[{k: v for k, v in r.items() if k not in ("enqueued_at", "created_at")} for r in row["value"]] if isinstance(row.get("value"), list) else row for row in rows]
    assert seen["rust"] == seen["python"]


def test_a_member_over_its_burst_is_held_back_and_its_lead_is_not(team, python, rust_store) -> None:
    """Teammates are read from the stored rosters by each backend."""
    lead, m1, m2 = team["lead"], team["m1"], team["m2"]
    for backend in (python, rust_store):
        answers = [backend.call("agent_send", m1, m2, f"step {k} done")[1]["result"] for k in range(5)]
        assert [a["value"].get("not_sent") for a in answers] == [None, None, None, None, "too_many"], (backend.name, answers)
        lead_answers = [backend.call("agent_send", lead, m1, f"task {k} for {backend.name}")[1]["result"] for k in range(6)]
        assert all(a["value"]["queued_for"] == m1 for a in lead_answers), (backend.name, lead_answers)
    assert _scrub(python.call("agent_send", m1, m2, "step 9 done")) == _scrub(rust_store.call("agent_send", m1, m2, "step 9 done"))

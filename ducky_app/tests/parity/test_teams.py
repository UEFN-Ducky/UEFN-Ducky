"""Teams: the lane editor's checks refuse what Python refuses, and agent mail gets the
same answers (sent, held back as a repeat or a burst, a reply refused or closing its
thread); seats, lanes and teammates' notes in the group chat match too. Tests taking
``account`` run signed out and signed in. No provider is called: seats use a profile
with no model of its own."""

from __future__ import annotations

import hashlib
import json
import os
import re
from typing import Any

import pytest

from backend.store.repos import chats

from .parity_harness import check_same, plain

_LIST = "_no_project"
_RID = re.compile(r'"[0-9a-f]{12}"')
_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


def _tag() -> str:
    """Ids for this test alone, the same each run: Python's recorded answers name them."""
    return hashlib.sha1(os.environ.get("PYTEST_CURRENT_TEST", "").encode()).hexdigest()[:6]


def _chat(conv_id: str, **fields: Any) -> dict:
    return {"id": conv_id, "title": "Chat " + conv_id, "folder_id": "", "created": 10.0, "updated": 20.0, "sort_order": 1.0, **fields}


@pytest.fixture(autouse=True)
def _project_roots(monkeypatch):
    """test_files_writer's lanes.reset_for_tests() leaves no project roots; put the app's back."""
    from backend.workspace import lanes

    monkeypatch.setattr(lanes, "_roots_source", lanes._default_project_roots)


@pytest.fixture
def team(rust_store, python, account, monkeypatch, tmp_path):
    """A group (lead, m1, m2) with lanes, under fresh ids, on a temp island (never the
    person's open project); Python's broker starts empty and wakes nobody."""
    from backend.agent import a2a_broker as broker
    from frontend.settings import PanelSettings
    from frontend.ui_web.chats import store

    island = tmp_path / "isle"
    island.mkdir()
    monkeypatch.setenv("UEFN_DUCKY_PROJECT_ROOT", str(island))
    settings = PanelSettings.load()
    settings.uefn_project_root = str(island)
    settings.save()

    for name in ("_inbox", "_ring", "_threads", "_sent_log", "_closed_unanswered", "_held", "_reports"):
        getattr(broker, name).clear()
    monkeypatch.setattr(broker, "_kick_delivery", lambda conv_id: None)
    monkeypatch.setattr(broker, "_show_in_group_chat", lambda *a: None)

    store._repo()
    return _seed(_tag())


def _seed(tag: str, *, folder: bool = False, leader: bool = True) -> dict:
    """hub (lead, m1, m2 with lanes, and a junk row) and a chat outside it. ``folder``:
    the hub has its group folder, as a group made in the sidebar does."""
    ids = {k: f"{k}-{tag}" for k in ("hub", "lead", "m1", "m2", "out")}
    folder_id = f"f-{tag}" if folder else ""
    if folder:
        kept = [f for f in chats.folders_get(_LIST) if f.get("id") != folder_id]
        chats.folders_replace(_LIST, [*kept, {"id": folder_id, "name": "Team", "parent_id": "", "sort_order": 1.0, "group_hub_id": ids["hub"]}])
    roster = [
        {"member_conv_id": ids["lead"], "name": "Lead"},
        {"member_conv_id": ids["m1"], "name": "One", "write_allowed": ["Content/A/**"], "lane_set_by": "user", "lane_set_at": 5.0},
        {"member_conv_id": ids["m2"], "write_allowed": ["Content/B/*/x.verse"]},
        "junk",
    ]
    for doc in (
        _chat(ids["hub"], is_group=True, leader_conv_id=ids["lead"] if leader else "", group_members=roster if leader else [], folder_id=folder_id),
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
        rows = json.loads(json.dumps(rows).replace(f"-{p}", "-BACKEND"))  # each backend's own senders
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


# runtime: Python's harness has no run bridge (list_running_agents fails: "unknown");
# Rust always knows ("idle"). Not a difference the app shows.
_WHEN = ("lane_set_at", "set_at", "updated", "ts", "observed_at", "runtime")


def _same_shape(answer: Any, tag: str) -> Any:
    """An answer with this backend's ids as placeholders: its tag, then each new chat's
    uuid in the order it first shows; and no times."""
    # sorted keys: Python's answer replays from a golden saved that way, so both number alike
    text = json.dumps(plain(answer), sort_keys=True).replace(tag, "TAG")
    for n, found in enumerate(dict.fromkeys(_UUID.findall(text))):
        text = text.replace(found, f"new{n}")

    def strip(value: Any) -> Any:
        if isinstance(value, dict):
            return {k: strip(v) for k, v in value.items() if k not in _WHEN}
        if isinstance(value, list):
            return [strip(v) for v in value]
        return value

    return strip(json.loads(text))


def _each(python, rust_store, run) -> None:
    """``run(backend, ids)`` on a fresh team per backend; their answers match."""
    seen = {}
    for backend in (python, rust_store):
        tag = f"{_tag()}{backend.name}"
        seen[backend.name] = [_same_shape(a, tag) for a in run(backend, tag)]
    assert seen["rust"] == seen["python"]


def test_lanes_are_set_and_authorised_the_same(team, python, rust_store) -> None:
    def run(backend, tag):
        ids = _seed(tag)
        hub, m1, m2 = ids["hub"], ids["m1"], ids["m2"]
        return [
            backend.call("group_set_member_lane", hub, m2, ["Content/C/**"]),
            backend.call("group_set_member_lane", hub, m2, ["Content/A/Shop"]),  # inside m1's lane
            backend.call("group_set_member_lane", hub, m2, ["Content/A/Shop"], True),
            backend.call("group_set_member_lane", hub, m1, None),
            backend.call("group_set_member_lane", hub, "ghost", []),
            backend.call("group_set_member_lane", m1, m1, []),
            backend.call("group_get_lanes", hub),
            backend.call("group_lane_authorities", hub),
            backend.call("group_lane_authorities", m1),
        ]

    _each(python, rust_store, run)


def test_seats_are_invited_and_reused_the_same(team, python, rust_store) -> None:
    def run(backend, tag):
        ids = _seed(tag, folder=True, leader=False)
        hub = ids["hub"]
        out = [backend.call("group_invite", hub, "verse-coder")]  # the first one leads
        first = out[0][1]["result"]["member"]["member_conv_id"]
        out += [
            backend.call("group_invite", hub, "verse-coder"),
            backend.call("group_invite", hub, "level-designer", "", None, "Verse Coder"),
            backend.call("group_invite", hub, "no-such-profile"),
            backend.call("group_invite", hub, "level-designer", "", ["../escape"]),
            backend.call("group_invite", hub, "level-designer", "", ["Content/L/**"]),
            backend.call("group_invite", ids["m1"], "verse-coder"),
            backend.call("group_seat_profile", hub, "verse-coder"),  # its idle seat
            backend.call("group_seat_profile", hub, "verse-coder", "", None, True, "", "Search lead"),
            backend.call("group_seat_profile", hub, "verse-coder", "", None, False, first),
            backend.call("group_seat_profile", hub, "no-such-profile"),
        ]
        return out

    _each(python, rust_store, run)


def test_a_teammates_message_shows_in_their_group_chat(team, python, rust_store) -> None:
    def run(backend, tag):
        ids = _seed(tag)
        hub, m1, m2, out = ids["hub"], ids["m1"], ids["m2"], ids["out"]
        answers = [
            backend.call("post_team_message", m1, m2, "## Done\n- **all** of `it`\n```\ncode\n```"),
            backend.call("post_team_message", out, m1, "not a teammate"),
            backend.call("post_team_message", m1, m2, "   "),
            backend.call("post_team_message", m1, "gone", "hi"),
        ]
        note = (chats.conv_get(hub, project_id=_LIST, with_messages=True) or {}).get("messages", [])[-1]
        return [*answers, {"content": note.get("content"), "author": note.get("author"), "side": note.get("side_chat_announce")}]

    _each(python, rust_store, run)

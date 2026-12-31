"""Who leads a live team, and stopping a team without its lead."""

from __future__ import annotations

from types import SimpleNamespace

from frontend.ui_web import team_keeper as keeper


def test_an_owner_whose_swarm_failed_leads_no_team(monkeypatch) -> None:
    # Nov 3 2026: the swarm build failed and archived its group and seats, the owner stayed
    # its leader and worked the plan alone; the keeper sent "Nothing in your plan can move"
    # and "Your team has been working for 47 minutes" with "Working: none · Idle: none".
    from frontend.ui_web.chats import conversations as chat_convs

    def group(gid, leader, members, folder=""):
        return SimpleNamespace(id=gid, is_group=True, leader_conv_id=leader, folder_id=folder,
                               group_members=[{"member_conv_id": m} for m in members])

    convs = [
        group("g-failed", "solo", ["seat-1"], folder="archive"),  # the rolled-back swarm
        SimpleNamespace(id="seat-1", is_group=False, folder_id="archive"),
        group("g-gone", "solo2", ["deleted-seat"]),  # its only member was deleted
        group("g-live", "lead", ["member", "lead"]),
        SimpleNamespace(id="member", is_group=False, folder_id="f"),
        SimpleNamespace(id="solo", is_group=False, folder_id=""),
        SimpleNamespace(id="solo2", is_group=False, folder_id=""),
        SimpleNamespace(id="lead", is_group=False, folder_id=""),
    ]
    monkeypatch.setattr(chat_convs, "list_all_conversation_metadata", lambda root=None: convs)
    assert keeper._staffed_leaders("C:/island") == {"lead"}


def test_stopping_a_team_never_stops_its_lead(monkeypatch) -> None:
    from frontend.ui_web import group_orchestrator
    from frontend.ui_web.agent_turns.testing import patch_turns
    from frontend.ui_web.chats import conversations as chat_convs

    convs = {
        "team": SimpleNamespace(id="team", is_group=True, leader_conv_id="coord"),
        "sub": SimpleNamespace(id="sub", is_group=True, leader_conv_id="sublead"),
    }
    rows = {"team": [{"member_conv_id": "coord"}, {"member_conv_id": "a"}, {"member_conv_id": "sub", "is_group": True}],
            "sub": [{"member_conv_id": "sublead"}, {"member_conv_id": "b"}, {"member_conv_id": "coord"}]}
    monkeypatch.setattr(chat_convs, "load_conversation", lambda cid, **kw: convs.get(cid))
    monkeypatch.setattr(group_orchestrator, "is_group_conversation", lambda conv: conv.is_group)
    monkeypatch.setattr(group_orchestrator, "group_and_nested_ids", lambda gid: [gid, "sub"])
    monkeypatch.setattr(group_orchestrator, "group_members", lambda conv: rows[conv.id])
    patch_turns(monkeypatch, "is_agent_running", lambda cid: True)
    cancelled: list[str] = []
    res = keeper.stop_team("team", cancelled.append)
    assert res["ok"] and "coord" not in cancelled  # the lead's turn keeps running
    assert cancelled == ["a", "sublead", "b"]  # members and nested leads stop
    assert keeper.stop_team("a", cancelled.append)["ok"] is False

"""Which chats lead a live team, and stopping one. The keeper that wakes a team's members and its
lead is Rust's (``native_launcher/crates/backend/src/agent/teams/keep.rs``)."""

from __future__ import annotations

from typing import Any, Callable


def _team_leaders(project_root: str | None) -> set[str]:
    """Leaders of a live team: a group that isn't archived and seats at least one live member
    (a chat or a nested group, not archived or deleted) besides its leader. Nov 3 2026: a swarm
    that failed to build archived its group and seats but kept the owner as its leader, and
    the keeper nagged that owner, working the plan alone, about a team ("Working: none")."""
    from frontend.archive_folder import is_archive_folder_id
    from frontend.ui_web.group_orchestrator import group_members, is_group_conversation
    from frontend.ui_web.chats.conversations import list_all_conversation_metadata

    convs = list(list_all_conversation_metadata(project_root))
    live = {str(getattr(c, "id", "")) for c in convs if not is_archive_folder_id(str(getattr(c, "folder_id", "") or ""))}
    leaders: set[str] = set()
    for conv in convs:
        if not is_group_conversation(conv) or str(getattr(conv, "id", "")) not in live:
            continue
        lid = (getattr(conv, "leader_conv_id", None) or "").strip()
        if lid and any(m["member_conv_id"] in live and m["member_conv_id"] != lid for m in group_members(conv)):
            leaders.add(lid)
    return leaders


def _staffed_leaders(project_root: str | None) -> set[str]:
    """Leaders of live groups that hold at least one other live member (``_team_leaders``)."""
    try:
        return _team_leaders(project_root)
    except Exception:
        return set()


def stop_team(group_id: str, cancel: Callable[[str], Any]) -> dict[str, Any]:
    """Stop every running member's turn in a group and the groups nested in it, never the
    group's lead (it is often the one stopping its team). Oct 24 2026: stopping a team also
    stopped its lead. Nothing is deleted; members can be started again."""
    from frontend.ui_web.agent_turns.state import is_agent_running
    from frontend.ui_web.group_orchestrator import group_and_nested_ids, group_members, is_group_conversation
    from frontend.ui_web.chats.conversations import load_conversation

    gid = (group_id or "").strip()
    group = load_conversation(gid)
    if group is None or not is_group_conversation(group):
        return {"ok": False, "error": "Not a group chat"}
    lead = str(getattr(group, "leader_conv_id", "") or "").strip()
    ids = group_and_nested_ids(gid)
    stopped: list[str] = []
    for hub_id in ids:
        hub = load_conversation(hub_id)
        if hub is None:
            continue
        for row in group_members(hub):
            cid = str(row.get("member_conv_id") or "").strip()
            if not cid or cid == lead or row.get("is_group") or cid in stopped or not is_agent_running(cid):
                continue
            cancel(cid)
            stopped.append(cid)
    return {"ok": True, "stopped": len(stopped), "groups": len(ids), "stopped_ids": stopped, "lead_kept": lead}

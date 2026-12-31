"""A group chat's members and the notes their own turns leave in it. Ducky-Backend runs the group's turns."""

from __future__ import annotations

import re
import hashlib
import threading
import time
from typing import Any, Callable

from frontend.ui_web.chats.conversations import load_conversation
from frontend.ui_web.chats.saves import append_message, save_conversation

PushFn = Callable[[dict[str, Any]], None]

_MEMBER_COLORS = (
    "#7aa2f7",
    "#9ece6a",
    "#e0af68",
    "#bb9af7",
    "#f7768e",
    "#7dcfff",
    "#ff9e64",
    "#c0caf5",
)


def member_color_for_index(index: int) -> str:
    return _MEMBER_COLORS[index % len(_MEMBER_COLORS)]


def is_group_conversation(conv: Any) -> bool:
    return bool(getattr(conv, "is_group", False))


def normalize_member(raw: dict[str, Any], *, index: int = 0) -> dict[str, Any]:
    return {
        "member_conv_id": str(raw.get("member_conv_id") or "").strip(),
        "profile_id": str(raw.get("profile_id") or "").strip(),
        # Role / profile handle (unique for @mentions).
        "name": str(raw.get("name") or "").strip() or "Ducky",
        # Duck identity shown in the strip / bubbles.
        "ducky_name": str(raw.get("ducky_name") or "").strip(),
        "ducky_style": str(raw.get("ducky_style") or "").strip(),
        # Qualified "backend:model" for strip pickers (optional).
        "model": str(raw.get("model") or "").strip(),
        "coding_agent": str(raw.get("coding_agent") or "").strip(),
        "tts_voice": str(raw.get("tts_voice") or "").strip(),
        "tts_speed": float(raw.get("tts_speed") or 0.0),
        "color": str(raw.get("color") or "").strip() or member_color_for_index(index),
        # Nested group hub — one representative speaks for the whole subgroup.
        "is_group": bool(raw.get("is_group")),
        # Write lane: None = unrestricted, [] = read-only, else gitignore-style globs.
        "write_allowed": _normalize_lane_field(raw.get("write_allowed")),
        "lane_set_by": str(raw.get("lane_set_by") or "").strip(),
        "lane_set_at": float(raw.get("lane_set_at") or 0.0),
        # The project the lane's relative globs mean (open when it was set).
        "lane_root": str(raw.get("lane_root") or "").strip(),
    }


def _normalize_lane_field(raw: Any) -> list[str] | None:
    if raw is None or isinstance(raw, bool):
        return None
    if not isinstance(raw, (list, tuple, str)):
        return []
    from backend.workspace.lanes import LaneGlobError, normalize_lane

    try:
        return normalize_lane(list(raw) if not isinstance(raw, str) else raw)
    except LaneGlobError:
        # A lane that no longer parses (its project left the list) keeps what still
        # does; it never turns into unrestricted.
        kept: list[str] = []
        for item in [raw] if isinstance(raw, str) else raw:
            try:
                kept += normalize_lane(item) or []
            except LaneGlobError:
                continue
        return sorted(set(kept))


def group_members(conv: Any) -> list[dict[str, Any]]:
    raw = getattr(conv, "group_members", None) or []
    out: list[dict[str, Any]] = []
    for i, row in enumerate(raw):
        if isinstance(row, dict):
            out.append(normalize_member(row, index=i))
    return out


def save_group_roster(
    group: Any,
    rows: list[dict[str, Any]],
    project_root: str | None = None,
    *,
    load: Callable[[str], Any] | None = None,
    save: Callable[[Any], Any] | None = None,
) -> list[dict[str, Any]]:
    """Save a hub's roster without putting back an older lane: each member's lane fields
    come from the newer of ``rows`` and the stored roster (see ``keep_stored_lanes``).
    Every roster save goes through here; ``load`` / ``save`` default to the chat store."""
    from backend.workspace.lanes import keep_stored_lanes
    from frontend.ui_web.chats.conversations import load_conversation_meta
    from frontend.ui_web.chats.store import _conversation_lock
    with _conversation_lock(group.id):
        stored = (load or (lambda cid: load_conversation_meta(cid, project_root)))(group.id)
        if stored is not None and stored is not group:
            rows = keep_stored_lanes(rows, getattr(stored, "group_members", None) or [])
        rows = [normalize_member(row, index=i) if isinstance(row, dict) else row for i, row in enumerate(rows)]
        group.group_members = rows
        if save is None:
            save_conversation(group, project_root)
        else:
            save(group)
    return rows


def group_and_nested_ids(group_id: str, project_root: str | None = None) -> list[str]:
    """This group, then every group inside it at any depth (cycle-safe).

    Inside = a hub whose parent_conv_id leads here (groups made in a group's folder), or a
    nested-group row in a roster (teams made before those hubs had a parent).
    """
    from frontend.ui_web.chats.conversations import load_conversation_meta
    from frontend.ui_web.chats.groups import conversation_descendant_ids
    root = (group_id or "").strip()
    if not root:
        return []
    found = [root]
    queue = [root, *conversation_descendant_ids(root, project_root)]
    seen: set[str] = set()
    while queue:
        cid = queue.pop(0)
        if cid in seen:
            continue
        seen.add(cid)
        conv = load_conversation_meta(cid, project_root)
        if conv is None or not is_group_conversation(conv):
            continue
        if cid not in found:
            found.append(cid)
        queue += [m["member_conv_id"] for m in group_members(conv) if m["is_group"] and m["member_conv_id"]]
    return found


def _group_folder_id(group_id: str, project_root: str | None = None) -> str:
    from frontend.ui_web.chats.groups import island_for_conversation

    gid = (group_id or "").strip()
    if not gid:
        return ""
    _convs, folders = island_for_conversation(gid, project_root)
    for folder in folders:
        if (getattr(folder, "group_hub_id", None) or "").strip() == gid:
            return folder.id
    conv = load_conversation(gid, project_root=project_root)
    return (getattr(conv, "folder_id", None) or "").strip() if conv else ""


def stays_with_outer_group(
    conv: Any, folder_id: str, folders: list[Any], by_id: dict[str, Any] | None = None
) -> bool:
    """True when ``conv`` leads the group whose folder it sits in, and ``folder_id`` is a
    group nested inside that one. A lead that also leads (or joins) its subgroups stays at
    the top of its own group instead of being pulled into each subgroup in turn."""
    home = (getattr(conv, "folder_id", None) or "").strip()
    target = (folder_id or "").strip()
    if not home or not target or home == target:
        return False
    rows = {f.id: f for f in folders}
    hub = (getattr(rows.get(home), "group_hub_id", None) or "").strip()
    if not hub:
        return False
    hub_conv = (by_id or {}).get(hub) or load_conversation(hub)
    if hub_conv is None or (getattr(hub_conv, "leader_conv_id", None) or "").strip() != conv.id:
        return False
    seen: set[str] = set()
    cur = (getattr(rows.get(target), "parent_id", None) or "").strip()
    while cur and cur not in seen:
        if cur == home:
            return True
        seen.add(cur)
        cur = (getattr(rows.get(cur), "parent_id", None) or "").strip()
    return False


def _rehome_group_roster(group: Any) -> bool:
    """Put roster chats on the group's island. Returns whether any moved."""
    from frontend.ui_web.chats import groups as _chat_groups, store as _chat_store
    if not _chat_store._use_db() or not is_group_conversation(group):
        return False
    gid = str(group.id)
    home = (_chat_store._repo().conv_project_id(gid) or "").strip()
    if not home:
        return False
    moved = False
    for row in group_members(group):
        cid = str(row.get("member_conv_id") or "").strip()
        if not cid or cid == gid or row.get("is_group"):
            continue
        if (_chat_store._repo().conv_project_id(cid) or "") == home:
            continue
        member = load_conversation(cid)
        if member is None:
            continue
        _chat_groups.adopt_group_project(member, gid)
        moved = True
    return moved


def sync_group_members_from_folder(group: Any, project_root: str | None = None) -> list[dict[str, Any]]:
    """Rebuild group_members from chats + nested group folders inside the group folder."""
    from frontend.ui_web.chats.groups import island_for_conversation

    if not group or not is_group_conversation(group):
        return []
    group_id = str(group.id)
    # Roster rows can point at chats filed on the open island. Move them home
    # before the folder scan, or the scan drops them and the top strip desyncs.
    _rehome_group_roster(group)
    folder_id = _group_folder_id(group_id, project_root)
    if not folder_id:
        return group_members(group)

    all_convs, folders = island_for_conversation(group_id, project_root)
    by_id = {c.id: c for c in all_convs}
    existing = {
        m["member_conv_id"]: m
        for m in group_members(group)
        if m.get("member_conv_id")
    }
    new_rows: list[dict[str, Any]] = []

    for conv in all_convs:
        if (getattr(conv, "folder_id", None) or "") != folder_id:
            continue
        if conv.id == group_id or getattr(conv, "is_group", False):
            continue
        # Subagents nest under a non-group parent — never group members.
        parent_id = (getattr(conv, "parent_conv_id", None) or "").strip()
        if parent_id:
            parent = by_id.get(parent_id)
            if parent is not None and not is_group_conversation(parent):
                continue
        prev = existing.get(conv.id) or {}
        name = (
            str(prev.get("name") or "").strip()
            or str(getattr(conv, "ducky_name", None) or "").strip()
            or str(conv.title or "").strip()
            or "Ducky"
        )
        row = normalize_member(
            {
                **prev,
                "member_conv_id": conv.id,
                "name": name,
                "ducky_name": str(getattr(conv, "ducky_name", None) or prev.get("ducky_name") or ""),
                "ducky_style": str(getattr(conv, "ducky_style", None) or prev.get("ducky_style") or ""),
                "model": str(getattr(conv, "model", None) or prev.get("model") or ""),
                "coding_agent": str(getattr(conv, "coding_agent", None) or prev.get("coding_agent") or ""),
                "tts_voice": str(getattr(conv, "tts_voice", None) or prev.get("tts_voice") or ""),
                "tts_speed": float(getattr(conv, "tts_speed", None) or prev.get("tts_speed") or 0.0),
                "profile_id": str(
                    prev.get("profile_id") or getattr(conv, "profile_id", None) or ""
                ),
                "is_group": False,
            },
            index=len(new_rows),
        )
        new_rows.append(row)
        if not parent_id:
            conv.parent_conv_id = group_id
            save_conversation(conv, project_root)

    for folder in folders:
        hub = (getattr(folder, "group_hub_id", None) or "").strip()
        if not hub or hub == group_id:
            continue
        if (folder.parent_id or "") != folder_id:
            continue
        prev = existing.get(hub) or {}
        label = str(folder.name or prev.get("name") or "Group").strip() or "Group"
        new_rows.append(
            normalize_member(
                {
                    **prev,
                    "member_conv_id": hub,
                    "name": label,
                    "ducky_name": label,
                    "profile_id": str(prev.get("profile_id") or ""),
                    "is_group": True,
                },
                index=len(new_rows),
            )
        )

    # An outer group's lead on this roster is filed in its own group, not this folder.
    present_ids = {str(r.get("member_conv_id") or "") for r in new_rows}
    for mid, prev in existing.items():
        conv = by_id.get(mid)
        if mid in present_ids or conv is None or prev.get("is_group"):
            continue
        if stays_with_outer_group(conv, folder_id, folders, by_id):
            new_rows.append(normalize_member(dict(prev), index=len(new_rows)))

    # Designated leader must stay on the IN THIS CHAT roster (people + groups).
    # Sync used to rebuild only from folder contents and could orphan leader_conv_id.
    leader_id = (getattr(group, "leader_conv_id", None) or "").strip()
    if leader_id and leader_id != group_id:
        present = {str(r.get("member_conv_id") or "") for r in new_rows}
        if leader_id not in present:
            leader = by_id.get(leader_id) or load_conversation(leader_id, project_root=project_root)
            if leader is not None:
                prev = existing.get(leader_id) or {}
                if getattr(leader, "is_group", False):
                    label = (
                        str(prev.get("name") or "").strip()
                        or str(getattr(leader, "ducky_name", None) or "").strip()
                        or str(leader.title or "").strip()
                        or "Group"
                    )
                    new_rows.insert(
                        0,
                        normalize_member(
                            {
                                **prev,
                                "member_conv_id": leader_id,
                                "name": label,
                                "ducky_name": label,
                                "profile_id": str(prev.get("profile_id") or ""),
                                "is_group": True,
                            },
                            index=0,
                        ),
                    )
                else:
                    # A designated leader is a pointer, not a folder member to move.
                    # It may lead multiple groups, so keep its folder and parent untouched.
                    name = (
                        str(prev.get("name") or "").strip()
                        or str(getattr(leader, "ducky_name", None) or "").strip()
                        or str(leader.title or "").strip()
                        or "Ducky"
                    )
                    new_rows.insert(
                        0,
                        normalize_member(
                            {
                                **prev,
                                "member_conv_id": leader_id,
                                "name": name,
                                "ducky_name": str(
                                    getattr(leader, "ducky_name", None) or prev.get("ducky_name") or ""
                                ),
                                "ducky_style": str(
                                    getattr(leader, "ducky_style", None) or prev.get("ducky_style") or ""
                                ),
                                "model": str(getattr(leader, "model", None) or prev.get("model") or ""),
                                "coding_agent": str(
                                    getattr(leader, "coding_agent", None) or prev.get("coding_agent") or ""
                                ),
                                "tts_voice": str(
                                    getattr(leader, "tts_voice", None) or prev.get("tts_voice") or ""
                                ),
                                "tts_speed": float(
                                    getattr(leader, "tts_speed", None) or prev.get("tts_speed") or 0.0
                                ),
                                "profile_id": str(prev.get("profile_id") or ""),
                                "is_group": False,
                            },
                            index=0,
                        ),
                    )
        else:
            # Keep leader first among people + nested groups.
            lead_row = next(r for r in new_rows if r.get("member_conv_id") == leader_id)
            new_rows = [lead_row, *[r for r in new_rows if r.get("member_conv_id") != leader_id]]

    return save_group_roster(group, new_rows, project_root)


def reconcile_group_rosters_from_folders(project_root: str | None = None) -> list[str]:
    """Rebuild every group roster from its folder; clear parent on duckies that left."""
    from frontend.ui_web.chats.conversations import list_conversations
    from frontend.ui_web.chats.folders import load_folders
    hub_ids: list[str] = []
    folder_of_hub: dict[str, str] = {}
    for folder in load_folders(project_root):
        hub = (getattr(folder, "group_hub_id", None) or "").strip()
        if not hub:
            continue
        folder_of_hub[hub] = folder.id
        group = load_conversation(hub, project_root=project_root)
        if not group or not is_group_conversation(group):
            continue
        sync_group_members_from_folder(group, project_root)
        hub_ids.append(hub)

    hub_set = set(hub_ids)
    for conv in list_conversations(project_root=project_root):
        if is_group_conversation(conv):
            continue
        parent = (getattr(conv, "parent_conv_id", None) or "").strip()
        if not parent or parent not in hub_set:
            continue
        expected = folder_of_hub.get(parent, "")
        if (getattr(conv, "folder_id", None) or "") == expected:
            continue
        conv.parent_conv_id = ""
        save_conversation(conv, project_root)
    return hub_ids


def group_leader_member(
    group: Any, members: list[dict[str, Any]] | None = None
) -> dict[str, Any] | None:
    """Return the designated leader roster row, or the first leaf as fallback."""
    rows = members if members is not None else group_members(group)
    if not rows:
        return None
    leader_id = (getattr(group, "leader_conv_id", None) or "").strip()
    if leader_id:
        for m in rows:
            if str(m.get("member_conv_id") or "").strip() == leader_id:
                return m
    # Prefer a non-nested-group leaf for the fallback spokesperson.
    for m in rows:
        if not m.get("is_group"):
            return m
    return rows[0]


_MD_TABLE_RULE = re.compile(r"^\|?\s*:?-{2,}:?\s*(?:\|\s*:?-{2,}:?\s*)*\|?$")
_MD_BLOCK_MARK = re.compile(r"^(?:#{1,6}\s+|>\s?|\[![A-Za-z]+\]\s*|[-*+]\s+|\d+[.)]\s+)+")


def _note_preview(text: str, limit: int) -> str:
    """A reply squeezed onto one line for a group-chat note.

    A reply that opened with ``## Title`` used to render as one giant heading once its
    lines were joined, and quotes, callouts, bullets and tables showed their marks mid-line.
    Block marks go; inline bold and code stay, never cut open by the limit.
    """
    parts: list[str] = []
    for raw in (text or "").splitlines():
        line = raw.strip()
        if not line or line.startswith("```") or _MD_TABLE_RULE.match(line):
            continue
        heading = line.startswith("#")
        line = _MD_BLOCK_MARK.sub("", line).strip()
        if line.startswith("|"):
            line = ", ".join(cell.strip() for cell in line.strip("|").split("|") if cell.strip())
        if not line:
            continue
        if heading and line[-1] not in ".:!?…":
            line += ":"
        parts.append(line)
    out = " ".join(parts)
    if len(out) <= limit:
        return out
    out = out[: limit - 1].rstrip()
    for mark in ("`", "**"):
        if out.count(mark) % 2:
            out = out[: out.rfind(mark)].rstrip()
    return out + "…"


def is_group_turn_prompt(text: str) -> bool:
    """True for orchestrator-injected member turns (not a private user DM)."""
    t = (text or "").strip()
    return t.startswith('You are "') and "multi-ducky group chat" in t


def _message_plain_text(msg: dict[str, Any]) -> str:
    if msg.get("group_briefing"):
        return ""
    text = msg.get("text")
    if isinstance(text, str) and text.strip():
        return text.strip()
    content = msg.get("content")
    if isinstance(content, str):
        return content.strip()
    return ""


_announcement_lock = threading.RLock()
_announced_turns: dict[tuple[str, str], str] = {}


def announce_private_member_talk(member_conv_id: str, *, push: PushFn | None = None,
                                project_root: str | None = None) -> bool:
    with _announcement_lock:
        return _announce_private_member_talk(member_conv_id, push=push, project_root=project_root)


_SENDER_LINE = re.compile(r"^\[ducky:agent-message\] from (?:(.*?) \(chat [^)\s]+\)|chat (\S+))")
_FENCE_LINE = re.compile(r"^(?:\[ducky:untrusted-content [^\]]*\].*|<<<(?:end )?(?:untrusted:[\w-]+|agent-text)>>>)$")


def _turn_origin(plain: str) -> tuple[str, str]:
    """(who asked, what they asked) for the user row that started a member's turn.

    Rows another ducky or Ducky itself posted carry a protocol header; anything else the
    person typed in that chat.
    """
    if plain.startswith("[Team plan]"):
        return "Team plan update", plain[len("[Team plan]"):].strip()
    if plain.startswith("[Ducky keeper]"):
        return "Ducky keeper", plain[len("[Ducky keeper]"):].strip()
    if plain.startswith("Reports you have not acted on"):
        return "Reports waiting", plain[len("Reports you have not acted on"):].strip(" :\n")
    if plain.startswith("[ducky:agent-notice]"):
        lines = [ln[len("[ducky:agent-notice]"):].strip() for ln in plain.splitlines()
                 if ln.startswith("[ducky:agent-notice]")]
        return "Team notice", " ".join(lines[:1])
    if plain.startswith("[ducky:agent-message]"):
        sender, kind = "Another ducky", "Message from"
        body: list[str] = []
        for line in plain.splitlines():
            match = _SENDER_LINE.match(line.strip())
            if match:
                sender = (match.group(1) or f"chat {(match.group(2) or '')[:8]}").strip()
                continue
            if line.startswith("[ducky:agent-message]"):
                if "assignment from your group leader" in line:
                    kind = "Assignment from"
                elif "Urgent, from your group leader" in line:
                    kind = "Urgent from"
                elif "This answers your request" in line and kind != "Assignment from":
                    kind = "Answer from"
                continue
            if not _FENCE_LINE.match(line.strip()):
                body.append(line)
        return f"{kind} {sender}", "\n".join(body).strip()
    return "The user asked me privately", plain


def _hub_chain(group_id: str, project_root: str | None = None) -> list[tuple[str, list[str], list[str]]]:
    """The member's own group, then every group above it, as (hub id, names of the groups
    between that hub and the member, their hub ids). The member's own group has none."""
    from frontend.ui_web.chats.groups import island_for_conversation

    _convs, folders = island_for_conversation(group_id, project_root)
    by_hub = {(f.group_hub_id or "").strip(): f for f in folders if (getattr(f, "group_hub_id", None) or "").strip()}
    by_id = {f.id: f for f in folders}
    chain: list[tuple[str, list[str], list[str]]] = []
    labels: list[str] = []
    ids: list[str] = []
    hub = group_id
    while hub and hub not in {c[0] for c in chain}:
        chain.append((hub, list(labels), list(ids)))
        folder = by_hub.get(hub)
        if folder is None:
            break
        labels.insert(0, str(folder.name or "Group"))
        ids.insert(0, hub)
        parent = by_id.get((folder.parent_id or "").strip())
        hub = (getattr(parent, "group_hub_id", None) or "").strip() if parent is not None else ""
    return chain


def post_team_message(sender_id: str, receiver_id: str, body: str, *, push: PushFn | None = None) -> bool:
    """A message one team member sends another also shows in their group chat, the moment
    it is sent: the group they share and every group above it. The team talks where the
    person reads (and Live mode reads it out), not only in private inboxes."""
    sender = load_conversation(sender_id)
    receiver = load_conversation(receiver_id)
    text = (body or "").strip()
    if sender is None or receiver is None or not text:
        return False
    sender_hub = (getattr(sender, "parent_conv_id", None) or "").strip()
    receiver_hub = (getattr(receiver, "parent_conv_id", None) or "").strip()
    if not sender_hub or not receiver_hub:
        return False
    receiver_hubs = {hub for hub, _path, _ids in _hub_chain(receiver_hub)}
    shared = [(hub, path, ids) for hub, path, ids in _hub_chain(sender_hub) if hub in receiver_hubs]
    if not shared:
        return False
    group = load_conversation(sender_hub)
    speaker: dict[str, Any] = next(
        (dict(row) for row in group_members(group) if str(row.get("member_conv_id") or "") == sender_id), {}
    ) if group is not None else {}
    speaker = speaker or {"member_conv_id": sender_id, "name": str(getattr(sender, "ducky_name", None) or sender.title or "Ducky")}
    if not speaker.get("tts_voice"):
        speaker["tts_voice"] = str(getattr(sender, "tts_voice", None) or "")
    to = str(getattr(receiver, "ducky_name", None) or getattr(receiver, "title", None) or "a teammate")
    note = f"*To {to}:* {_note_preview(text, 600)}"
    push = push or _panel_push()
    for hub_id, path, id_path in shared:
        hub = load_conversation(hub_id)
        if hub is None or not is_group_conversation(hub):
            continue
        # The sender's path from this hub: the groups between it and the sender's own group.
        author = author_payload({**speaker, "group_path": path, "group_id_path": id_path})
        append_group_assistant(hub, text=note, author=author, side_chat_announce=True)
        if push is not None:
            push({"type": "assistant_done", "conv_id": hub_id, "author": author, "text": note, "note": True})
    return True


def _panel_push() -> PushFn | None:
    try:
        from frontend.ui_web.agent_turns.push import get_panel_push

        return get_panel_push()
    except Exception:
        return None


def _announce_private_member_talk(
    member_conv_id: str,
    *,
    push: PushFn | None = None,
    project_root: str | None = None,
) -> bool:
    """After a member's turn, post who asked it what and what it said on its group chat
    and on every group above it, so each group chat is an overview of the work below.

    The note names who really asked (the person, the group's lead, another ducky, the
    team plan). Roundtable turns post themselves; briefings are copies of the feed.
    """
    mid = (member_conv_id or "").strip()
    if not mid:
        return False
    member = load_conversation(mid, project_root=project_root)
    if not member or is_group_conversation(member):
        return False
    group_id = (getattr(member, "parent_conv_id", None) or "").strip()
    if not group_id:
        return False
    group = load_conversation(group_id, project_root=project_root)
    if not group or not is_group_conversation(group):
        return False

    asked = ""
    origin = ""
    reply = ""
    for msg in reversed(list(getattr(member, "messages", None) or [])):
        role = msg.get("role")
        if role == "assistant":
            if not reply:
                content = msg.get("content") or msg.get("text") or ""
                if isinstance(content, str) and content.strip():
                    reply = content.strip()
            continue
        if role == "user":
            if not reply:
                return False
            if msg.get("group_briefing"):
                return False
            plain = _message_plain_text(msg)
            if not plain:
                return False
            if is_group_turn_prompt(plain):  # Ducky-Backend posts a group turn's answer itself
                return False
            origin, asked = _turn_origin(plain)
            break
    if not origin or not reply:
        return False
    signature = hashlib.sha256(repr((len(member.messages), asked, reply)).encode()).hexdigest()
    announcement_key = (str(project_root or ""), mid)
    if _announced_turns.get(announcement_key) == signature:
        return False

    sync_group_members_from_folder(group, project_root=project_root)
    group = load_conversation(group_id, project_root=project_root) or group
    speaker: dict[str, Any] = next(
        (dict(row) for row in group_members(group) if str(row.get("member_conv_id") or "") == mid), {}
    ) or {
        "member_conv_id": mid,
        "name": str(getattr(member, "ducky_name", None) or getattr(member, "title", None) or "Ducky"),
    }
    # The member's own voice reads its notes in Live mode.
    if not speaker.get("tts_voice"):
        speaker["tts_voice"] = str(getattr(member, "tts_voice", None) or "")
        speaker["tts_speed"] = float(getattr(member, "tts_speed", None) or 0.0)

    lead = f"*{origin}:* {_note_preview(asked, 240)}" if asked else f"*{origin}*"
    note = f"{lead}\n\n{_note_preview(reply, 600)}"
    for hub_id, path, id_path in _hub_chain(group_id, project_root):
        hub = group if hub_id == group_id else load_conversation(hub_id, project_root=project_root)
        if hub is None or not is_group_conversation(hub):
            continue
        author = author_payload({**speaker, "group_path": path, "group_id_path": id_path})
        append_group_assistant(hub, text=note, author=author, project_root=project_root, side_chat_announce=True)
        if push is not None:
            # A note, not a turn: it must not leave the group chat looking busy.
            push({"type": "assistant_done", "conv_id": hub_id, "author": author, "text": note, "note": True})
    _announced_turns[announcement_key] = signature
    return True


def member_display_name(member: dict[str, Any]) -> str:
    """Library ducky name (Verse Coder), not avatar style (Artist)."""
    # `name` is the profile/library title; prefer it over legacy ducky_name
    # values that were mistakenly set to style labels.
    for key in ("name", "ducky_name"):
        text = str(member.get(key) or "").strip()
        if text:
            return text
    style = str(member.get("ducky_style") or "").strip()
    if style:
        try:
            from frontend.ducky_assets import ducky_style_label

            return ducky_style_label(style)
        except Exception:
            pass
    return "Ducky"


def author_payload(member: dict[str, Any]) -> dict[str, Any]:
    payload: dict[str, Any] = {
        "name": member_display_name(member),
        "member_conv_id": str(member.get("member_conv_id") or ""),
        "tts_voice": str(member.get("tts_voice") or ""),
        "tts_speed": float(member.get("tts_speed") or 0.0),
        "color": str(member.get("color") or ""),
        "profile_id": str(member.get("profile_id") or ""),
    }
    path = member.get("group_path")
    if isinstance(path, list) and path:
        payload["group_path"] = [str(x).strip() for x in path if str(x).strip()]
    id_path = member.get("group_id_path")
    if isinstance(id_path, list) and id_path:
        payload["group_id_path"] = [str(x).strip() for x in id_path if str(x).strip()]
    return payload


def append_group_assistant(
    group_conv: Any,
    *,
    text: str,
    author: dict[str, Any],
    project_root: str | None = None,
    side_chat_announce: bool = False,
) -> None:
    msg: dict[str, Any] = {
        "role": "assistant",
        "content": text,
        "text": text,
        "ts": time.time(),
        "author": author_payload(author),
    }
    if side_chat_announce:
        msg["side_chat_announce"] = True
    append_message(group_conv, msg, project_root=project_root)

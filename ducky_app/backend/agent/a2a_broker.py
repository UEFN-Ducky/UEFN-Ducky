"""Agent-to-agent broker: per-chat inboxes, reply threads, inactivity notices.

Traycer-style fire-and-forget messaging between panel chats (embedded duckies
AND external coding agents — Claude Code / Codex / Cursor conversations):

  - ``send()`` enqueues an envelope on the receiver's inbox and returns
    immediately. With ``expect_reply`` it mints a ``response_id`` thread the
    receiver must echo back on its reply.
  - Delivery: an idle receiver is woken with a formatted turn (embedded ducky =
    normal run; external agent = session resume). A busy receiver keeps the
    envelope queued; the queue drains when its turn ends.
  - ``on_agent_stopped()`` (wired into agent_turns) drains queues and fires
    inactivity notices to senders whose threads the stopped agent still owes.

Everything is RAM-only, mirroring Traycer's broker; chats persist their own
messages so nothing here needs disk.
"""

from __future__ import annotations

import json
import re
import threading
import time
import uuid
from collections import deque
from dataclasses import dataclass, field
from typing import Any

from backend.agent.a2a_format import format_agent_message, format_agent_notice

_RING_MAX = 20
_QUIET_SWEEP_S = 300.0
# Delivered mail stays re-readable this long; a quiet chat's copy then goes, even
# for a chat that was deleted.
_RING_KEEP_S = 3600.0
# A turn's end can be reported more than once, but never thousands of turns late:
# the newest run ids are enough, not every turn since the app started.
_COMPLETED_RUNS_MAX = 2000

_lock = threading.RLock()


@dataclass
class Envelope:
    sender_conv_id: str
    receiver_conv_id: str
    body: str
    response_id: str = ""
    is_notice: bool = False
    enqueued_at: float = field(default_factory=lambda: time.time())
    is_report: bool = False
    redelivery: bool = False
    fyi: bool = False
    """Asks for no reply, answers none and is not from the receiver's lead: see _fyi_wait."""


@dataclass
class UnansweredReport:
    envelope: Envelope
    redeliveries: int = 0
    noticed: bool = False


@dataclass
class Thread:
    response_id: str
    sender_conv_id: str
    receiver_conv_id: str
    created_at: float = field(default_factory=time.time)
    noticed: bool = False
    deliver_result: bool = False
    """Spawn threads: when the receiver's turn ends cleanly, auto-deliver its
    last assistant text back to the sender instead of a turn-ended notice."""


_inbox: dict[str, deque[Envelope]] = {}
_ring: dict[str, list[Envelope]] = {}
_threads: dict[str, Thread] = {}
# What each chat sent lately, to stop the chatter that buried a team on Oct 11 2026
# (179 messages against 39 file writes in 23 minutes): the same report sent twice to
# the same teammate, and members sending a message after every small step.
_sent_log: dict[str, deque[tuple[float, str, str]]] = {}  # sender -> (time, receiver, text key)
_REPEAT_WINDOW_S = 15 * 60
_REPEAT_SIMILARITY = 0.9
_REPEAT_MIN_CHARS = 160
_MEMBER_BURST = 4  # messages a member may send its teammates in _MEMBER_BURST_S
_MEMBER_BURST_S = 5 * 60
# Requests that closed before their receiver answered (it was stopped, or the request aged
# out): response_id -> (sender, receiver, closed_at). The late answer is still delivered,
# once, as a plain message; refusing it made every builder resend and explain why.
_closed_unanswered: dict[str, tuple[str, str, float]] = {}
_CLOSED_UNANSWERED_KEEP_S = 24 * 3600
# Receivers currently running a broker-delivered turn (so their agent_stopped
# drains the queue again but never fires a self-notice).
_delivering: set[str] = set()
_delivery_inflight: set[str] = set()
_delivery_again: set[str] = set()
_active: dict[str, dict[str, Any]] = {}
_held: dict[str, list[Envelope]] = {}
_cooldowns: dict[str, float] = {}
_stopped: set[str] = set()
_timers: dict[str, tuple[object, Any]] = {}
_completed_runs: set[str] = set()
_completed_order: deque[str] = deque()
_uncertain_chats: set[str] = set()
_reports: dict[str, dict[str, UnansweredReport]] = {}
_report_timers: dict[str, Any] = {}
_REPORT_RETRY_S = 30.0
# An FYI waits this long after the newest one for more to arrive (at most _FYI_MAX_WAIT_S
# after the oldest), unless mail that needs action comes first and takes it along. A team
# that sent every status note as its own turn woke idle agents dozens of times an hour.
_FYI_BUNDLE_S = 90.0
_FYI_MAX_WAIT_S = 300.0
_fyi_timers: dict[str, threading.Timer] = {}


def unanswered_reports(conv_id: str) -> list[dict[str, Any]]:
    with _lock:
        return [{"response_id": rid, "from": r.envelope.sender_conv_id,
                 "body": r.envelope.body, "redeliveries": r.redeliveries}
                for rid, r in _reports.get(conv_id, {}).items()]


def acknowledge_reports(coordinator_id: str, member_id: str) -> None:
    """Only an actual outgoing message or successful plan action acknowledges work."""
    with _lock:
        reports = _reports.get(coordinator_id, {})
        for rid in [rid for rid, r in reports.items() if r.envelope.sender_conv_id == member_id]:
            reports.pop(rid)
        if not reports:
            _reports.pop(coordinator_id, None)
            timer = _report_timers.pop(coordinator_id, None)
            if timer is not None:
                timer.cancel()


def _owner_report_notice(conv_id: str, reports: list[UnansweredReport]) -> None:
    from frontend.ui_web.chats.conversations import load_conversation
    from frontend.ui_web.chats.saves import append_message, save_conversation
    from frontend.ui_web.agent_turns.push import notify_context_changed

    conv = load_conversation(conv_id)
    if conv is None:
        return
    names = [f"{_conv_meta(r.envelope.sender_conv_id)[0] or r.envelope.sender_conv_id} "
             f"({r.envelope.response_id})" for r in reports]
    append_message(conv, {"role": "assistant", "content":
        "[Ducky notice for owner] These reports have been delivered again three times without action: "
        + "; ".join(names), "ts": time.time()})
    save_conversation(conv)
    notify_context_changed(conv_id)


def acknowledge_plan_changes(previous: dict, plan: dict, actor_id: str, project_root=None) -> None:
    """A coordinator's committed change acknowledges only reports of that step's owners."""
    coordinator = str(plan.get("chat_id") or "")
    if not actor_id or actor_id != coordinator:
        return

    def rows(nodes, owner="", parent=""):
        result = {}
        for node in nodes or []:
            assigned = node.get("assignee") or owner
            result[node["id"]] = ({k: v for k, v in node.items() if k != "children"}, assigned, parent)
            result.update(rows(node.get("children"), assigned, node["id"]))
        return result

    before, after = rows(previous.get("nodes")), rows(plan.get("nodes"))
    owners = set()
    for nid in before.keys() | after.keys():
        if before.get(nid) != after.get(nid):
            for row in (before.get(nid), after.get(nid)):
                if row and row[1]:
                    owners.add(row[1])
    if not owners:
        return
    from backend.agent.coding_agents.plans import _chat_and_group_ids

    with _lock:
        members = {r.envelope.sender_conv_id for r in _reports.get(coordinator, {}).values()}
    for member in members:
        if owners.intersection(_chat_and_group_ids(member, project_root)):
            acknowledge_reports(coordinator, member)


def _plan_work_done(coordinator_id: str, member_id: str) -> bool:
    """True when the coordinator's plan is finished or holds no step this member is working
    on: what it reported is done, and what is left waits on others (Ducky starts it when its
    turn comes). Oct 12 2026: a lead got the same finished report every half minute because
    the member still had a step that waited on a teammate, and because the plan was looked
    up in the project the app had open rather than the lead's own."""
    try:
        from backend.agent.coding_agents import plans
        from backend.agent.coding_agents.team_plan_events import assigned_nodes
        from frontend.ui_web.chats.conversations import conversation_project_slug
        from frontend.ui_web.chats.store import project_root_for_slug

        root = project_root_for_slug(conversation_project_slug(coordinator_id))
        plan = plans.load_plan(coordinator_id, root)
        if not plan:
            return False
        if str(plan.get("status") or "") in {"finished", "completed", "archived"}:
            return True
        ids = set(plans._chat_and_group_ids(member_id, root))
        owned = [n for n, owner in assigned_nodes(plan.get("nodes")) if owner in ids and not n.get("children")]
        return bool(owned) and not any(n.get("status") == "in_progress" for n in owned)
    except Exception:
        return False


def _retry_reports(conv_id: str) -> None:
    """Retry full reports, not the original assignments. Message text cannot disable this."""
    from frontend.ui_web.agent_turns.state import is_agent_running

    # A member whose plan work is all finished has nothing left to dispatch: the plan's
    # own notice already told the coordinator, and each retry costs it a whole turn.
    with _lock:
        senders = {r.envelope.sender_conv_id for r in _reports.get(conv_id, {}).values()}
    for sender in senders:
        if _plan_work_done(conv_id, sender):
            acknowledge_reports(conv_id, sender)
    with _lock:
        _report_timers.pop(conv_id, None)
        if not _reports.get(conv_id) or conv_id in _stopped:
            return
        if is_agent_running(conv_id) or conv_id in _active or automatic_work_blocked(conv_id, queued=True):
            _schedule_reports(conv_id)
            return
        queue = _inbox.setdefault(conv_id, deque())
        queued = {e.response_id for e in queue if e.redelivery}
        for rid, report in _reports[conv_id].items():
            if rid not in queued:
                e = report.envelope
                queue.append(Envelope(e.sender_conv_id, conv_id, e.body, response_id=rid,
                                      is_report=True, redelivery=True))
    _kick_delivery(conv_id)


def _schedule_reports(conv_id: str) -> None:
    with _lock:
        if not _reports.get(conv_id) or conv_id in _report_timers or conv_id in _stopped:
            return
        timer = threading.Timer(_REPORT_RETRY_S, _retry_reports, args=(conv_id,))
        timer.daemon = True
        _report_timers[conv_id] = timer
    timer.start()


def _account_key(conv_id: str) -> str:
    from frontend.ui_web.chats.conversations import load_conversation_meta

    conv = load_conversation_meta(conv_id)
    if conv is None:
        return "chat:" + conv_id
    agent = str(getattr(conv, "coding_agent", "") or "ducky")
    # Outside CLIs currently expose one configured login per adapter, not a
    # stable account ID. Do not lock out unrelated adapters/providers.
    if agent != "ducky":
        return "cli:" + agent
    provider = str(getattr(conv, "provider", "") or "")
    return "provider:" + provider if provider else "chat:" + conv_id


def cooldown_remaining(conv_id: str, *, now: float | None = None) -> float:
    # The usual case: no account is cooling down, so no need to look the chat up.
    if not _cooldowns:
        return 0.0
    key = _account_key(conv_id)
    with _lock:
        return max(0.0, _cooldowns.get(key, 0.0) - (time.time() if now is None else now))


def automatic_work_blocked(conv_id: str, *, now: float | None = None, queued: bool = False) -> bool:
    remaining = cooldown_remaining(conv_id, now=now)
    with _lock:
        return bool(remaining or conv_id in _stopped or
                    (not queued and (_held.get(conv_id) or conv_id in _uncertain_chats)))


def resume_by_user(conv_id: str) -> None:
    """A user continuation clears Stop, never silently replays held envelopes."""
    with _lock:
        _stopped.discard(conv_id)
        _uncertain_chats.discard(conv_id)


def sweep_quiet_threads(max_age_s: float = _QUIET_SWEEP_S) -> int:
    """Drop abandoned reply-expected threads, empty inbox/ring keys and quiet chats'
    delivered mail older than an hour."""
    now = time.time()
    removed = 0
    with _lock:
        protected = set(_active) | {c for c, rows in _held.items() if rows} | {c for c, rows in _inbox.items() if rows}
        stale = [rid for rid, t in _threads.items() if (now - t.created_at) > max_age_s
                 and t.receiver_conv_id not in protected
                 and not cooldown_remaining(t.receiver_conv_id, now=now)]
        for rid in stale:
            dropped = _threads.pop(rid, None)
            if dropped is not None:
                _remember_unanswered(dropped)
            removed += 1
        live_convs = {t.sender_conv_id for t in _threads.values()} | {
            t.receiver_conv_id for t in _threads.values()
        } | _delivering
        for mapping in (_inbox, _ring):
            for cid in [c for c in mapping if c not in live_convs]:
                bucket = mapping.get(cid)
                if not bucket:
                    mapping.pop(cid, None)
        # A delivered ring is never empty, so the loop above never dropped one.
        for cid in [c for c in _ring if c not in live_convs and c not in protected]:
            kept = [e for e in _ring[cid] if now - e.enqueued_at <= _RING_KEEP_S]
            if kept:
                _ring[cid] = kept
            else:
                _ring.pop(cid, None)
    return removed


def _conv_meta(conv_id: str) -> tuple[str, str]:
    """(title-ish name, coding_agent) for labels; tolerant of missing chats."""
    try:
        from frontend.ui_web.chats.conversations import load_conversation_meta

        conv = load_conversation_meta(conv_id)
    except Exception:
        conv = None
    if conv is None:
        return "", ""
    # The chat's own name, as the sidebar shows it: never the profile it was made from
    # (a lead titled "Video Plugin Lead" read as "Verse Coder" in every message).
    name = (conv.title or conv.ducky_name or "").strip()
    return name, (conv.coding_agent or "ducky").strip()


def mint_response_id() -> str:
    return uuid.uuid4().hex[:12]


def open_thread(
    sender_conv_id: str,
    receiver_conv_id: str,
    response_id: str = "",
    *,
    deliver_result: bool = False,
) -> str:
    """Register a reply-expected thread; idempotent per sender→receiver pair."""
    with _lock:
        held_threads = {e.response_id for rows in _held.values() for e in rows if e.response_id}
        for t in _threads.values():
            if (t.sender_conv_id == sender_conv_id and t.receiver_conv_id == receiver_conv_id
                    and t.response_id not in held_threads):
                t.deliver_result = t.deliver_result or deliver_result
                return t.response_id
        rid = response_id or mint_response_id()
        _threads[rid] = Thread(rid, sender_conv_id, receiver_conv_id, deliver_result=deliver_result)
        return rid


def close_thread(response_id: str, *, unanswered: bool = False) -> Thread | None:
    with _lock:
        thread = _threads.pop(response_id, None)
        if thread is not None and unanswered:
            _remember_unanswered(thread)
        return thread


def _remember_unanswered(thread: Thread) -> None:
    """Caller holds ``_lock``."""
    now = time.time()
    for rid in [r for r, row in _closed_unanswered.items() if now - row[2] > _CLOSED_UNANSWERED_KEEP_S]:
        _closed_unanswered.pop(rid, None)
    _closed_unanswered[thread.response_id] = (thread.sender_conv_id, thread.receiver_conv_id, now)


def open_threads_for_receiver(receiver_conv_id: str) -> list[Thread]:
    with _lock:
        return [t for t in _threads.values() if t.receiver_conv_id == receiver_conv_id]


def read_inbox(conv_id: str) -> list[dict[str, Any]]:
    """Recent inbox, including originals held for manual recovery."""
    with _lock:
        items = list(_ring.get(conv_id, [])) + list(_inbox.get(conv_id, ()))
        known = {id(e) for e in items}
        items.extend(e for e in _held.get(conv_id, []) if id(e) not in known)
        held = {id(e) for e in _held.get(conv_id, [])}
    return [{"from": e.sender_conv_id, "response_id": e.response_id,
             "is_notice": e.is_notice, "enqueued_at": e.enqueued_at, "body": e.body,
             "status": "held_manual_recovery" if id(e) in held else "received"}
            for e in items]


def send(
    *,
    sender_conv_id: str,
    receiver_conv_id: str,
    body: str,
    expect_reply: bool,
    response_id: str = "",
) -> dict[str, Any]:
    """Fire-and-forget send. Returns {response_id} (empty when no reply expected).

    ``response_id`` identifies an open thread. A reply from its receiver to its
    sender closes it; a follow-up in the original direction leaves it open.
    Unknown/closed IDs and unrelated participants are rejected before delivery.
    """
    if expect_reply and response_id:
        raise ValueError("pass either expect_reply=true OR response_id (a reply), not both")
    # Read the teams before taking the lock: it walks every chat.
    needs_action = bool(response_id) and _answer_needs_action(sender_conv_id, receiver_conv_id)
    leads = leads_receiver(sender_conv_id, receiver_conv_id)
    fyi = not expect_reply and not response_id and not leads
    # Replies go through the thread checks below; only new messages can be held back.
    held = None if response_id else _held_back(
        sender_conv_id, receiver_conv_id, body,
        capped=not leads and _teammates(sender_conv_id, receiver_conv_id))
    if held is not None:
        return held

    late = False
    with _lock:
        closing: Thread | None = None
        if response_id:
            thread = _threads.get(response_id)
            report = _reports.get(sender_conv_id, {}).get(response_id)
            if thread is None and report is not None and report.envelope.sender_conv_id == receiver_conv_id:
                # The answer to a re-delivered report whose thread already expired. It is
                # the answer that report asks for: deliver it plainly and count it, or
                # the report comes back every half minute forever.
                response_id = ""
            elif thread is None and _closed_unanswered.get(response_id, ("", ""))[:2] == (
                receiver_conv_id,
                sender_conv_id,
            ):
                # The request closed before this answer came. Deliver it as a plain
                # message, once: a second answer on the same id is still refused.
                _closed_unanswered.pop(response_id, None)
                response_id = ""
                late = True
            elif thread is None:
                raise ValueError("response_id is not open; reply was not delivered")
            else:
                participants = (sender_conv_id, receiver_conv_id)
                if participants == (thread.receiver_conv_id, thread.sender_conv_id):
                    closing = _threads.pop(response_id)
                elif participants != (thread.sender_conv_id, thread.receiver_conv_id):
                    raise ValueError("response_id participants do not match; message was not delivered")

        rid = open_thread(sender_conv_id, receiver_conv_id, "") if expect_reply else ""
        envelope = Envelope(
            sender_conv_id=sender_conv_id,
            receiver_conv_id=receiver_conv_id,
            body=body,
            response_id=rid if expect_reply else (response_id or ""),
            is_report=bool(closing) and needs_action,
            fyi=fyi,
        )
        # Match, consume and enqueue atomically: racing duplicate replies cannot
        # both be admitted, or consume a later request between those steps.
        _inbox.setdefault(receiver_conv_id, deque()).append(envelope)
        acknowledge_reports(sender_conv_id, receiver_conv_id)
        _sent_log.setdefault(sender_conv_id, deque(maxlen=64)).append(
            (time.time(), receiver_conv_id, _text_key(body)))
    _kick_delivery(receiver_conv_id)
    _show_in_group_chat(sender_conv_id, receiver_conv_id, body)
    out: dict[str, Any] = {
        "response_id": rid,
        "closed_thread": bool(closing),
        "queued_for": receiver_conv_id,
    }
    if late:
        out["note"] = "That request had already closed; your answer was delivered as a plain message."
    return out


def _show_in_group_chat(sender_conv_id: str, receiver_conv_id: str, body: str) -> None:
    """Teammates' messages also appear in their group chat as they are sent. The app owns
    the group chats: the tool server hands the note to it over loopback."""

    def run() -> None:
        try:
            from frontend.ui_web.agent_turns import push as agent_push

            if agent_push._in_bridge_process():
                import urllib.request

                from frontend.settings import PANEL_LISTENER_PORT

                url = f"http://127.0.0.1:{PANEL_LISTENER_PORT - 1}/__panel_api/post_team_message"
                data = json.dumps({"args": [sender_conv_id, receiver_conv_id, body]}).encode("utf-8")
                from backend.uefn_plugins.plugin_host.events import local_secret_headers
                req = urllib.request.Request(url, data=data, headers={"Content-Type": "application/json", **local_secret_headers()})
                urllib.request.urlopen(req, timeout=10).read()
                return
            from frontend.ui_web.group_orchestrator import post_team_message

            post_team_message(sender_conv_id, receiver_conv_id, body)
        except Exception:
            pass

    threading.Thread(target=run, daemon=True, name="a2a-group-note").start()


def _text_key(body: str) -> str:
    return re.sub(r"\s+", " ", str(body or "")).strip().lower()[:1200]


def _held_back(sender: str, receiver: str, body: str, *, capped: bool) -> dict[str, Any] | None:
    """Why this message is not sent (a repeat, or a member over its burst), else None."""
    from difflib import SequenceMatcher

    now = time.time()
    key = _text_key(body)
    with _lock:
        log = _sent_log.get(sender) or deque()
        for at, to, earlier in reversed(log):
            # Short notes differ by a word ("module A written" / "module B written"):
            # only long reports count as repeats when they are merely similar.
            if to == receiver and now - at <= _REPEAT_WINDOW_S and (
                earlier == key
                or (min(len(earlier), len(key)) >= _REPEAT_MIN_CHARS
                    and SequenceMatcher(None, earlier, key).ratio() >= _REPEAT_SIMILARITY)
            ):
                return {
                    "response_id": "",
                    "queued_for": "",
                    "not_sent": "repeat",
                    "note": (
                        f"Not sent: you sent this to them {int((now - at) // 60)} min ago and it was "
                        "delivered. Don't send it again; send only what is new."
                    ),
                }
        if not capped:
            return None  # a lead's assignments to its team, or chats outside a team
        recent = sum(1 for at, _to, _k in log if now - at <= _MEMBER_BURST_S)
    if recent >= _MEMBER_BURST:
        return {
            "response_id": "",
            "queued_for": "",
            "not_sent": "too_many",
            "note": (
                f"Not sent: you already sent {recent} messages in the last {_MEMBER_BURST_S // 60} "
                "minutes. Put this in your final reply instead (your lead reads it), and send "
                "teammates only finished results or a real blocker."
            ),
        }
    return None


def send_notice(
    *,
    sender_conv_id: str,
    receiver_conv_id: str,
    body: str,
) -> None:
    envelope = Envelope(
        sender_conv_id=sender_conv_id,
        receiver_conv_id=receiver_conv_id,
        body=body,
        is_notice=True,
    )
    with _lock:
        _inbox.setdefault(receiver_conv_id, deque()).append(envelope)
    _kick_delivery(receiver_conv_id)


def _groups_by_member() -> dict[str, list[Any]] | None:
    """Chat id → the groups that list it as a member, or None when the chats can't be read."""
    try:
        import importlib

        from frontend.ui_web.group_orchestrator import group_members

        chats = importlib.import_module("frontend.ui_web.chats.conversations")
        # Every project: the team's chats stay in their project when the user opens another.
        if hasattr(chats, "iter_conversations_by_project"):
            convs = [conv for _, conv in chats.iter_conversations_by_project()]
        else:
            convs = list(chats.list_all_conversation_metadata())
        groups = [c for c in convs if getattr(c, "is_group", False)]
    except Exception:
        return None
    containing: dict[str, list[Any]] = {}
    for group in groups:
        for member in group_members(group):
            mid = str(member.get("member_conv_id") or "")
            if mid:
                containing.setdefault(mid, []).append(group)
    return containing


def _enclosing_groups(containing: dict[str, list[Any]], conv_id: str) -> list[Any]:
    """Every group holding the chat, directly or through nested groups."""
    seen: set[str] = set()
    found: list[Any] = []
    frontier = [conv_id]
    while frontier:
        for group in containing.get(frontier.pop(), []):
            if group.id in seen:
                continue
            seen.add(group.id)
            found.append(group)
            frontier.append(group.id)  # this group may sit inside a parent group
    return found


def _leads(containing: dict[str, list[Any]], sender_conv_id: str, receiver_conv_id: str) -> bool:
    return any((getattr(g, "leader_conv_id", "") or "") == sender_conv_id
               for g in _enclosing_groups(containing, receiver_conv_id))


def team_role(conv_id: str) -> str:
    """``top_lead`` (leads a group no other group holds), ``sub_lead`` (leads a nested
    group), ``member`` (in a group, leads none) or ``solo``. Unreadable chats → ``solo``."""
    containing = _groups_by_member() or {}
    led = {g.id: g for groups in containing.values() for g in groups
           if (getattr(g, "leader_conv_id", "") or "") == conv_id}
    if led:
        return "sub_lead" if any(gid in containing for gid in led) else "top_lead"
    return "member" if _enclosing_groups(containing, conv_id) else "solo"


def _teammates(sender_conv_id: str, receiver_conv_id: str) -> bool:
    """Both chats sit in one team (a group, directly or through nested groups)."""
    containing = _groups_by_member() or {}
    mine = {g.id for g in _enclosing_groups(containing, sender_conv_id)}
    return bool(mine) and bool(mine & {g.id for g in _enclosing_groups(containing, receiver_conv_id)})


def leads_receiver(sender_conv_id: str, receiver_conv_id: str) -> bool:
    """True when the sender leads a group that holds the receiver, directly or through
    nested groups (a coordinator over group hubs). Authority only flows down: a member
    reporting to its leader is still fenced as data."""
    if not sender_conv_id or not receiver_conv_id or sender_conv_id == receiver_conv_id:
        return False
    containing = _groups_by_member()
    return bool(containing) and _leads(containing, sender_conv_id, receiver_conv_id)


def _answer_needs_action(sender_conv_id: str, receiver_conv_id: str) -> bool:
    """Whether an answer is repeated until its receiver acts on it.

    Repeats are for a leader whose turn ended without acting on a member's report. Between
    two members of one team, or from a leader down to its member, the answer is delivered
    once: there the only thing that stops a repeat is an acknowledgement turn."""
    containing = _groups_by_member()
    if not containing:
        return True
    if _leads(containing, receiver_conv_id, sender_conv_id):
        return True
    if _leads(containing, sender_conv_id, receiver_conv_id):
        return False
    sender_teams = {g.id for g in _enclosing_groups(containing, sender_conv_id)}
    return not sender_teams.intersection(g.id for g in _enclosing_groups(containing, receiver_conv_id))


def _format_envelope(envelope: Envelope) -> str:
    if envelope.is_notice:
        return envelope.body
    title, agent = _conv_meta(envelope.sender_conv_id)
    return format_agent_message(
        sender_conv_id=envelope.sender_conv_id,
        sender_title=title,
        sender_coding_agent=agent,
        body=envelope.body,
        # A report answers the receiver's own request. Saying "a reply is expected" made
        # coordinators acknowledge every report, waking each member for an empty turn.
        response_id="" if envelope.is_report else envelope.response_id,
        answers=envelope.response_id if envelope.is_report else "",
        from_leader=leads_receiver(envelope.sender_conv_id, envelope.receiver_conv_id),
    )


def _fyi_wait(conv_id: str, now: float | None = None) -> float:
    """Seconds an inbox of nothing but FYIs still waits for more (0 = deliver now)."""
    queue = _inbox.get(conv_id)
    if _FYI_BUNDLE_S <= 0 or not queue or not all(e.fyi for e in queue):
        return 0.0
    now = time.time() if now is None else now
    newest = max(e.enqueued_at for e in queue)
    oldest = min(e.enqueued_at for e in queue)
    return max(0.0, min(newest + _FYI_BUNDLE_S, oldest + _FYI_MAX_WAIT_S) - now)


def _schedule_fyi_kick(conv_id: str, wait: float) -> None:
    old = _fyi_timers.pop(conv_id, None)
    if old is not None:
        old.cancel()
    timer = threading.Timer(wait + 0.05, _kick_delivery, args=(conv_id,))
    timer.daemon = True
    _fyi_timers[conv_id] = timer
    timer.start()


def _kick_delivery(conv_id: str) -> None:
    """Deliver once; cooldown queues stay owned by this existing RAM broker."""
    with _lock:
        if automatic_work_blocked(conv_id, queued=True):
            _retry_queue_later(conv_id)
            return
        if conv_id in _delivery_inflight:
            _delivery_again.add(conv_id)
            return
        if conv_id in _active:
            return
        wait = _fyi_wait(conv_id)
        if wait > 0:
            # Only FYIs so far: more may follow, and they go in one turn.
            _schedule_fyi_kick(conv_id, wait)
            return
        _delivery_inflight.add(conv_id)

    def _worker() -> None:
        from frontend.ui_web.agent_turns.routing import run_message
        from frontend.ui_web.agent_turns.state import is_agent_running, wait_for_idle
        batch = []
        try:
            sweep_quiet_threads()
            if is_agent_running(conv_id):
                wait_for_idle(conv_id, 1.0)
                if is_agent_running(conv_id):
                    return
            with _lock:
                queue = _inbox.get(conv_id)
                if not queue or automatic_work_blocked(conv_id, queued=True):
                    return
                batch = [e for e in queue if not e.redelivery or
                         e.response_id in _reports.get(conv_id, {})]
                queue.clear()
                if not batch:
                    return
                for e in batch:
                    if e.is_report:
                        report = _reports.setdefault(conv_id, {}).setdefault(e.response_id, UnansweredReport(e))
                        if e.redelivery:
                            report.redeliveries += 1
                _active[conv_id] = {"envelopes": batch}
                _delivering.add(conv_id)
                ring = _ring.setdefault(conv_id, [])
                ring.extend(batch)
                del ring[:-_RING_MAX]
            # Once handed to run_message, an empty result or exception is NOT
            # proof of non-execution. Never automatically requeue this batch.
            heading = "Reports you have not acted on\n\n" if any(e.redelivery for e in batch) else ""
            from frontend.ui_web.agent_turns import pending as turns_pending
            take_held = getattr(turns_pending, "take_pending_agent_messages", None)
            held = take_held(conv_id) if callable(take_held) else []
            text = "\n\n".join([*held, heading + "\n\n".join(_format_envelope(e) for e in batch)])
            started = run_message(conv_id, text, "agent", "", queue_if_busy=True)
            if not started:
                raise RuntimeError("Delivery unconfirmed")
        except Exception:
            with _lock:
                active = _active.get(conv_id)
                if batch and active and active["envelopes"] is batch:
                    _held.setdefault(conv_id, []).extend(batch)
                    _active.pop(conv_id, None)
                    _delivering.discard(conv_id)
        finally:
            with _lock:
                _delivery_inflight.discard(conv_id)
                again = conv_id in _delivery_again and bool(_inbox.get(conv_id))
                _delivery_again.discard(conv_id)
            if again:
                _kick_delivery(conv_id)

    threading.Thread(target=_worker, daemon=True, name=f"a2a-deliver-{conv_id[:8]}").start()


def _last_assistant_text(conv_id: str) -> str:
    try:
        from frontend.ui_web.chats.conversations import load_conversation

        conv = load_conversation(conv_id)
    except Exception:
        conv = None
    if conv is None:
        return ""
    for message in reversed(conv.messages):
        if message.get("role") != "assistant":
            continue
        content = message.get("content")
        if isinstance(content, str) and content.strip():
            return content.strip()
    return ""


def _failure_detail(conv_id: str, detail: str) -> str:
    """Attach partial assistant text so the Producer knows what finished before the crash."""
    parts: list[str] = []
    if (detail or "").strip():
        parts.append(detail.strip())
    partial = _last_assistant_text(conv_id)
    if partial:
        clip = partial if len(partial) <= 2000 else partial[:2000] + "…"
        parts.append(f"Partial progress before stop:\n{clip}")
    return "\n\n".join(parts)


_ESCALATE_DEPTH = 8


def _ancestor_leader_ids(conv_id: str) -> list[str]:
    """Walk parent_conv_id group hubs; collect each group's leader leaf chat id."""
    try:
        from frontend.ui_web.group_orchestrator import (
            group_leader_member,
            is_group_conversation,
        )
        from frontend.ui_web.chats.conversations import load_conversation
    except Exception:
        return []

    leaders: list[str] = []
    seen: set[str] = set()
    cur = (conv_id or "").strip()
    for _ in range(_ESCALATE_DEPTH):
        if not cur or cur in seen:
            break
        seen.add(cur)
        conv = load_conversation(cur)
        if conv is None:
            break
        parent_id = (getattr(conv, "parent_conv_id", None) or "").strip()
        if not parent_id or parent_id in seen:
            break
        parent = load_conversation(parent_id)
        if parent is None:
            break
        if is_group_conversation(parent):
            pick = group_leader_member(parent)
            lid = str(pick.get("member_conv_id") or "").strip() if pick else ""
            if not lid:
                lid = (getattr(parent, "leader_conv_id", None) or "").strip()
            if lid and lid != conv_id and lid not in leaders:
                leaders.append(lid)
        cur = parent_id
    return leaders


def _escalate_failure_to_group_leaders(
    conv_id: str,
    *,
    notice_reason: str,
    notice_detail: str,
    already_notified: set[str],
    response_id: str = "",
) -> None:
    """Wake ancestor group leaders on timeout/error (Producer / Hub lead), deduped."""
    if notice_reason not in ("timed-out", "errored"):
        return
    title, agent = _conv_meta(conv_id)
    body = format_agent_notice(
        receiver_conv_id=conv_id,
        receiver_title=title,
        receiver_coding_agent=agent,
        response_id=response_id or "escalation",
        reason=notice_reason,
        detail=notice_detail,
    )
    for leader_id in _ancestor_leader_ids(conv_id):
        if not leader_id or leader_id == conv_id or leader_id in already_notified:
            continue
        already_notified.add(leader_id)
        send_notice(sender_conv_id=conv_id, receiver_conv_id=leader_id, body=body)


_ACCOUNT_LIMIT_CODES = {"rate_limit_error", "rate_limit_exceeded", "insufficient_quota"}
_LIMIT_RETRY_S = 900.0


def account_limited(text: str) -> bool:
    """Classify a CURRENT terminal diagnostic, never conversation history.

    Classification does not establish that execution never happened.
    """
    value = (text or "").strip()
    try:
        obj = json.loads(value)
    except (ValueError, TypeError):
        obj = None
    if isinstance(obj, dict):
        error = obj.get("error", obj)
        if isinstance(error, dict):
            if error.get("type") in _ACCOUNT_LIMIT_CODES or error.get("code") in _ACCOUNT_LIMIT_CODES:
                return True
            value = str(error.get("message") or "")
    low = value.lower().replace("’", "'").strip()
    if low in _ACCOUNT_LIMIT_CODES or low in {"rate limit exceeded", "quota exceeded", "usage limit reached", "out of credits"}:
        return True
    return bool(re.fullmatch(r"you(?:'ve| have) hit your usage limit[.!]?(?:\s+(?:visit https://\S+ to purchase more credits|try again(?: at| in)? .+))?", low))


def _retry_queue_later(conv_id: str) -> None:
    """Deliver this chat's queued messages after a pause instead of failing them now."""
    with _lock:
        if conv_id in _timers or conv_id in _stopped:
            return
        delay = cooldown_remaining(conv_id)
        if delay <= 0:
            return
        token = object()

        def retry(cid: str) -> None:
            with _lock:
                current = _timers.get(cid)
                if current is None or current[0] is not token:
                    return
                _timers.pop(cid, None)
            if cooldown_remaining(cid):
                _retry_queue_later(cid)
                return
            _kick_delivery(cid)
            from frontend.ui_web.agent_turns import pending as turns_pending
            drain = getattr(turns_pending, "_deliver_pending_agent_messages", None)
            if drain is not None and not automatic_work_blocked(cid, queued=True):
                drain(cid)

        timer = threading.Timer(delay, retry, args=(conv_id,))
        timer.daemon = True
        _timers[conv_id] = (token, timer)
    timer.start()


def on_agent_stopped(conv_id: str, reason: str, *, detail: str = "", run_id: str = "") -> None:
    """Turn-lifecycle hook: drain this chat's queue + notify owed senders."""
    was_delivery = False
    with _lock:
        if run_id:
            if run_id in _completed_runs:
                return
            _completed_runs.add(run_id)
            _completed_order.append(run_id)
            while len(_completed_order) > _COMPLETED_RUNS_MAX:
                _completed_runs.discard(_completed_order.popleft())
    try:
        from backend.agent.coding_agents.team_plan_events import member_stopped
        member_stopped(conv_id, reason)
    except Exception:
        import logging
        logging.getLogger(__name__).exception("Could not report unfinished team plan step")

    with _lock:
        was_delivery = conv_id in _delivering
        _delivering.discard(conv_id)
        active = _active.pop(conv_id, None)
        if reason == "error" and account_limited(detail):
            _uncertain_chats.add(conv_id)
            key = _account_key(conv_id)
            if _cooldowns.get(key, 0) <= time.time():
                _cooldowns[key] = time.time() + _LIMIT_RETRY_S
            if active:
                _held.setdefault(conv_id, []).extend(active["envelopes"])
            _retry_queue_later(conv_id)
            return

    with _lock:
        held_threads = {e.response_id for e in _held.get(conv_id, []) if e.response_id}
    owed = [t for t in open_threads_for_receiver(conv_id) if t.response_id not in held_threads]

    # Spawn threads: a clean turn end IS the reply — hand the sender the
    # receiver's answer instead of a turn-ended notice.
    if reason == "done":
        for thread in [t for t in owed if t.deliver_result]:
            close_thread(thread.response_id)
            answer = _last_assistant_text(conv_id) or "(the agent finished without a reply)"
            envelope = Envelope(
                sender_conv_id=conv_id,
                receiver_conv_id=thread.sender_conv_id,
                body=f"Result for your request (response_id {thread.response_id}):\n\n{answer}",
                response_id="",
            )
            with _lock:
                _inbox.setdefault(thread.sender_conv_id, deque()).append(envelope)
            _kick_delivery(thread.sender_conv_id)
        owed = [t for t in owed if not t.deliver_result]

    # Owed replies → inactivity notices (Traycer reason vocabulary).
    # timeout must NOT map to "quiet" — quiet means "may still be working".
    notice_reason = {
        "done": "turn-ended",
        "cancelled": "user-stopped",
        "timeout": "timed-out",
        "needs_login": "awaiting-input",
    }.get(reason, "errored" if reason == "error" else reason)
    notice_detail = detail
    if notice_reason in ("timed-out", "errored", "user-stopped"):
        notice_detail = _failure_detail(conv_id, detail)

    already_notified: set[str] = set()
    response_id_for_escalate = ""
    if owed:
        title, agent = _conv_meta(conv_id)
        for thread in owed:
            if thread.noticed and notice_reason == "turn-ended":
                continue
            thread.noticed = True
            if not response_id_for_escalate:
                response_id_for_escalate = thread.response_id
            body = format_agent_notice(
                receiver_conv_id=conv_id,
                receiver_title=title,
                receiver_coding_agent=agent,
                response_id=thread.response_id,
                reason=notice_reason,
                detail=notice_detail,
            )
            already_notified.add(thread.sender_conv_id)
            send_notice(
                sender_conv_id=conv_id,
                receiver_conv_id=thread.sender_conv_id,
                body=body,
            )

    # Timeout/crash: always escalate up the group tree (Hub → Producer), even
    # when nobody had an open expect_reply thread.
    if reason in ("timeout", "error"):
        _escalate_failure_to_group_leaders(
            conv_id,
            notice_reason=notice_reason,
            notice_detail=notice_detail,
            already_notified=already_notified,
            response_id=response_id_for_escalate,
        )

    # Anything queued while it was busy → deliver now.
    with _lock:
        notices = [r for r in _reports.get(conv_id, {}).values() if r.redeliveries >= 3 and not r.noticed]
        for report in notices:
            report.noticed = True
    if notices:
        try:
            _owner_report_notice(conv_id, notices)
        except Exception:
            # A notification failure must not suppress report delivery or permanently
            # consume the one owner notice. Retry it at the next completed turn.
            with _lock:
                for report in notices:
                    report.noticed = False
        else:
            # The owner knows now. Delivering it again every half minute only spends a
            # coordinator turn (its whole thread re-read) each time, forever.
            with _lock:
                kept = _reports.get(conv_id, {})
                for report in notices:
                    kept.pop(report.envelope.response_id, None)
                if not kept:
                    _reports.pop(conv_id, None)
    _schedule_reports(conv_id)
    with _lock:
        has_queue = bool(_inbox.get(conv_id))
    if has_queue:
        _kick_delivery(conv_id)
    # Keep linters honest: was_delivery reserved for future self-notice gating.
    _ = was_delivery


def on_agent_cancelled_by_user(conv_id: str) -> None:
    """User stopped this chat outright: drop undelivered envelopes, close threads
    the stopped chat owed, and tell each sender (receiver-cancelled)."""
    with _lock:
        _stopped.add(conv_id)
        _inbox.pop(conv_id, None)
        _held.pop(conv_id, None)
        _uncertain_chats.discard(conv_id)
        _active.pop(conv_id, None)
        _delivering.discard(conv_id)
        timer = _timers.pop(conv_id, None)
        if timer is not None:
            timer[1].cancel()
        report_timer = _report_timers.pop(conv_id, None)
        if report_timer is not None:
            report_timer.cancel()
    title, agent = _conv_meta(conv_id)
    for thread in open_threads_for_receiver(conv_id):
        close_thread(thread.response_id, unanswered=True)
        body = format_agent_notice(
            receiver_conv_id=conv_id,
            receiver_title=title,
            receiver_coding_agent=agent,
            response_id=thread.response_id,
            reason="receiver-cancelled",
        )
        send_notice(sender_conv_id=conv_id, receiver_conv_id=thread.sender_conv_id, body=body)


def stats() -> dict[str, Any]:
    with _lock:
        return {
            "unanswered_reports": {cid: unanswered_reports(cid) for cid in _reports},
            "held": {k: len(v) for k, v in _held.items() if v},
            "stopped": sorted(_stopped),
            "cooldowns": dict(_cooldowns),
            "queued": {k: len(v) for k, v in _inbox.items() if v},
            "open_threads": [
                {
                    "response_id": t.response_id,
                    "sender": t.sender_conv_id,
                    "receiver": t.receiver_conv_id,
                    "age_s": round(time.time() - t.created_at, 1),
                }
                for t in _threads.values()
            ],
        }

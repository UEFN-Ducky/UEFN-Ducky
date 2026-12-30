"""A team chat whose coding-agent session got too big starts its next turn on a fresh one.

Codex and the other resumable CLIs re-read their whole thread on every turn. A team lead
that resumed one thread all afternoon read over five million tokens per turn, so each
turn took many minutes and the team waited on it. When a team chat's last turn read more
than ``FRESH_SESSION_TOKENS``, its next turn starts a new session instead, carrying a
handoff Ducky builds from what it already keeps: the chat's own last replies and its plan.
Every message stays in the chat; only the agent's resumed thread is dropped.
"""

from __future__ import annotations

import time
from typing import Any

FRESH_SESSION_TOKENS = 2_000_000
# A solo chat on an agent whose ``context_tokens`` is the last step's window (not a thread
# total like Codex's ``cumulative_thread``) starts fresh past this. Claude Code is left to its
# own auto-compact (the Anthropic plugin defaults it to 950K) and the context checkpoints;
# Nov 17 2026 audit: 56% of spend was turns re-reading 400K+.
SOLO_FRESH_TOKENS = 350_000
_WINDOW_AGENTS = frozenset({"cursor"})
_LAST_REPLIES = 5
_REPLY_CHARS = 1200
# The running turn's session size per chat: {conv: [tokens now, tokens last asked about]}.
# The adapter reports it after each step (a ``context_tokens`` event); the tool server asks
# the backend whether a context checkpoint is due when it changed.
_LIVE: dict[str, list[int]] = {}


def note_live_tokens(conv_id: str, tokens: Any) -> None:
    try:
        n = int(tokens or 0)
    except (TypeError, ValueError):
        return
    if conv_id and n > 0:
        _LIVE.setdefault(conv_id, [0, 0])[0] = n


def take_live_tokens(conv_id: str) -> int:
    """The session size when it changed since the last call, else 0."""
    row = _LIVE.get(conv_id)
    if not row or row[0] == row[1]:
        return 0
    row[1] = row[0]
    return row[0]


def _team_chat(conv_id: str) -> bool:
    """A lead or member of an agent group (nested groups included)."""
    try:
        from backend.agent.a2a_broker import _groups_by_member

        containing = _groups_by_member()
    except Exception:
        return False
    return bool(containing) and conv_id in containing


def _turn_tokens(conv: Any) -> int:
    stats = getattr(conv, "coding_agent_stats", None)
    if not isinstance(stats, dict):
        return 0
    try:
        return int(stats.get("context_tokens") or 0)
    except (TypeError, ValueError):
        return 0


def _agent(conv: Any) -> str:
    stats = getattr(conv, "coding_agent_stats", None)
    return str(stats.get("coding_agent") or "") if isinstance(stats, dict) else ""


def needs_fresh_session(conv: Any) -> bool:
    if not str(getattr(conv, "upstream_session_id", "") or "").strip():
        return False
    tokens = _turn_tokens(conv)
    if _agent(conv) in _WINDOW_AGENTS and tokens >= SOLO_FRESH_TOKENS:
        return True
    if tokens < FRESH_SESSION_TOKENS:
        return False
    return _team_chat(str(getattr(conv, "id", "") or ""))


def team_cache_env(conv_id: str) -> dict[str, str]:
    """A team chat waits on its teammates longer than Claude's 5-minute prompt cache, so every
    wake re-sent its whole prompt uncached. A 1 h cache write costs 2x instead of 1.25x and pays
    for itself on the first hit after a gap over 5 minutes. A value the user set wins."""
    import os

    if "CLAUDE_CODE_PROMPT_CACHE_TTL" in os.environ or not _team_chat(conv_id):
        return {}
    return {"CLAUDE_CODE_PROMPT_CACHE_TTL": "1h"}


# ponytail: no compact on a cold cache. The context checkpoints (300K, 500K, 700K) ask the
# agent, and only its answer (or an unanswered last checkpoint) compacts.


def _last_replies(conv: Any) -> list[str]:
    rows: list[str] = []
    for message in reversed(list(getattr(conv, "messages", None) or [])):
        if not isinstance(message, dict) or message.get("role") != "assistant":
            continue
        text = str(message.get("text") or message.get("content") or "").strip()
        if not text:
            continue
        stamp = message.get("ts")
        when = time.strftime("%H:%M", time.localtime(float(stamp))) if stamp else ""
        clipped = text if len(text) <= _REPLY_CHARS else text[:_REPLY_CHARS] + " …"
        rows.append(f"- {when} {clipped}".rstrip())
        if len(rows) >= _LAST_REPLIES:
            break
    return list(reversed(rows))


_HANDOFF_FILES = 15
_HANDOFF_SKILLS = 10


def _recent_work(conv: Any) -> tuple[list[str], list[str]]:
    """Files this chat changed and skill sections it read, newest first, from its own tool
    steps: after a fresh start the agent knows them without reading them all again."""
    files: list[str] = []
    skills: list[str] = []
    for message in reversed(list(getattr(conv, "messages", None) or [])):
        if not isinstance(message, dict):
            continue
        for block in reversed(list(message.get("blocks") or [])):
            if not isinstance(block, dict) or block.get("type") != "tool_call":
                continue
            for edit in block.get("file_edits") or []:
                path = str((edit or {}).get("path") or "").removeprefix("abs:")
                if path and path not in files and len(files) < _HANDOFF_FILES:
                    files.append(path)
            if str(block.get("name") or "").endswith("skill_read_subskill"):
                args = block.get("arguments") or {}
                pack = args.get("pack_id") or args.get("pack") or args.get("skill") or ""
                sub = args.get("subskill_id") or args.get("subskill") or ""
                label = "/".join(str(p) for p in (pack, sub) if p) + (f" › {args['section']}" if args.get("section") else "")
                if label and label not in skills and len(skills) < _HANDOFF_SKILLS:
                    skills.append(label)
    return files, skills


def _plan_outline(conv_id: str) -> list[str]:
    try:
        from backend.agent.coding_agents.plans import load_plan, outline_numbers, todo_progress

        plan = load_plan(conv_id)
    except Exception:
        return []
    if not isinstance(plan, dict):
        return []
    rows = outline_numbers(plan.get("nodes"))
    if not rows:
        return []
    counts = todo_progress(plan)
    open_rows = [f"- {label} {node.get('status', '')}: {str(node.get('content', ''))[:140]}"
                 for label, node in rows
                 if not node.get("children") and node.get("status") not in ("completed", "cancelled")]
    return [f"{counts['completed']} of {counts['total']} steps done. Open steps:", *open_rows]


def fresh_session_handoff(conv: Any) -> str:
    """The handoff to put before this turn's message when it starts a fresh session ('' = keep)."""
    if not needs_fresh_session(conv):
        return ""
    return _handoff(conv, f"Your previous session got too big (your last turn re-read {_turn_tokens(conv) / 1_000_000:.1f}M tokens), "
                          "so Ducky started this turn on a fresh one. Every message is still in this chat; nothing was lost.")


def cold_start_handoff(conv: Any) -> str:
    """The same for a team chat on a small Claude login left alone past Claude's one-hour prompt
    cache: its next turn would pay for the whole session again (the backend decides which:
    ``teams/small_plan.rs``)."""
    return _handoff(conv, f"Your previous session ({_turn_tokens(conv) // 1000}K tokens) was idle for over an hour, and loading it again "
                          "would use much of this Claude Pro login's limit, so Ducky started this turn on a fresh one. "
                          "Every message is still in this chat; nothing was lost.")


def _handoff(conv: Any, why: str) -> str:
    parts = ["## Fresh session", why]
    replies = _last_replies(conv)
    if replies:
        parts += ["", "Where you were (your own last replies, newest last):", *replies]
    files, skills = _recent_work(conv)
    if files:
        parts += ["", "Files you changed (newest first; read one again only if you need its text):",
                  *[f"- {path}" for path in files]]
    if skills:
        parts += ["", "Skill sections you already read: " + "; ".join(skills)]
    outline = _plan_outline(str(getattr(conv, "id", "") or ""))
    if outline:
        parts += ["", "Your plan:", *outline]
    parts += [
        "",
        "Re-read only what you need (ducky_get_plan, project_memory_list, ducky_read_chat) and carry on.",
        "",
    ]
    return "\n".join(parts)


def asked_fresh_text(handoff: str, conv: Any) -> str:
    """The text before this turn's message when the agent asked for a fresh session itself."""
    parts = [
        "## Fresh session",
        "You asked for a fresh session (ducky_fresh_session). Every message is still in this chat.",
        "",
        "Your handoff:",
        handoff.strip(),
    ]
    files, _ = _recent_work(conv)
    if files:
        parts += ["", "Files you changed (newest first; read one again only if you need its text):",
                  *[f"- {path}" for path in files]]
    outline = _plan_outline(str(getattr(conv, "id", "") or ""))
    if outline:
        parts += ["", "Your plan:", *outline]
    parts += ["", "Carry on from the handoff.", ""]
    return "\n".join(parts)


def take_agent_request(conv: Any) -> tuple[str, bool]:
    """The agent's own ask for this turn: ``(fresh session text, compact first)``.

    ``ducky_fresh_session`` wins over ``ducky_compact_session``; both requests are used up."""
    from backend.store.repos import kv
    from frontend.ui_web.context_limit import clear_request, measure_base_next, requested_handoff

    conv_id = str(getattr(conv, "id", "") or "")
    compact_key = f"compact_session:{conv_id}"
    try:
        compact = kv.get_doc(_REWOUND_TABLE, compact_key) is not None
        if compact:
            kv.delete_doc(_REWOUND_TABLE, compact_key)
    except Exception:
        compact = False
    handoff = requested_handoff(conv_id)
    if handoff is None:
        return "", compact
    clear_request(conv_id)
    measure_base_next(conv_id)
    return asked_fresh_text(handoff, conv), False


def start_fresh(conv: Any) -> None:
    """Drop the resumed thread; the new session reports its own size."""
    conv.upstream_session_id = ""
    conv.coding_agent_stats = None


# Restart from here: the chat's messages were cut back, so its resumed thread still holds
# turns the person erased. It starts a new session that is given the kept messages instead.
_REWOUND_TABLE = "workspace_state"


def _rewound_key(conv_id: str) -> str:
    return f"rewound_session:{conv_id}"


def mark_rewound(conv: Any) -> None:
    """Drop the resumed thread; the next turn replays the kept messages (``take_rewound``)."""
    start_fresh(conv)
    from backend.store.repos import kv

    kv.set_doc(_REWOUND_TABLE, _rewound_key(str(conv.id)), {"at": time.time()})


def take_rewound(conv_id: str) -> bool:
    """True once after ``mark_rewound``: this turn's prompt carries the kept history."""
    try:
        from backend.store.repos import kv

        if kv.get_doc(_REWOUND_TABLE, _rewound_key(conv_id)) is None:
            return False
        kv.delete_doc(_REWOUND_TABLE, _rewound_key(conv_id))
        return True
    except Exception:
        return False

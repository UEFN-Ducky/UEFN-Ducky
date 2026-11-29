"""A coding-agent chat whose session got too big starts fresh: Rust
(`agent/cli/session_refresh.rs`) decides and writes the handoff as
`coding_agents/session_refresh.py` does, chat for chat.
"""

from __future__ import annotations

import os
import uuid
from types import SimpleNamespace
from typing import Any

import pytest

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

NOW = 1_790_000_000.0


def _tool(name: str, arguments: dict | None = None, edits: list | None = None) -> dict:
    return {"type": "tool_call", "name": name, "arguments": arguments or {}, "file_edits": edits or []}


LONG = "word " * 400
MESSAGES = [
    {"role": "user", "text": "build it"},
    {"role": "assistant", "text": "first reply", "ts": NOW - 7200},
    {"role": "assistant", "content": "  from content  ", "ts": 0},
    {"role": "assistant", "text": "", "content": ""},
    {"role": "assistant", "text": LONG, "ts": NOW - 60, "blocks": [
        _tool("Edit", edits=[{"path": "abs:C:/x/a.rs"}, {"path": "b.py"}, {"path": ""}]),
        _tool("mcp__uefn__skill_read_subskill", {"pack_id": "verse", "subskill": "core", "section": "events"}),
        _tool("mcp__uefn__skill_read_subskill", {"skill": "uefn"}),
        {"type": "text", "file_edits": [{"path": "ignored.txt"}]},
    ]},
    {"role": "assistant", "text": "newest", "ts": NOW, "blocks": [
        _tool("Write", edits=[{"path": "b.py"}, {"path": "c.md"}]),
        _tool("mcp__uefn__skill_read_subskill", {"pack": "verse", "subskill_id": "core", "section": "events"}),
    ]},
]
PLAN = [
    {"id": "a", "content": "Diagnose", "status": "completed"},
    {"id": "b", "content": "Fix " + "x" * 200, "status": "in_progress", "children": [
        {"id": "b1", "content": "one", "status": "pending"},
        {"id": "b2", "content": "two", "status": "cancelled"},
    ]},
    {"id": "c", "content": "Verify"},
]


def _conv(tokens: Any, *, session: Any = "thread-1", agent: str = "codex", expires: Any = None,
          messages: list | None = None, stats: Any = True) -> dict:
    doc: dict[str, Any] = {"id": "chat-1", "upstream_session_id": session, "messages": messages or MESSAGES}
    doc["coding_agent_stats"] = {"context_tokens": tokens, "coding_agent": agent, "cache_expires_at": expires} if stats is True else stats
    return doc


CASES: dict[str, dict[str, Any]] = {
    "solo stays under the team limit": {"conv": _conv(2_500_000), "team": False},
    "team past the limit, with plan": {"conv": _conv(2_345_678), "team": True, "plan": PLAN},
    "team just under": {"conv": _conv(1_999_999), "team": True},
    "no session": {"conv": _conv(9_000_000, session="  "), "team": True},
    "cursor window past solo": {"conv": _conv(350_000, agent="cursor"), "team": False, "plan": []},
    "cursor window under": {"conv": _conv(349_999, agent="cursor"), "team": False},
    "string tokens": {"conv": _conv("2000000"), "team": True},
    "no stats": {"conv": _conv(0, stats=None), "team": True},
    "no replies": {"conv": _conv(3_000_000, messages=[{"role": "user", "text": "hi"}]), "team": True},
    "cold expired and big": {"conv": _conv(200_000, expires=NOW - 1), "team": False},
    "cold not expired": {"conv": _conv(500_000, expires=NOW + 1), "team": False},
    "cold small": {"conv": _conv(199_999, expires=NOW - 1), "team": False},
    "cold bad stamp": {"conv": _conv(500_000, expires="soon"), "team": False},
}


def _python(case: dict[str, Any], monkeypatch: pytest.MonkeyPatch) -> dict[str, Any]:
    from backend.agent.coding_agents import plans, session_refresh

    team = bool(case.get("team"))
    monkeypatch.setattr(session_refresh, "_team_chat", lambda _conv_id: team)
    plan = case.get("plan")
    monkeypatch.setattr(plans, "load_plan", lambda _conv_id: None if plan is None else {"nodes": plan})
    conv = SimpleNamespace(**case["conv"])
    out = {
        "fresh": session_refresh.needs_fresh_session(conv),
        "handoff": session_refresh.fresh_session_handoff(conv),
        "cold": session_refresh.needs_cold_compact(conv, NOW),
        "env": sorted(session_refresh.team_cache_env("chat-1").items()),
    }
    session_refresh.start_fresh(conv)
    out["started_fresh"] = vars(conv)
    return out


@pytest.mark.parametrize("name", list(CASES))
def test_session_refresh_matches_python(rust, name: str, monkeypatch: pytest.MonkeyPatch) -> None:  # noqa: F811
    if "CLAUDE_CODE_PROMPT_CACHE_TTL" in os.environ:
        pytest.skip("the person's own cache TTL is set; both sides keep it")
    case = {**CASES[name], "now": NOW}
    expected = _python(case, monkeypatch)
    status, body = rust.request("/__rs/cli/session", {"cases": [case]})
    assert status == 200 and body["ok"], body
    got = body["cases"][0]
    got["env"] = [tuple(pair) for pair in got["env"]]
    assert got == expected


def test_rewound_is_taken_once(rust) -> None:  # noqa: F811
    status, body = rust.request("/__rs/cli/session", {"cases": [], "rewound": f"chat-{uuid.uuid4().hex}"})
    assert status == 200 and body["ok"], body
    assert body["rewound"] == [True, True, False]

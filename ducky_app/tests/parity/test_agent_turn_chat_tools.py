"""A chat's own context tools on Rust (`agent/turn/chat_tools.rs`) answer and store what
Python's `ducky_panel` handlers do: get/reset/restore chat context, fresh session and
rename self. Each side gets its own copy of the chat (Python's saves may still sit in its
write queue); the copies differ only in their ids.

The meter itself (`compute_context_usage`: used tokens, window, breakdown, prices) is not
ported yet, so Python's is replaced by the logged usage both sides report."""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any

import pytest

from .test_tools_core import python_call

PY, RS = "ctx-tools-py-5e1", "ctx-tools-rs-5e1"
USAGE = {"total_input": 120, "total_output": 30, "total_cache_read": 60, "total_cache_write": 5,
         "calls": [{"input_tokens": 120, "output_tokens": 30, "cache_read_tokens": 60, "ts": 1.0}]}
FIELDS = ("title", "upstream_session_id", "coding_agent_stats", "token_usage", "skill_snapshot",
          "disabled_packs", "enabled_packs", "enabled_subskills", "enabled_skills")


def _meter(conv_id: str, model: str, *, mode: str = "agent", **_: Any) -> dict[str, Any]:
    from frontend.ui_web.chats.conversations import load_conversation
    from frontend.ui_web.context_omit import context_omit_set
    from frontend.ui_web.token_usage import token_usage_report

    conv = load_conversation(conv_id)
    r = token_usage_report(conv)
    return {
        "used_tokens": 0, "context_limit": 0, "input_tokens": r["total_input"], "output_tokens": r["total_output"],
        "total_tokens": r["total_input"] + r["total_output"], "total_cache_read": int(r.get("total_cache_read") or 0),
        "total_cache_write": int(r.get("total_cache_write") or 0), "cache_hit_rate": float(r.get("cache_hit_rate") or 0),
        "cache_hit_rate_cumulative": float(r.get("cache_hit_rate_cumulative") or 0),
        "call_count": int(r.get("call_count") or 0), "calls": list(r.get("calls") or []), "cost_usd": None,
        "breakdown": [], "omitted": sorted(context_omit_set(conv)),
    }


def _restore_skill(conv: Any, project_root: str | None = None) -> None:
    # Rust leaves the snapshot for the next turn to build.
    conv.disabled_packs = []
    conv.skill_snapshot = ""


@pytest.fixture
def chats(rust_store, monkeypatch):
    from backend.store import switch
    from backend.tools.panel import ducky_panel
    from frontend.ui_web import context_control
    from frontend.ui_web.agent_turns import push

    monkeypatch.setattr(switch, "use_db", lambda table: True)
    monkeypatch.setattr("frontend.ui_web.context_tokens.compute_context_usage", _meter)
    monkeypatch.setattr(context_control, "_restore_skill_data", _restore_skill)
    monkeypatch.setattr(push, "_resolve_push", lambda p=None: (lambda event: None))
    monkeypatch.setattr("backend.tools.panel.panel_ui._resolve_ask_user_conv_id", lambda: PY)
    monkeypatch.setattr(ducky_panel, "_resolve_sender", lambda sender="": PY)
    return rust_store


def _attachments(conv_id: str) -> Path:
    return Path(os.environ["LOCALAPPDATA"]) / "UEFN-Ducky" / "chats" / "projects" / "_no_project" / "conversations" / conv_id / "attachments"


def _make(conv_id: str, n_messages: int = 3, **doc: Any) -> None:
    from backend.store.repos import chats as repo

    messages = [{"role": "user" if i % 2 == 0 else "assistant", "content": f"m{i}", "ts": float(i)} for i in range(n_messages)]
    base = {"id": conv_id, "title": "Old name", "created": 1.0, "updated": 1.0, "model": "", "provider": "",
            "token_usage": USAGE, "upstream_session_id": "sess-1", "coding_agent_stats": {"turns": 2},
            "skill_snapshot": "skills here", "context_omit": ["rules"]}
    repo.conv_save("_no_project", {**base, **doc}, messages=messages)
    (_attachments(conv_id)).mkdir(parents=True, exist_ok=True)
    (_attachments(conv_id) / "a.png").write_bytes(b"x")


def _stored(conv_id: str, python: bool) -> dict[str, Any]:
    from backend.store.repos import chats as repo
    from frontend.ui_web.chats.conversations import load_conversation

    if python:
        conv = load_conversation(conv_id)
        get, messages = (lambda name: getattr(conv, name, None)), list(conv.messages or [])
    else:
        doc = repo.conv_get(conv_id) or {}
        get, messages = doc.get, list(doc.get("messages") or [])
    out = {name: get(name) for name in FIELDS}
    out["context_omit"] = sorted(get("context_omit") or []) if get("context_omit") is not None else None
    out["messages"] = len(messages)
    out["attachments"] = _attachments(conv_id).is_dir()
    return out


def _both(rust, name: str, args_for, **doc: Any) -> tuple[Any, Any]:
    """Python on its copy, Rust on its own: the parsed answers, ids aligned."""
    n = doc.pop("n_messages", 3)
    _make(PY, n, **doc)
    _make(RS, n, **doc)
    theirs = python_call(name, args_for(PY))
    status, ours = rust.request(f"/__rs/agent/turn/chat_tools/{name}", {"args": args_for(RS), "identity": {"conv_id": RS}})
    assert status == 200, ours
    assert ours["isError"] == theirs["isError"], (ours, theirs)
    said = [json.loads(json.dumps(r).replace(RS, PY)) for r in (ours, theirs)]
    if not theirs["isError"]:
        said = [json.loads(r["content"][0]["text"]) for r in said]
        for answer in said:
            for key in ("cleared", "restored", "omitted"):
                if isinstance(answer, dict) and key in answer:
                    answer[key] = sorted(answer[key])
    assert said[0] == said[1], f"{name}:\nrust   {said[0]}\npython {said[1]}"
    return said[0], said[1]


@pytest.mark.parametrize("n_messages,doc", [
    (3, {}),
    (30, {}),
    (45, {}),
    (45, {"context_summary": "older turns", "context_summary_through": 30}),
    (3, {"context_summary": "short", "context_summary_through": 2, "context_summary_tokens": 7, "context_omit": ["tools", "skill"]}),
])
def test_get_chat_context(chats, n_messages, doc) -> None:
    _both(chats, "ducky_get_chat_context", lambda cid: {"conv_id": cid}, n_messages=n_messages, **doc)


def test_get_chat_context_of_a_missing_chat(chats) -> None:
    _both(chats, "ducky_get_chat_context", lambda cid: {"conv_id": " nope "})


@pytest.mark.parametrize("segments", [
    ["conversation"], ["session"], ["skill"], ["mcp_tools", "Rules"], ["all"], ["system", "tool_index", "draft"],
    ["bogus"], [], [""],
])
def test_reset_chat_context(chats, segments) -> None:
    _both(chats, "ducky_reset_chat_context", lambda cid: {"conv_id": cid, "segments": segments})
    assert _stored(RS, python=False) == _stored(PY, python=True)


@pytest.mark.parametrize("segments", [["rules"], ["mcp_tools"], ["skill"], ["all"], ["conversation"], ["nope"]])
def test_restore_chat_context(chats, segments) -> None:
    omit = {"context_omit": ["rules", "tools", "mcp", "skill", "system"], "disabled_packs": ["verse"]}
    _both(chats, "ducky_restore_chat_context", lambda cid: {"conv_id": cid, "segments": segments}, **omit)
    assert _stored(RS, python=False) == _stored(PY, python=True)


@pytest.mark.parametrize("handoff", ["  Goal: ship it.\nDone: the parser.  ", "   ", "é" * 5])
def test_fresh_session(chats, handoff) -> None:
    from backend.store.repos import kv

    _both(chats, "ducky_fresh_session", lambda cid: {"handoff": handoff})
    if handoff.strip():
        ours, theirs = (kv.get_doc("workspace_state", f"fresh_session:{cid}") for cid in (RS, PY))
        assert ours["handoff"] == theirs["handoff"] == handoff.strip() and ours["at"] > 0


@pytest.mark.parametrize("title", ["**\"verse coder for npcs.\"**", "NPC VFX Artist!", "a b c d e f", "   "])
def test_rename_self(chats, title) -> None:
    _both(chats, "ducky_rename_self", lambda cid: {"title": title})
    assert _stored(RS, python=False)["title"] == _stored(PY, python=True)["title"]


def test_no_calling_chat_is_refused(chats) -> None:
    for name, args in (("ducky_fresh_session", {"handoff": "x"}), ("ducky_rename_self", {"title": "Coder"})):
        status, ours = chats.request(f"/__rs/agent/turn/chat_tools/{name}", {"args": args, "identity": {}})
        assert status == 200 and ours["isError"], ours

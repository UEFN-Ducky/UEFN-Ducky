"""``agent_host/context_memory.rs`` folds a chat's older turns as
``backend/agent/context_memory.py`` does (digest, prune, format, chunks, mechanical compress)."""

from __future__ import annotations

from types import SimpleNamespace

import pytest

import frontend.ui_web.panel_api  # noqa: F401 — before a stand-in is in chats.saves: the panel would keep it
from backend.agent import context_memory as py

_MESSAGES = [
    {"role": "user", "content": "  Build a tower near spawn  "},
    {"role": "assistant", "content": "On it.", "blocks": [
        {"type": "tool_call", "name": "spawn_actor", "status": "success", "result": {"data": "é" * 300}},
        {"type": "tool_call", "name": "ping"},
        {"type": "tool_call", "name": "", "status": "x"},
        {"type": "text", "text": "hm"},
        "not a block",
    ]},
    {"role": "tool", "content": "done"},
    {"content": "no role " * 80},
    {"role": "assistant", "content": ["a list"]},
    {"role": "user", "content": "   "},
] + [{"role": "user" if i % 2 else "assistant", "content": f"turn {i} " + "w" * 3000} for i in range(30)]


def _rs(rust_store, body: dict):
    status, out = rust_store.request("/__rs/agent_host/context_memory", body)
    assert status == 200, out
    return out


def test_pure_parts_match_python(rust_store):
    rs = lambda op, **kw: _rs(rust_store, {"op": op, "messages": _MESSAGES, **kw})  # noqa: E731
    assert rs("digest") == py.mechanical_digest(_MESSAGES)
    assert rs("digest", max_lines=3) == py.mechanical_digest(_MESSAGES, max_lines=3)
    assert rs("prune") == py._prune_tool_results_for_summary(_MESSAGES)
    assert rs("format") == py._format_messages_for_llm(_MESSAGES)
    assert rs("format", max_chars=500) == py._format_messages_for_llm(_MESSAGES, max_chars=500)
    assert rs("chunks") == [len(c) for c in py._fold_chunks(_MESSAGES)]
    assert rs("goal") == py._original_user_goal(_MESSAGES)
    for through, keep in [(0, 20), (2, 34), (5, 1), (100, 3)]:
        assert rs("slice", through=through, keep=keep) == len(py._slice_for_summary(_MESSAGES, through, keep))


def test_durable_bullets_match_python(rust_store, monkeypatch):
    digest = "- Always use /Game paths\n* device: trigger\n-no space path\n  - prefer Verse\n- chit chat\n- never x"
    seen = {}
    import backend.memory.project as project

    monkeypatch.setattr(project, "append_entry", lambda name, text, **kw: seen.setdefault("text", text))
    py._maybe_extract_durable(digest, ducky_name="Me", project_root="")
    assert _rs(rust_store, {"op": "durable", "digest": digest}) == seen["text"].split("\n")


@pytest.mark.parametrize("through,keep,summary,force", [(0, 20, "", False), (4, 10, "Old notes", False), (0, 50, "", True), (36, 20, "s", False)])
def test_mechanical_compress_matches_python(rust_store, monkeypatch, through, keep, summary, force):
    import frontend.ui_web.chats.saves as saves

    monkeypatch.setattr(saves, "save_conversation", lambda *a, **k: None)
    monkeypatch.setattr(py, "_maybe_extract_durable", lambda *a, **k: None)
    settings = SimpleNamespace(memory_keep_last_messages=keep, memory_compress_messages=40, memory_compress_tokens=80_000, uefn_project_root="")
    conv = SimpleNamespace(messages=list(_MESSAGES), context_summary=summary, context_summary_through=through, context_summary_tokens=7, ducky_name="", model="", provider="")
    should = py.should_compress(conv, settings=settings, force=False)
    want = py.compress_conversation(conv, settings=settings, force=force, use_llm=False)
    got = _rs(rust_store, {"op": "compress", "messages": _MESSAGES, "keep": keep, "summary": summary, "through": through, "tokens": 7, "should": should, "force": force})
    assert got["answer"] == want
    assert got["summary"] == (conv.context_summary if want["compressed"] else None)

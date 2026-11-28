"""A chat's own context tools on Rust (`agent/turn/chat_tools.rs`) answer and store what
Python's `ducky_panel` handlers do: get/reset/restore chat context, fresh session and
rename self. Each side gets its own copy of the chat (Python's saves may still sit in its
write queue); the copies differ only in their ids.

The meter's prompt rows (system, rules, skills, tools) are not ported yet, so Python's
`compute_context_usage` is replaced by its model choice, window, prices and history rows
(Python's own `model_pricing`, `context_limit_for_model` and `_conversation_report` on the
same listed models) and the logged usage."""

from __future__ import annotations

import json
import os
from pathlib import Path
from typing import Any

import pytest

from backend.agent.model_fetch import model_info_from_row

from .test_tools_core import python_call

# Ids that differ in one digit: the meter counts them (summary head, cleared stubs) alike.
PY, RS = "ctxtools1", "ctxtools2"
USAGE = {"total_input": 120, "total_output": 30, "total_cache_read": 60, "total_cache_write": 5,
         "calls": [{"input_tokens": 120, "output_tokens": 30, "cache_read_tokens": 60, "ts": 1.0}]}
FIELDS = ("title", "upstream_session_id", "coding_agent_stats", "token_usage", "skill_snapshot",
          "disabled_packs", "enabled_packs", "enabled_subskills", "enabled_skills")


MODELS = {
    "anthropic": [{"id": "claude-x", "context_limit": 200000, "price_in": 3.0, "price_out": 15.0,
                   "price_cached_in": 0.3, "price_cache_write": 3.75}],
    "ollama": [{"id": "qwen3:latest", "context_limit": 32768}],
    "openai": [{"id": "gpt-5", "context_limit": 400000, "price_in": 1.25, "price_out": 10.0}],
}


def _meter(conv_id: str, model: str, *, mode: str = "agent", **_: Any) -> dict[str, Any]:
    """`compute_context_report` without its prompt rows (see the module's words)."""
    from backend.agent.model_pricing import call_cost_usd, estimate_cost_usd, resolve_provider_for_model, usage_cost_report
    from frontend.settings import PanelSettings
    from frontend.ui_web.chats.conversations import load_conversation
    from frontend.ui_web.context_omit import context_omit_set
    from frontend.ui_web import context_tokens as ct
    from frontend.ui_web.token_usage import token_usage_report

    context_limit_for_model = ct.context_limit_for_model
    settings = PanelSettings.load()
    conv = load_conversation(conv_id)
    model = (model or "").strip() or (conv.model or "").strip() or (settings.agent_model or "").strip()
    provider = (conv.provider or "").strip().lower()
    if not provider and model:
        provider = resolve_provider_for_model(model, settings.agent_provider or "")
    if not provider:
        provider = (settings.agent_provider or "").strip().lower()
    r = token_usage_report(conv)
    calls = list(r.get("calls") or [])
    i, o = int(r["total_input"]), int(r["total_output"])
    if calls:
        cost = usage_cost_report(provider, model, calls)
    elif i or o:
        cost = estimate_cost_usd(provider, model, input_tokens=i, output_tokens=o,
                                 cache_read_tokens=int(r.get("total_cache_read") or 0),
                                 cache_write_tokens=int(r.get("total_cache_write") or 0))
    else:
        cost = None
    summarized, conversation, s_items, c_items = ct._conversation_report(
        list(conv.messages or []), model=model, provider=provider,
        tool_result_format=settings.tool_result_format or "toon", keep_last=ct._keep_last_messages(settings),
        context_summary=str(conv.context_summary or ""), context_summary_through=int(conv.context_summary_through or 0),
        context_summary_tokens=int(conv.context_summary_tokens or 0), conv_id=conv.id, apply_stale_clear=True)
    breakdown = [ct._breakdown_item("summarized", summarized, s_items)] if summarized > 0 else []
    breakdown.append(ct._breakdown_item("conversation", conversation, c_items))
    return {
        "used_tokens": sum(ct._breakdown_used_tokens(item) for item in breakdown), "context_limit": context_limit_for_model(model, provider) or 0, "input_tokens": i, "output_tokens": o,
        "total_tokens": i + o, "total_cache_read": int(r.get("total_cache_read") or 0),
        "total_cache_write": int(r.get("total_cache_write") or 0), "cache_hit_rate": float(r.get("cache_hit_rate") or 0),
        "cache_hit_rate_cumulative": float(r.get("cache_hit_rate_cumulative") or 0),
        "call_count": int(r.get("call_count") or 0),
        "calls": [{**c, "cost_usd": call_cost_usd(c, fallback_provider=provider, fallback_model=model)} for c in calls],
        "cost_usd": cost, "breakdown": breakdown, "omitted": sorted(context_omit_set(conv)),
    }


def _restore_skill(conv: Any, project_root: str | None = None) -> None:
    # Rust leaves the snapshot for the next turn to build.
    conv.disabled_packs = []
    conv.skill_snapshot = ""


@pytest.fixture
def chats(rust_store, monkeypatch):
    from backend.agent import model_fetch
    from backend.store import switch
    from backend.store.repos import kv
    from backend.tools.panel import ducky_panel
    from frontend.ui_web import context_control
    from frontend.ui_web.agent_turns import push

    monkeypatch.setattr(switch, "use_db", lambda table: True)
    # The same listed models on both sides: Rust reads the cache doc, Python its capability cache.
    kv.set_doc("cache_docs", "models_cache", MODELS)
    monkeypatch.setattr(model_fetch, "_CAPABILITY_CACHE", {})
    for prov, rows in MODELS.items():
        model_fetch._cache_provider_models(prov, [model_info_from_row(row) for row in rows])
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

    said = doc.pop("said", "m")
    result = doc.pop("tool_result", "")
    messages = [{"role": "user" if i % 2 == 0 else "assistant", "content": f"{said}{i}", "ts": float(i)} for i in range(n_messages)]
    for i, message in enumerate(messages):
        if result and message["role"] == "assistant":
            message["blocks"] = [{"type": "tool_call", "id": f"t{i}", "name": "workspace_read_file", "status": "success",
                                  "arguments": {"path": f"f{i}.txt"}, "result": {"data": f"{i}{result}"}}]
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
    (3, {"model": "gpt-5"}),
    (3, {"model": "claude-x", "provider": "anthropic", "token_usage": {**USAGE, "calls": [
        {"input_tokens": 100, "output_tokens": 20, "cache_read_tokens": 40, "model": "gpt-5", "provider": "openai"},
        {"input_tokens": 20, "output_tokens": 10, "cost_usd": 0.25}]}}),
    (3, {"model": "qwen3:latest", "provider": "openai"}),
    (3, {"model": "claude-x", "token_usage": {"total_input": 1000, "total_output": 50, "calls": []}}),
    # A 32k window caps the high-water at 21299 tokens: 30 messages of ~750 pass it.
    (30, {"model": "qwen3:latest", "provider": "ollama", "said": "x" * 3000}),
    # Ten old reads of ~2000 tokens pass the 32k window's clear trigger: the oldest are stubbed.
    (20, {"model": "qwen3:latest", "provider": "ollama", "tool_result": "y" * 8000}),
    (20, {"model": "gpt-5", "tool_result": "y" * 8000, "context_summary": "older", "context_summary_through": 4}),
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
    _both(chats, "ducky_reset_chat_context", lambda cid: {"conv_id": cid, "segments": segments, "model": "gpt-5"})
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

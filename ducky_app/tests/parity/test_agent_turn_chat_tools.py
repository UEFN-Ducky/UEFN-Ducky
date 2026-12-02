"""A chat's own context tools on Rust (`agent/turn/chat_tools.rs`) answer and store what
Python's `ducky_panel` handlers do: get/reset/restore chat context, fresh session and
rename self. Each side gets its own copy of the chat (Python's saves may still sit in its
write queue); the copies differ only in their ids.

Both meters run whole. The MCP Tools row is the one left out of the comparison: Python's
holds its MCP server's instructions, plugin blocks and tool index, which Rust doesn't
build, and each side lists its own tool server. No gateway registers a cache mode on Rust
yet, so Python's is off too."""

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


def _row_cost(row: dict[str, Any]) -> int:
    return int(row.get("active_tokens") or 0) if row.get("gated") else int(row["tokens"])


def _without_tools(answer: Any) -> None:
    """Drop the MCP Tools row (see the module's words); both sides must still show it."""
    if not isinstance(answer, dict):
        return
    rows = answer.get("breakdown")
    if isinstance(rows, list):
        tools = [r for r in rows if r["id"] == "mcp_tools"]
        answer["breakdown"] = [r for r in rows if r["id"] != "mcp_tools"]
        answer["used_tokens"] -= sum(_row_cost(r) for r in tools)
        answer["tools_row"] = len(tools)
    after = answer.get("usage_after")
    if isinstance(after, dict):
        after["used_tokens"] = after["used_tokens"] > 0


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
    from frontend.ui_web import context_control, context_tokens
    from frontend.ui_web.agent_turns import push

    monkeypatch.setattr(switch, "use_db", lambda table: True)
    # Python's rules read the last run's tool format (a JSON run in test_agent_turn leaves
    # it behind); Rust reads the settings. No run here: both use the setting's TOON.
    from backend.agent import serialization
    monkeypatch.setattr(serialization, "_FORMAT_OVERRIDE", None)
    monkeypatch.delenv("UEFN_DUCKY_TOOL_FORMAT", raising=False)
    # The same listed models on both sides: Rust reads the cache doc, Python its capability cache.
    kv.set_doc("cache_docs", "models_cache", MODELS)
    monkeypatch.setattr(model_fetch, "_CAPABILITY_CACHE", {})
    for prov, rows in MODELS.items():
        model_fetch._cache_provider_models(prov, [model_info_from_row(row) for row in rows])
    monkeypatch.setattr(context_tokens, "_cache_mode_for_provider", lambda provider, settings: None)
    # Each side lists its own tools; Python's would only warm in the background.
    monkeypatch.setattr(context_tokens, "_tool_definition_report_sync", lambda *a, **k: (0, []))
    monkeypatch.setattr("backend.bridge.listener_get_health", lambda *a, **k: None)
    monkeypatch.setattr(context_control, "_restore_skill_data", _restore_skill)
    monkeypatch.setattr(push, "_resolve_push", lambda p=None: (lambda event: None))
    monkeypatch.setattr("backend.tools.panel.panel_ui._resolve_ask_user_conv_id", lambda: PY)
    monkeypatch.setattr(ducky_panel, "_resolve_sender", lambda sender="": PY)
    # The shipped packs are in AppData as the app's start leaves them; Rust seeds them on a
    # chat load, which would otherwise race Python's reset in this fresh folder.
    from backend.skills.seeding import seed_skill_packs

    seed_skill_packs()
    return rust_store


def _attachments(conv_id: str) -> Path:
    return Path(os.environ["LOCALAPPDATA"]) / "UEFN-Ducky" / "chats" / "projects" / "_no_project" / "conversations" / conv_id / "attachments"


def _make(conv_id: str, n_messages: int = 3, **doc: Any) -> None:
    from backend.store.repos import chats as repo
    from frontend.ui_web.chats.saves import flush_chat_saves

    # The last test's Python save may still wait in its writer queue: written after this
    # row, it would put the old chat back (seen on CI Linux).
    flush_chat_saves()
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
            _without_tools(answer)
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
    # The prompt rows: rules and personality shown, a placeholder name asks for one, skills
    # gated until a user message asks for Verse work, then counted in full.
    (3, {"context_omit": [], "ducky_personality": "Kind and brief."}),
    (3, {"context_omit": [], "title": "New ducky 3"}),
    (3, {"context_omit": [], "said": "please compile the verse "}),
    (3, {"context_omit": ["system", "personality", "mcp"], "skill_snapshot": "", "ducky_personality": "Kind."}),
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


AGENT_MODELS = {"claude_code": [{"id": "sonnet", "context_limit": 200000, "price_in": 3.0, "price_out": 15.0,
                                 "price_cached_in": 0.3}]}


def _no_permissions(*_: Any, **__: Any) -> dict[str, Any]:
    raise RuntimeError("the permission fields are not ported")


@pytest.mark.parametrize("n_messages,doc", [
    (3, {}),
    (3, {"coding_agent_stats": {"model": "sonnet", "context_tokens": 5000, "num_turns": 2}, "upstream_session_id": "claude_code:abc"}),
    (6, {"coding_agent_stats": {"model": "sonnet", "context_limit": 100000}, "token_usage": {**USAGE, "calls": [
        {"input_tokens": 900, "output_tokens": 30, "cache_read_tokens": 800, "cache_write_tokens": 50}]}}),
    (20, {"tool_result": "y" * 8000, "context_summary": "older", "context_summary_through": 4,
          "coding_agent_stats": {"context_tokens": 100}}),
    (0, {"token_usage": {}, "coding_agent_stats": {}}),
])
def test_external_agent_meter(chats, monkeypatch, n_messages, doc) -> None:
    """`_external_agent_report` with no registration: tokens counted as the agent's own id."""
    from backend.agent import model_fetch
    from backend.store.repos import chats as repo
    from frontend.settings import PanelSettings
    from frontend.ui_web import context_tokens as ct
    from frontend.ui_web.chats.conversations import load_conversation

    monkeypatch.setattr("backend.uefn_plugins.plugin_host.gateways.get_coding_agent_registration", lambda *a, **k: None)
    monkeypatch.setattr("backend.tools.panel.permission_prompt.chat_permissions", _no_permissions)
    model_fetch._cache_provider_models("claude_code", [model_info_from_row(row) for row in AGENT_MODELS["claude_code"]])
    _make(PY, n_messages, **doc)
    conv = load_conversation(PY)
    settings = PanelSettings.load()
    theirs = ct._external_agent_report(conv, settings, "claude_code", "", include_content=False, chat=ct.MeterChat.of(conv))
    theirs.pop("cache_expires_at", None)
    body = {"doc": repo.conv_get(PY), "agent": "claude_code", "model": "", "models": {**MODELS, **AGENT_MODELS},
            "agent_provider": settings.agent_provider or "", "fmt": settings.tool_result_format or "toon"}
    status, ours = chats.request("/__rs/agent/turn/external", body)
    assert status == 200, ours
    assert ours == json.loads(json.dumps(theirs)), f"\nrust   {ours}\npython {theirs}"


def test_no_calling_chat_is_refused(chats) -> None:
    for name, args in (("ducky_fresh_session", {"handoff": "x"}), ("ducky_rename_self", {"title": "Coder"})):
        status, ours = chats.request(f"/__rs/agent/turn/chat_tools/{name}", {"args": args, "identity": {}})
        assert status == 200 and ours["isError"], ours

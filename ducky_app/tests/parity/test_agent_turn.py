"""The turn loop: both runners send a provider the same messages, read the same tool
results back, and leave the same saved turn, on a scripted model and scripted tools.

Rust answers through its test probe (``/__rs/agent/turn/<what>``); Python runs its real
``AgentRunner`` with the prompt, the tool catalog and the provider swapped for the script."""

from __future__ import annotations

import asyncio
import dataclasses
import json
from types import SimpleNamespace
from typing import Any

import pytest

from .parity_harness import plain

_FMTS = ("toon", "json")

# Tool results as tools return them: plain text, JSON text, big, a skill, the slimmed ones.
_PAYLOADS = (
    ("ping", {"ok": True, "tool": "ping", "data": "pong"}),
    ("ping", {"ok": True, "tool": "ping", "data": json.dumps({"status": "ok", "version": "1", "commands": [f"c{n}" for n in range(20)]})}),
    ("workspace_read_file", {"ok": True, "tool": "workspace_read_file", "data": "line one\nline: two\t\"q\""}),
    ("workspace_read_file", {"ok": True, "tool": "workspace_read_file", "data": "x" * 20_000}),
    ("web_search", {"ok": True, "tool": "web_search", "data": "y" * 90_000}),
    ("find_devices", {"ok": True, "tool": "find_devices", "data": json.dumps({"devices": [{"label": f"d{n}", "x": n * 1.5} for n in range(12)], "count": 12})}),
    ("workspace_list_verse_errors", {"ok": True, "tool": "workspace_list_verse_errors", "data": json.dumps({"files": [
        {"path": "a.verse", "errors": 1, "warnings": 1, "items": [{"line": 3, "severity": "warning", "message": "w" * 200}, {"line": 9, "message": "bad"}]},
        {"path": "b.verse", "errors": 0},
    ]})}),
    ("workspace_list_verse_errors", {"ok": True, "tool": "workspace_list_verse_errors", "data": json.dumps({"files": [{"path": "a.verse"}], "from_cache": True})}),
    ("get_all_actors", {"ok": True, "tool": "get_all_actors", "data": json.dumps({"actors": [{"n": str(n), "tags": ["a", "b"]} for n in range(30)]})}),
    ("big_tree", {"ok": True, "tool": "big_tree", "data": json.dumps({"rows": [{"kids": list(range(50)), "name": "z" * 900}] * 40, "status": "ok"})}),
    ("screenshot", {"ok": True, "tool": "screenshot", "data": json.dumps({"png_base64": "A" * 500, "path": "C:/x.png", "empty": {}, "none": None, "neg": -0.5, "flag": False})}),
    ("uefn_skill", {"ok": True, "tool": "uefn_skill", "data": "# Skill\n\n- a\n- b"}),
    ("uefn_skill", {"ok": True, "tool": "uefn_skill", "data": {"k": "v"}}),
    ("delete_asset", {"ok": False, "tool": "delete_asset", "error": "Refused: not found", "hint": "check the path"}),
    ("odd", {"ok": False, "tool": "odd", "error": "e" * 17_000}),
    ("weird_keys", {"ok": True, "tool": "weird_keys", "data": json.dumps({"a b": 1, "true": "true", "12": "012", "-x": "-", "": "", "é": "ü:[]", "n": 1e-7, "f": 2.0})}),
)  # fmt: skip
_RAW = ("", "   ", "not json at all", "[1, 2]", "z" * 17_000)

# Saved tool blocks as chats keep them.
_BLOCKS = (
    {"type": "tool_call", "id": "a", "name": "ping", "status": "success", "llm_content": "ok: true"},
    {"type": "tool_call", "id": "b", "name": "ping", "status": "success", "result": {"ok": True, "data": "pong", "hint": ""}},
    {"type": "tool_call", "id": "c", "name": "find_devices", "status": "success", "result": {"ok": True, "data": {"devices": [], "count": 0}}},
    {"type": "tool_call", "id": "d", "name": "t", "status": "error", "result": {"ok": False, "data": "", "error": "boom", "hint": "h"}},
    {"type": "tool_call", "id": "e", "name": "t", "status": "error", "result": {"ok": False, "data": ""}},
    {"type": "tool_call", "id": "f", "name": "t", "status": "rejected", "result": {}},
    {"type": "tool_call", "id": "g", "name": "t", "status": "success", "result": {"no_data": 1}},
    {"type": "tool_call", "id": "h", "name": "t", "status": "error", "result": "plain text"},
    {"type": "tool_call", "id": "i", "name": "", "status": "success"},
)  # fmt: skip


def _chats() -> list[list[dict[str, Any]]]:
    """Saved chats: plain talk, tool turns with text between batches, stubs, odd rows."""
    tool = lambda i, name="ping", **extra: {"type": "tool_call", "id": i, "name": name, "arguments": {"i": i}, "status": "success", "llm_content": f"r{i}", **extra}  # noqa: E731
    return [
        [],
        [{"role": "user", "content": "hi"}, {"role": "assistant", "content": "hello"}],
        [{"role": "user", "text": "old field"}, {"role": "assistant", "text": "old reply", "thinking": "hm"}],
        [{"role": "user", "content": "go"}, {"role": "assistant", "content": "done", "blocks": [
            {"type": "thinking", "text": "plan"}, {"type": "text", "text": " first "}, tool("1"), tool("2"),
            {"type": "text", "text": "then"}, tool("3"), {"type": "thinking", "text": "late"},
        ]}],
        [{"role": "assistant", "content": "", "blocks": [tool("1"), tool("1"), tool(" 2 "), {"type": "tool_call", "name": ""}]}],  # an id-less call gets a random one
        [{"role": "assistant", "content": "", "blocks": [{"type": "text", "text": "only text"}, {"type": "text", "text": "  "}]}],
        [{"role": "assistant", "content": "x", "blocks": [tool("s", "uefn_skill"), tool("p")]}],
        [{"role": "tool", "content": "raw", "tool_call_id": "t9"}, {"role": "system", "content": "as user"}],
        [{"role": "assistant", "blocks": [_BLOCKS[1], _BLOCKS[3], _BLOCKS[6]]}],
        [{"role": "user", "content": "Zoë — ünïcödé"}, {"role": "assistant", "content": "ok", "blocks": [tool("u", arguments=None)]}],
    ]  # fmt: skip


def _rust(rust_store, what: str, body: dict) -> Any:
    status, answer = rust_store.request(f"/__rs/agent/turn/{what}", body)
    assert status == 200, answer
    return answer


@pytest.mark.parametrize("fmt", _FMTS)
def test_tool_results_read_the_same(rust_store, fmt) -> None:
    from backend.agent.serialization import format_rejected_tool_result, format_tool_block_for_llm, format_tool_result_for_llm

    cases = [(tool, json.dumps(payload, ensure_ascii=False)) for tool, payload in _PAYLOADS] + [("ping", raw) for raw in _RAW]
    for tool, payload in cases:
        ours = _rust(rust_store, "format", {"tool": tool, "payload": payload, "fmt": fmt})["text"]
        assert ours == format_tool_result_for_llm(tool, payload, fmt=fmt), (tool, payload[:200])
    for block in _BLOCKS:
        assert _rust(rust_store, "block", {"block": block, "fmt": fmt})["text"] == format_tool_block_for_llm(block, fmt=fmt), block
    rejected = _rust(rust_store, "run", {"model": "m", "fmt": fmt, "user_text": "x", "gates": {"t": "refuse"},
                                         "steps": [[{"kind": "tool_calls", "tool_calls": [{"id": "1", "name": "t"}]}], [{"kind": "done"}]]})  # fmt: skip
    from backend.agent.runner import _REFUSED_BY_SETTING
    from backend.agent.tools import ToolCallResult

    refused = ToolCallResult(ok=False, tool="t", error=_REFUSED_BY_SETTING).to_json_str()
    assert rejected["requests"][1]["messages"][-1]["content"] == format_tool_result_for_llm("t", refused, fmt=fmt)
    assert format_rejected_tool_result(fmt=fmt) != format_tool_result_for_llm("t", refused, fmt=fmt)


@pytest.mark.parametrize("fmt", _FMTS)
def test_a_saved_chat_is_sent_the_same(rust_store, fmt) -> None:
    from backend.agent.runner import AgentRunner, RunConfig

    runner = AgentRunner(RunConfig(tool_result_format=fmt))
    for chat in _chats():
        for stubs in ((), ("uefn_skill",)):
            theirs = [dataclasses.asdict(m) for m in runner._history_to_provider(chat, stub_tools=frozenset(stubs))]
            ours = _rust(rust_store, "history", {"messages": chat, "stub_tools": list(stubs), "fmt": fmt})["messages"]
            assert ours == plain(theirs), chat


_STOPPED = [
    [],
    [{"role": "user", "content": "hi"}],
    [{"role": "user", "text": "hi", "content": ""}, {"role": "assistant", "content": "", "incomplete": True, "error": "Stopped"}],
    [{"role": "user", "text": "t", "attachments": [{"kind": "image"}]}, {"role": "assistant", "content": "half", "incomplete": True, "error": "x", "usage": {}}],
    [{"role": "user", "content": ["a", "b"]}, {"role": "error", "content": "boom"}],
    [{"role": "assistant", "content": "", "thinking": " t ", "incomplete": True}],
    [{"role": "assistant", "text": "said", "incomplete": False}, "odd"],
    [{"role": "user", "content": None, "attachments": "x"}, {"role": "assistant", "blocks": [{"type": "text"}], "incomplete": 1}],
]


@pytest.mark.parametrize("chat", _STOPPED)
def test_a_stopped_turn_resumes_the_same(rust_store, chat) -> None:
    import copy
    from types import SimpleNamespace

    from frontend.ui_web.agent_turns import run

    ours = _rust(rust_store, "history", {"messages": chat, "stub_tools": [], "fmt": "toon"})
    conv = SimpleNamespace(messages=copy.deepcopy(chat))
    changed = run.clear_last_interrupt(conv)
    assert ours["cleared"] == [changed, conv.messages]
    payload = run.last_user_payload(SimpleNamespace(messages=chat))
    assert ours["last_user"] == (list(payload) if payload else None)


# --- whole turns ------------------------------------------------------------------------


def _call(i: str, tool: str, /, **args: Any) -> dict:
    return {"id": i, "name": tool, "arguments": args}


_TURNS = {
    "tools then a reply": {
        "results": {"ping": [{"ok": True, "data": json.dumps({"online": True}), "duration_ms": 3}], "workspace_read_file": [{"ok": False, "error": "no file", "hint": "path?"}]},
        "steps": [
            [{"kind": "status", "text": "warming", "percent": 50.0}, {"kind": "thinking", "text": "plan"}, {"kind": "text_delta", "text": "Looking."},
             {"kind": "tool_calls", "tool_calls": [_call("a", "ping"), _call("b", "workspace_read_file", path="x"), _call("c", "spawn_actor", n=1), _call("d", "spawn_actor", n=2)],
              "usage": {"input_tokens": 10, "output_tokens": 2, "cache_read_tokens": 4}}],
            [{"kind": "text_delta", "text": "Done "}, {"kind": "text_delta", "text": "now."}, {"kind": "done", "usage": {"input_tokens": 5, "output_tokens": 1}}],
        ],
    },
    "a looping model is stopped": {"steps": [[{"kind": "tool_calls", "tool_calls": [_call("x", "ducky_get_status")]}]] * 6},
    "a write lets the read run again": {
        "steps": [[{"kind": "tool_calls", "tool_calls": [_call(f"r{n}", "workspace_list_verse_errors"), _call(f"w{n}", "workspace_write_file", path="a")]}] for n in range(4)] + [[{"kind": "done", "text": "ok"}]],
    },
    "approvals and refusals": {
        "gates": {"delete_asset": "ask", "rm": "refuse", "save_asset": "ask"}, "approvals": [False, True], "blocked": {"plan_only_tool": "Ask mode: read only"},
        "steps": [[{"kind": "tool_calls", "tool_calls": [_call("d", "delete_asset"), _call("r", "rm"), _call("s", "save_asset"), _call("p", "plan_only_tool", a=1)]}], [{"kind": "done", "text": "ok"}]],
    },
    "a retried refusal ends the turn": {
        "gates": {"rm": "refuse", "save_asset": "ask"},
        "steps": [[{"kind": "tool_calls", "tool_calls": [_call("r", "rm"), _call("s", "save_asset")]}]] * 5,
    },
    "two tool-call batches in one step": {
        "steps": [[{"kind": "tool_calls", "tool_calls": [_call("a", "ping")]}, {"kind": "tool_calls", "tool_calls": [_call("a", "ping"), _call("b", "workspace_read_file", path="x")]}], [{"kind": "done", "text": "ok"}]],
    },
    "the rename runs first and a nested call shows its tool": {
        "steps": [[{"kind": "tool_calls", "tool_calls": [_call("n", "ducky_call_tool", name="blender_x", arguments={"k": 1}), _call("m", "ducky_rename_self", title="T")]}], [{"kind": "done", "text": "ok"}]],
    },
    "a question asked again gets its answer": {
        "results": {"ducky_ask_user": [{"ok": True, "data": "blue"}]},
        "steps": [[{"kind": "tool_calls", "tool_calls": [_call("q1", "ducky_ask_user", q="color?")]}], [{"kind": "tool_calls", "tool_calls": [_call("q2", "ducky_ask_user", q="again?")]}], [{"kind": "done", "text": "ok"}]],
    },
    "an unanswered question stops the turn": {
        "results": {"ducky_ask_user": [{"ok": False, "error": "no answer"}]},
        "steps": [[{"kind": "text_delta", "text": "asking"}, {"kind": "tool_calls", "tool_calls": [_call("q", "ducky_ask_user")]}]],
    },
    "a provider error keeps what streamed": {"steps": [[{"kind": "thinking", "text": "t"}, {"kind": "text_delta", "text": "half"}, {"kind": "error", "error": "overloaded"}]]},
    "an empty error": {"steps": [[{"kind": "error"}]]},
    "the live tail and the history": {
        "dynamic": "Plan: step 2", "history": _chats()[3],
        "steps": [[{"kind": "done", "text": "fine", "usage": {"input_tokens": 1}}]],
    },
    "resume after an assistant": {"resume": True, "history": _chats()[1], "steps": [[{"kind": "done", "text": "again"}]]},
}  # fmt: skip


class _Script:
    """The scripted model and tools Python's runner gets, as the Rust probe builds them."""

    def __init__(self, case: dict) -> None:
        self.steps = [list(step) for step in case.get("steps", [])]
        self.results = {name: list(rows) for name, rows in case.get("results", {}).items()}
        self.gates = case.get("gates", {})
        self.blocked = case.get("blocked", {})
        self.approvals = list(case.get("approvals", []))
        self.requests: list[dict] = []
        self.ran: list[list] = []

    def provider(self) -> Any:
        from backend.agent.providers.base import StreamEvent, StreamEventKind, ToolCallRequest

        script = self

        class Provider:
            async def stream_turn(self, *, system, messages, tools, cancel_event=None, cache=None):
                script.requests.append({"system": system, "messages": [dataclasses.asdict(m) for m in messages], "tools": list(tools)})
                for e in script.steps.pop(0) if script.steps else []:
                    calls = [ToolCallRequest(id=c["id"], name=c["name"], arguments=dict(c.get("arguments") or {})) for c in e.get("tool_calls", [])]
                    fields = {k: v for k, v in e.items() if k not in ("kind", "tool_calls")}
                    yield StreamEvent(kind=StreamEventKind(e["kind"]), tool_calls=calls, **fields)

        return Provider()

    async def execute(self, name: str, arguments: dict, cancel_event: Any = None) -> Any:
        from backend.agent.tools import ToolCallResult

        self.ran.append([name, arguments])
        rows = self.results.get(name) or [{"ok": True}]
        row = rows.pop(0) if self.results.get(name) else rows[0]
        return ToolCallResult(ok=row.get("ok", True), tool=name, data=row.get("data", ""), error=row.get("error", ""), hint=row.get("hint", ""), duration_ms=row.get("duration_ms", 0))


@pytest.fixture
def python_turn(monkeypatch):
    """``python_turn(case, fmt)``: ``{events, requests, ran}`` from Python's runner."""
    from backend.agent import runner, serialization
    from backend.agent.runner import AgentRunner, RunConfig

    def run(case: dict, fmt: str) -> dict:
        script = _Script(case)
        tools = [{"name": name} for name in case.get("tools", [])]
        monkeypatch.setattr("backend.uefn_plugins.plugin_host.gateways.resolve_gateway_credential", lambda *a, **k: "key")
        monkeypatch.setattr(runner, "make_provider", lambda *a, **k: script.provider())
        monkeypatch.setattr(runner, "get_system_prompt_parts", lambda **k: {})
        monkeypatch.setattr(runner, "enrich_parts", lambda parts, **k: parts)
        payload = SimpleNamespace(frozen_system="SYS", dynamic_system=case.get("dynamic", ""), enable_cache=False)
        monkeypatch.setattr(runner, "build_cache_payload", lambda *a, **k: payload)
        monkeypatch.setattr("backend.agent.local_slim.provider_wants_local_slim", lambda provider: False)
        monkeypatch.setattr("backend.search.hints.skill_hint", lambda text, conv=None: "")
        monkeypatch.setattr(runner, "list_mcp_tools", lambda: asyncio.sleep(0, [SimpleNamespace(name=t["name"]) for t in tools]))
        monkeypatch.setattr(runner, "select_tools", lambda all_tools, *a, **k: list(all_tools))
        monkeypatch.setattr(runner, "compact_messages", lambda messages, *a, **k: messages)
        monkeypatch.setattr("backend.agent.context_trim.clear_stale_tool_results", lambda *a, **k: 0)
        monkeypatch.setattr(runner, "mode_tool_block_reason", lambda mode, name, args, catalog, **k: script.blocked.get(name, ""))
        monkeypatch.setattr(runner, "_tool_gate", lambda conv, name: script.gates.get(name, "run"))
        monkeypatch.setattr(runner, "allow_destructive_execution", lambda recs, cb: cb(recs))
        monkeypatch.setattr(runner, "execute_tool", script.execute)
        monkeypatch.setattr(serialization, "_count_tokens", lambda text, model="", provider="": max(1, int(len(text) / 3.2)) if text else 0)
        monkeypatch.setattr("frontend.ui_web.verse_editor.agent_sync.build_file_edit_meta", lambda *a, **k: None)
        monkeypatch.setattr("backend.agent.capture_vision.vision_attachments_from_capture_result", lambda *a, **k: [])
        monkeypatch.setattr("frontend.error_log.record_error", lambda *a, **k: None)
        monkeypatch.setattr("frontend.usage_stats.stuck", lambda *a, **k: None)

        agent = AgentRunner(RunConfig(provider="fake", model="m", tool_result_format=fmt))
        if "approvals" in case:
            agent.set_approval_callback(lambda recs: script.approvals.pop(0) if script.approvals else False)

        async def collect() -> list:
            events = []
            async for event in agent.run_turn(case.get("user_text", "go"), list(case.get("history", [])), resume=case.get("resume", False)):
                events.append(json.loads(json.dumps(dataclasses.asdict(event), default=str)))
            return events

        events = asyncio.run(collect())
        return {"events": events, "requests": script.requests, "ran": script.ran}

    return run


def _bare(value: Any) -> Any:
    """Without the times, which differ by run."""
    if isinstance(value, dict):
        return {k: _bare(v) for k, v in value.items() if k not in ("ts", "started")}
    if isinstance(value, list):
        return [_bare(v) for v in value]
    return value


@pytest.mark.parametrize("fmt", _FMTS)
@pytest.mark.parametrize("name", list(_TURNS))
def test_a_scripted_turn_goes_the_same(rust_store, python_turn, name, fmt) -> None:
    case = {"user_text": "go", **_TURNS[name]}
    theirs = python_turn(case, fmt)
    ours = _rust(rust_store, "run", {**case, "model": "m", "provider": "fake", "fmt": fmt, "system": "SYS", "tools": [{"name": t} for t in case.get("tools", [])]})
    for part in ("ran", "requests", "events"):
        assert _bare(ours[part]) == _bare(plain(theirs[part])), f"{name}: {part}"
    last = theirs["events"][-1]
    assert last["kind"] in ("done", "error")

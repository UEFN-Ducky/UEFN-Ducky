"""One coding-agent turn: Rust (`cli/runner/mod.rs`) runs it as `run_coding_agent_message`,
both on the same scripted fake adapter (no CLI, no model call): the pushes, the answer, what
the launch got, the chat after it and its final row.
"""

from __future__ import annotations

import copy
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

# Before any test runs: a panel first imported while a stand-in is in ``chats.saves`` keeps it
# for good, and every later test on this worker saves nothing.
import frontend.ui_web.panel_api  # noqa: F401

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

SYSTEM = "Ducky rules for this run."
HINT = "Skill hint: verse/core"
MEMORY = "Memory: two entries match"
CFG = {"enabled": True, "cli_path": "C:/fake/cli.exe", "default_args": "--fast"}
DROP = {"ts", "updated", "waits"}

TOOL_EVENTS = [
    {"type": "text_delta", "text": "Working"},
    {"type": "tool", "tool": {"id": "t1", "name": "mcp__uefn__ping", "arguments": {}, "status": "pending"}},
    {"type": "tool_done", "tool": {"id": "t1", "name": "mcp__uefn__ping", "status": "success", "result": "pong", "durationMs": 5}},
]
BLOCKS = [{"type": "text", "text": "Working"}, {"type": "tool_call", "id": "t1", "name": "mcp__uefn__ping", "status": "success"}, {"type": "text", "text": "Done."}]
USAGE = {"input_tokens": 1200, "output_tokens": 80, "cache_read_tokens": 900, "cost_usd": 0.25, "num_turns": 2, "context_tokens": 2100}


def _script(label: str, *, resume: bool = False, modes=("agent",), mode_aware: bool = False, available: bool = True, status: str = "",
            events=(), result: dict[str, Any] | None = None, raise_: str = "") -> dict[str, Any]:
    return {"label": label, "resume": resume, "modes": list(modes), "mode_aware": mode_aware, "available": available, "status": status,
            "events": list(events), "result": result or {}, "raise": raise_}


HISTORY = [{"role": "user", "content": "earlier ask"}, {"role": "assistant", "content": "earlier answer"}, {"role": "user", "content": "now"}]
_RESUMED = {"coding_agent": "claude_code", "upstream_session_id": "claude_code:s0"}

CASES = [
    ("resumed", {"coding_agent": "claude_code", "upstream_session_id": "claude_code:s0", "messages": [{"role": "user", "content": "now"}]}, "opus", "agent",
     _script("Claude Code", resume=True, events=TOOL_EVENTS,
             result={"ok": True, "upstream_session_id": "s1", "reply_text": " Done. ", "streamed": True, "usage": USAGE, "blocks": BLOCKS})),
    ("history_plan", {"coding_agent": "codex", "messages": HISTORY, "thinking_effort": "High"}, "gpt-x", "plan",
     _script("Codex", modes=("agent", "plan"), mode_aware=True,
             result={"ok": False, "status": "needs_login", "error": "Login needed", "effective_mode": "plan", "blocks": []})),
    ("mode_mismatch", {"coding_agent": "codex"}, "gpt-x", "ask",
     _script("Codex", modes=("agent", "ask"), mode_aware=True, result={"ok": True, "reply_text": "hi", "effective_mode": "agent", "blocks": []})),
    ("bad_mode", {"coding_agent": "codex"}, "gpt-x", "loud", _script("Codex")),
    ("unsupported", {"coding_agent": "codex"}, "gpt-x", "plan", _script("Codex")),
    ("not_mode_aware", {"coding_agent": "codex"}, "gpt-x", "plan", _script("Codex", modes=("agent", "plan"))),
    ("missing", {"coding_agent": "cursor"}, "auto", "agent", _script("Cursor", available=False, status="Cursor CLI not found")),
    ("no_model", {"coding_agent": "cursor", "model": ""}, "Default", "agent", _script("Cursor")),
    ("raised", {"coding_agent": "cursor"}, "auto", "agent", _script("Cursor", events=TOOL_EVENTS[:2], raise_="boom")),
    ("salvage", {"coding_agent": "cursor"}, "auto", "agent", _script("Cursor", result={"ok": True, "output_tail": "  raw tail  ", "blocks": []})),
    ("tool_left_open", {"coding_agent": "cursor"}, "auto", "agent",
     _script("Cursor", events=TOOL_EVENTS[:2], result={"ok": False, "status": "cancelled", "error": "", "blocks": [TOOL_EVENTS[1] | {"type": "tool_call", "id": "t1", "status": "pending"}]})),
    # A run stopped (or timed out) before it reported a session keeps the one it started on.
    *((f"{status}_keeps_session", _RESUMED, "opus", "agent",
       _script("Claude Code", resume=True, result={"ok": False, "status": status, "error": "Cancelled", "blocks": []}))
      for status in ("cancelled", "timeout")),
    ("stopped_takes_the_reported_session", _RESUMED, "opus", "agent",
     _script("Claude Code", resume=True, result={"ok": False, "status": "cancelled", "error": "Cancelled", "upstream_session_id": "s1", "blocks": []})),
    ("stale_session_cleared", _RESUMED, "opus", "agent",
     _script("Claude Code", resume=True, result={"ok": False, "status": "error", "error": "No conversation found", "blocks": []})),
]
_SESSION_AFTER = {"cancelled_keeps_session": "claude_code:s0", "timeout_keeps_session": "claude_code:s0",
                  "stopped_takes_the_reported_session": "claude_code:s1", "stale_session_cleared": ""}


def _strip(value: Any) -> Any:
    if isinstance(value, dict):
        return {k: _strip(v) for k, v in value.items() if k not in DROP}
    if isinstance(value, list):
        return [_strip(v) for v in value]
    return value


def _conv(doc: dict[str, Any]) -> dict[str, Any]:
    return {"id": "c1", "title": "Chat", "ducky_name": "Builder", "ducky_personality": "", "profile_id": "", "model": "fallback-model",
            "messages": [{"role": "user", "content": "now"}], "upstream_session_id": "", "rules_app_version": "", "thinking_effort": "",
            "coding_agent_stats": None, "token_usage": None, "terminal_session_id": "", **copy.deepcopy(doc)}


class _Fake:
    def __init__(self, script: dict[str, Any]) -> None:
        self.script, self.seen = script, None
        self.label = script["label"]
        self.capabilities = SimpleNamespace(resume=script["resume"], supported_modes=tuple(script["modes"]))

    def detect(self, settings: Any) -> Any:
        return SimpleNamespace(available=self.script["available"], status=self.script["status"])

    def _run(self, kw: dict[str, Any]) -> Any:
        from backend.agent.coding_agents.base import CodingAgentLaunchResult

        push = kw.pop("push")
        kw.pop("cancel", None)
        self.seen = kw
        for ev in self.script["events"]:
            push(copy.deepcopy(ev))
        if self.script["raise"]:
            raise RuntimeError(self.script["raise"])
        return CodingAgentLaunchResult(**copy.deepcopy(self.script["result"]))

    def launch(self, **kw: Any) -> Any:
        return self._run(kw)


class _ModeAware(_Fake):
    def launch(self, *, mode: str = "agent", **kw: Any) -> Any:  # type: ignore[override]
        return self._run({**kw, "mode": mode})


class _Changes:
    """A turn that changed no file, told as the real ``TurnFileChanges`` tells it (and Rust's
    does over the empty island): each finished call and its reply block get no edits."""

    def __init__(self, *a: Any, **k: Any) -> None:
        self.completed: list[dict[str, Any]] = []

    def wrap(self, push: Any) -> Any:
        def wrapped(event: dict[str, Any]) -> None:
            tool = event.get("tool")
            if event.get("type") == "tool_done" and isinstance(tool, dict):
                tool.pop("fileEdit", None)
                tool["fileEdits"] = []
                self.completed.append({"name": tool.get("name"), "id": tool.get("id")})
            push(event)
        return wrapped

    def enrich_blocks(self, blocks: Any) -> None:
        pending = list(self.completed)
        for block in blocks:
            if block.get("type") != "tool_call":
                continue
            match = next((row for row in pending if (row["id"] == block.get("id") if row["id"] else row["name"] == block.get("name"))), None)
            if match is not None:
                pending.remove(match)
                block.pop("file_edit", None)
                block["file_edits"] = []

    def close(self, status: str) -> None:
        pass


class _Repo:
    def insert(self, entry: dict[str, Any], retention_s: float | None = None) -> None:
        pass


@pytest.mark.parametrize("name,doc,model,mode,script", CASES, ids=[c[0] for c in CASES])
def test_turn_matches(rust, monkeypatch, tmp_path, name, doc, model, mode, script) -> None:  # noqa: F811
    import frontend
    from backend import bridge
    from backend.agent.coding_agents import file_changes, readiness, runner, session_refresh
    from backend.agent.coding_agents import mcp_inject
    from backend.search import hints
    from backend.uefn_plugins.plugin_host import gateways
    from backend.tools.panel import permission_prompt
    from backend.workspace import ai_ignore
    from frontend.ui_web import generated_images, group_orchestrator, live_agent_runs, provider_usage_log, steer, workspace_bootstrap
    from frontend.ui_web.agent_turns import state
    from frontend.ui_web.chats import saves, store

    root, home, chats = tmp_path / "island", tmp_path / "home", tmp_path / "chats"
    for folder in (root, home, chats / "c1"):
        folder.mkdir(parents=True)
    monkeypatch.setenv("USERPROFILE", str(home))
    monkeypatch.setenv("HOME", str(home))
    fake = (_ModeAware if script["mode_aware"] else _Fake)(script)
    rows: list[dict[str, Any]] = []
    monkeypatch.setattr(runner, "get_adapter", lambda agent_id: fake)
    monkeypatch.setattr(runner, "normalize_coding_agent", lambda v: v or "ducky")
    monkeypatch.setattr(runner, "PanelSettings", SimpleNamespace(load=lambda: SimpleNamespace(uefn_project_root=str(root))))
    monkeypatch.setattr(runner, "apply_workspace_env", lambda root: None)
    monkeypatch.setattr(runner, "coding_agent_cfg", lambda settings, agent_id: dict(CFG))
    monkeypatch.setattr(ai_ignore, "current_policy", lambda: SimpleNamespace(strict=False))
    monkeypatch.setattr(gateways, "get_coding_agent_registration", lambda agent_id: None)
    monkeypatch.setattr(bridge, "set_port_override", lambda port: None)
    monkeypatch.setattr(session_refresh, "_team_chat", lambda conv_id: False)
    monkeypatch.setattr(session_refresh, "take_rewound", lambda conv_id: False)
    monkeypatch.setattr(mcp_inject, "deployed_skill_packs", lambda agent_id: ("", []))
    monkeypatch.setattr(runner, "bootstrap_system_prompt", lambda **k: SYSTEM)
    monkeypatch.setattr(runner, "memory_hint", lambda *a, **k: MEMORY)
    monkeypatch.setattr(hints, "skill_hint", lambda text, conv=None: HINT)
    monkeypatch.setattr(workspace_bootstrap, "build_run_context", lambda conv, **k: SimpleNamespace(as_writer=lambda: {}))
    monkeypatch.setattr(workspace_bootstrap, "build_journal", lambda: None)
    monkeypatch.setattr(workspace_bootstrap, "record_external_edits", lambda blocks, ctx: None)
    monkeypatch.setattr(file_changes, "TurnFileChanges", _Changes)
    monkeypatch.setattr(steer, "bind_run", lambda conv_id, push: None)
    monkeypatch.setattr(steer, "end_run", lambda conv_id: None)
    monkeypatch.setattr(live_agent_runs, "set_live_writer", lambda rid, writer: None)
    monkeypatch.setattr(runner, "write_uefn_mcp_config", lambda **k: tmp_path / "mcp.json")
    monkeypatch.setattr(runner, "write_prompt_file", lambda text, conv_id: tmp_path / "prompt.txt")
    monkeypatch.setattr(runner, "launch_env", lambda **k: dict(k["extra"]))
    monkeypatch.setattr(runner, "_agent_host_env", lambda: {})
    monkeypatch.setattr(runner, "_account_env", lambda agent_id, conv_id="": {})
    monkeypatch.setattr(readiness, "launch_with_ready_tools", lambda adapter, **kw: adapter.launch(**kw))
    monkeypatch.setattr(provider_usage_log, "_use_db", lambda: True)
    monkeypatch.setattr(provider_usage_log, "_repo", lambda: _Repo())
    monkeypatch.setattr(store, "get_conversations_dir", lambda *a, **k: chats)
    monkeypatch.setattr(saves, "upsert_in_flight_assistant", lambda conv, msg, *a, **k: rows.append(copy.deepcopy(msg)))
    monkeypatch.setattr(saves, "save_conversation", lambda *a, **k: None)
    monkeypatch.setattr(permission_prompt, "allows_everything", lambda conv_id: False)
    monkeypatch.setattr(state, "close_changeset_run", lambda *a, **k: None)
    monkeypatch.setattr(group_orchestrator, "announce_private_member_talk", lambda *a, **k: None)
    monkeypatch.setattr(generated_images, "turn_attachments", lambda *a, **k: [])

    conv = SimpleNamespace(**_conv(doc))
    pushed: list[dict[str, Any]] = []
    answer = runner.run_coding_agent_message(conv, "do it", model=model, push=pushed.append, run_id="r1", mode=mode)
    message = rows[-1] if rows and "reply" in answer else None

    status, got = rust.request("/__rs/cli/runner_turn", {
        "conv": _conv(doc),
        "request": {"agent": doc["coding_agent"], "text": "do it", "model": model, "run_id": "r1", "mode": mode},
        "setup": {"project_root": str(root), "cfg": CFG, "app_version": frontend.__version__, "system_prompt": SYSTEM, "skill_hint": HINT,
                  "memory_line": MEMORY, "servers": {}, "identity": {}, "data_dir": str(tmp_path / "data"), "home": str(home),
                  "chat_dir": str(chats / "c1")},
        "script": script,
    })
    assert status == 200 and got["ok"] is True, got
    assert _strip(got["pushes"]) == _strip(pushed)
    assert _strip(got["answer"]) == _strip(answer)
    assert _strip(got["message"]) == _strip(message)
    keys = ("upstream_session_id", "rules_app_version", "coding_agent_stats", "token_usage", "terminal_session_id")
    assert _strip({k: got["conv"][k] for k in keys}) == _strip({k: getattr(conv, k) for k in keys})
    seen = fake.seen
    assert (got["launch"] is None) == (seen is None)
    if seen is not None:
        mine = got["launch"]
        for key in ("prompt", "system_prompt", "cwd", "conv_id", "model", "extra_args", "cli_path", "session_id", "run_id", "image_paths", "timeout_s"):
            assert mine[key] == seen[key], key
        assert mine["mode"] == seen.get("mode")
        # PATH is the host's: Python adds the OS's login PATH (macOS), Rust passes its own
        assert {k: mine["env"].get(k) for k in seen["env"] if k != "PATH"} == {k: v for k, v in seen["env"].items() if k != "PATH"}
    if name == "resumed":
        assert seen["session_id"] == "s0" and conv.upstream_session_id == "claude_code:s1" and answer["ok"] is True
    if name == "history_plan":
        assert seen["prompt"].endswith("do it") and "earlier ask" in seen["prompt"] and seen["mode"] == "plan"
    if name == "salvage":
        assert answer["reply"] == "raw tail"
    if name in _SESSION_AFTER:
        assert seen["session_id"] == "s0" and conv.upstream_session_id == _SESSION_AFTER[name]


def test_cases_cover_the_turn() -> None:
    assert len({c[0] for c in CASES}) == len(CASES)
    assert Path(__file__).name.startswith("test_agent_cli")

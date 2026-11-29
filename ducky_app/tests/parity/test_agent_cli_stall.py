"""A quiet coding-agent turn names what it waits on: Rust (`agent/cli/stall.rs`) says what
`coding_agents/stall_notice.py` says, step for step, on the same fake clock.
"""

from __future__ import annotations

import json
from typing import Any

import pytest

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

PENDING = {"type": "tool", "tool": {"name": "mcp__uefn__workspace_read_file", "status": "pending"}}
SCRIPTS: dict[str, dict[str, Any]] = {
    "quiet under the limit": {"ops": [
        {"op": "push", "event": {"type": "text_delta", "text": "hi"}}, {"op": "advance", "s": 59}, {"op": "tick"}]},
    "a pending tool is named": {"ops": [{"op": "push", "event": PENDING}, {"op": "advance", "s": 370}, {"op": "tick"}]},
    "the oldest chip closes first": {"ops": [
        {"op": "push", "event": {"type": "tool", "tool": {"name": "Read", "status": "pending"}}},
        {"op": "push", "event": {"type": "tool", "tool": {"name": "Grep", "status": "pending"}}},
        {"op": "push", "event": {"type": "tool_done", "tool": {"name": "Read", "status": "success"}}},
        {"op": "advance", "s": 90}, {"op": "text"},
        {"op": "push", "event": {"type": "tool_done", "tool": {"name": "Grep"}}}, {"op": "advance", "s": 90}, {"op": "text"},
        {"op": "push", "event": {"type": "tool", "tool": {"status": "pending"}}}, {"op": "advance", "s": 3600}, {"op": "tick"}]},
    "a named wait stays up": {"ops": [
        {"op": "push", "event": {"type": "status", "text": "Compacting the conversation", "waiting": True}},
        {"op": "advance", "s": 20}, {"op": "tick"}, {"op": "advance", "s": 50}, {"op": "text"},
        {"op": "push", "event": {"type": "status", "text": "Conversation compacted. Continuing"}}, {"op": "advance", "s": 20}, {"op": "text"},
        {"op": "push", "event": {"type": "status", "waiting": 1}}, {"op": "advance", "s": 61}, {"op": "tick"}, {"op": "waits"}]},
    "a dead CLI": {"alive": False, "ops": [
        {"op": "push", "event": {"type": "status", "text": "Claude Code initialized"}}, {"op": "advance", "s": 61}, {"op": "text"}]},
    "its own notice keeps the silence": {"ops": [
        {"op": "push", "event": {"type": "thinking", "text": "x"}}, {"op": "advance", "s": 60}, {"op": "tick"},
        {"op": "advance", "s": 10}, {"op": "text"}]},
    "a setup step, then stopped once": {"alive": False, "limits": {"step_after_s": 15, "stuck_after_s": 120}, "ops": [
        {"op": "set_step", "step": "finding Codex"}, {"op": "advance", "s": 14}, {"op": "tick"}, {"op": "advance", "s": 6},
        {"op": "tick"}, {"op": "advance", "s": 100}, {"op": "tick"}, {"op": "tick"}]},
    "a login is never stopped": {"run_id": "", "ops": [
        {"op": "set_step", "step": "checking the Codex login", "can_stop": False}, {"op": "advance", "s": 600}, {"op": "tick"},
        {"op": "set_step", "step": ""}, {"op": "advance", "s": 30}, {"op": "text"}, {"op": "advance", "s": 30}, {"op": "text"}]},
    "no stop hook": {"on_stuck": False, "ops": [
        {"op": "set_step", "step": "building the prompt"}, {"op": "advance", "s": 500}, {"op": "tick"}]},
    "the last event's waits": {"ops": [
        {"op": "advance", "s": 4}, {"op": "push", "event": {"type": "status", "text": "Claude Code initialized"}},
        {"op": "advance", "s": 2}, {"op": "push", "event": {"type": "thinking", "text": "x"}},
        {"op": "push", "event": {"type": "status", "text": "Compacting the conversation", "waiting": "compacting"}},
        {"op": "advance", "s": 58}, {"op": "push", "event": {"type": "tool", "tool": {"name": "Read", "status": "pending"}}},
        {"op": "advance", "s": 20}, {"op": "push", "event": {"type": "tool_done", "tool": {"name": "Read"}}},
        {"op": "push", "event": {"type": "agent_stopped", "reason": "done"}}]},
    "a slow start, model and tool told apart": {"ops": [
        {"op": "set_step", "step": "checking the Codex login"}, {"op": "advance", "s": 40}, {"op": "set_step", "step": ""},
        {"op": "waits"}, {"op": "push", "event": {"type": "text_delta", "text": "hi"}}, {"op": "advance", "s": 50},
        {"op": "push", "event": {"type": "tool", "tool": {"name": "Read", "status": "pending"}}}, {"op": "waits"},
        {"op": "advance", "s": 90}, {"op": "push", "event": {"type": "tool_done", "tool": {"name": "Read"}}}, {"op": "waits"}]},
}
LIMITS = {"label": "Claude Code", "after_s": 60, "every_s": 10}


def _python(script: dict[str, Any]) -> dict[str, Any]:
    from backend.agent.coding_agents.stall_notice import StallNotice

    now = [1000.0]
    seen: list[dict[str, Any]] = []
    stuck: list[str] = []
    alive = script.get("alive", True)
    notice = StallNotice("conv-1", script.get("run_id", "run-1"), clock=lambda: now[0], is_alive=lambda: alive,
                         on_stuck=stuck.append if script.get("on_stuck", True) else None, **{**LIMITS, **script.get("limits", {})})
    push = notice.wrap(seen.append)
    out: list[Any] = []
    for op in script["ops"]:
        kind = op["op"]
        if kind == "push":
            push(dict(op["event"]))
        elif kind == "advance":
            now[0] += op["s"]
        elif kind == "tick":
            out.append(notice.tick())
        elif kind == "text":
            out.append(notice.text())
        elif kind == "waits":
            out.append(notice.waits())
        elif kind == "set_step":
            notice.set_step(op["step"], can_stop=op.get("can_stop", True))
    return json.loads(json.dumps({"out": out, "seen": seen, "stuck": stuck}))


@pytest.mark.parametrize("name", list(SCRIPTS))
def test_a_quiet_turn_reads_the_same(rust, name) -> None:  # noqa: F811
    script = SCRIPTS[name]
    want = _python(script)
    body = {"limits": {**LIMITS, **script.get("limits", {})}, "run_id": script.get("run_id", "run-1"), "conv_id": "conv-1",
            "alive": script.get("alive", True), "on_stuck": script.get("on_stuck", True), "ops": script["ops"]}
    status, got = rust.request("/__rs/cli/stall", body)
    assert status == 200 and got.pop("ok") is True, got
    assert got == want

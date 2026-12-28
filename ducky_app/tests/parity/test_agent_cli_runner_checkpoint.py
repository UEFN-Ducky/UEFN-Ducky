"""A coding-agent reply as it streams and ends: Rust (`cli/runner/checkpoint.rs`) rebuilds the
blocks, the checkpoint rows and the final row with its events as `coding_agents/runner.py`.
"""

from __future__ import annotations

import copy
import time
from types import SimpleNamespace
from typing import Any

import frontend.ui_web.panel_api  # noqa: F401 — before a stand-in is in chats.saves: the panel would keep it

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

TS = 1_800_000_123.5
MODES = {"requested": "agent", "effective": "plan"}

EVENTS = [
    {"type": "thinking", "text": "hm"}, {"type": "thinking", "text": " ok"}, {"type": "thinking", "text": "", "duration_ms": 6200},
    {"type": "text_delta", "text": "Hel"}, {"type": "text", "text": "lo"},
    {"type": "thinking", "text": "again", "durationMs": 1400},
    {"type": "tool", "tool": {"id": "t1", "name": "read", "arguments": {"path": "a"}}},
    {"type": "tool", "tool": {"name": "grep", "arguments": "bad"}},
    {"type": "tool", "tool": "not a dict"},
    {"type": "user_steered", "text": "also this"},
    {"type": "tool_done", "tool": {"id": "t1", "status": "done", "result": "body", "durationMs": 12.7, "hint": "h", "fileEdit": {"path": "a"}}},
    {"type": "tool_done", "tool": {"name": "grep", "result": 5}, "success": False},
    {"type": "tool_done", "tool": {"id": "ghost", "fileEdits": [{"path": "b"}]}},
    {"type": "tool_done", "tool": {}},
    {"type": "text_delta", "text": "after"},
    {"type": "user_steered", "text": ""}, {"type": "status", "text": "x"}, "not an event",
    # A quick helper starts and ends; text in between; one without its call.
    {"type": "helper", "helper": {"id": "h1", "state": "working", "steps": 0},
     "tool": {"id": "c1", "name": "Agent", "arguments": {"description": "Look"}, "status": "pending"}},
    {"type": "text_delta", "text": "waiting"},
    {"type": "helper", "helper": {"id": "h1", "state": "done", "answer": "found"},
     "tool": {"id": "c1", "name": "Agent", "status": "success", "result": "found", "durationMs": 3100.4}},
    {"type": "helper", "helper": {"id": "h2", "state": "stopped"}, "tool": {"id": "c2", "arguments": "bad", "status": "cancelled", "result": None}},
    {"type": "helper", "helper": "not a dict", "tool": {}}, {"type": "helper", "helper": {"id": "h3"}},
]

BLOCKS = [{"type": "text", "text": "hi"}, {"type": "tool_call", "id": "t1", "status": "pending"}, {"type": "tool_call", "id": "t2", "status": "running"},
          {"type": "tool_call", "id": "t3", "status": "success", "result": {"ok": True}}]

CHECKPOINTS = [
    {"agent": "codex", "run_id": "r1", "blocks": [], "reply": "", "error": ""},
    {"agent": "claude_code", "run_id": "r2", "blocks": BLOCKS, "reply": "  partial \n", "error": "boom"},
]

FINALS = [
    {"reply": " Done. ", "ok": True, "streamed": True, "blocks": BLOCKS, "terminal_session_id": "term1"},
    {"reply": "x" * 170 + "é", "ok": True, "streamed": False},
    {"reply": "", "ok": False, "error": "", "status": "error"},
    {"reply": "", "ok": False, "error": "Login needed", "status": "needs_login", "blocks": BLOCKS[:1]},
    {"reply": "half", "ok": False, "error": "", "status": "cancelled", "pictures": [{"kind": "image", "path": "attachments/p.png"}]},
    {"reply": "half", "ok": False, "error": "weird", "status": "odd", "streamed": True},
]


def test_checkpoint_matches(rust, monkeypatch) -> None:  # noqa: F811
    from backend.agent.coding_agents import runner
    from frontend.ui_web import generated_images, group_orchestrator
    from frontend.ui_web.agent_turns import state
    from frontend.ui_web.chats import saves

    rows: list[dict[str, Any]] = []
    monkeypatch.setattr(time, "time", lambda: TS)
    monkeypatch.setattr(saves, "upsert_in_flight_assistant", lambda conv, msg, run_id="", project_root=None: rows.append(copy.deepcopy(msg)))
    monkeypatch.setattr(saves, "save_conversation", lambda conv, wait=False: None)
    monkeypatch.setattr(state, "close_changeset_run", lambda run_id, reason: rows.append({"closed": reason}))
    monkeypatch.setattr(group_orchestrator, "announce_private_member_talk", lambda conv_id, push=None: None)

    # The live blocks, and which events save them.
    cp = runner._TurnCheckpoint(SimpleNamespace(id="c1"), "codex", "r1")
    marks: list[str] = []
    cp.flush = lambda **_: marks.append("now")  # type: ignore[method-assign]
    cp._flush_soon = lambda: marks.append("soon")  # type: ignore[method-assign]
    steps = []
    for ev in EVENTS:
        marks.clear()
        cp._ingest(ev if isinstance(ev, dict) else {})
        steps.append({"save": marks[0] if marks else None, "blocks": copy.deepcopy(cp.blocks)})

    checkpoints = []
    for c in CHECKPOINTS:
        rows.clear()
        runner.checkpoint_coding_turn(SimpleNamespace(id="c1"), agent_id=c["agent"], run_id=c["run_id"], blocks=c["blocks"], reply=c["reply"],
                                      error=c["error"], requested_mode=MODES["requested"], effective_mode=MODES["effective"])
        checkpoints.append(rows[0])

    finals = []
    for c in FINALS:
        rows.clear()
        pushed: list[dict[str, Any]] = []
        monkeypatch.setattr(generated_images, "turn_attachments", lambda conv_id, since, c=c: c.get("pictures") or [])
        answer = runner._emit_assistant(
            SimpleNamespace(id="c1", terminal_session_id=""), agent_id="codex", reply=c["reply"], push=pushed.append, run_id="r9", ok=c["ok"],
            error=c.get("error", ""), terminal_session_id=c.get("terminal_session_id", ""), status=c.get("status", "done"), streamed=c.get("streamed", False),
            blocks=c.get("blocks"), requested_mode=MODES["requested"], effective_mode=MODES["effective"], images_since=1.0 if c.get("pictures") else 0.0,
        )
        finals.append({"message": rows[0], "events": pushed, "answer": answer, "stop_reason": rows[1]["closed"]})

    status, got = rust.request("/__rs/cli/runner_checkpoint", {
        "run_id": "r1", "events": EVENTS,
        "checkpoints": [{**c, "modes": MODES, "ts": TS} for c in CHECKPOINTS],
        "finals": [{"status": "done", **c, "conv_id": "c1", "agent": "codex", "run_id": "r9", "modes": MODES, "ts": TS} for c in FINALS],
    })
    assert status == 200 and got["ok"] is True, got
    for i, (mine, theirs) in enumerate(zip(got["steps"], steps, strict=True)):
        assert mine == theirs, i
    assert got["checkpoints"] == checkpoints
    for i, (mine, theirs) in enumerate(zip(got["finals"], finals, strict=True)):
        assert mine == theirs, i
    # Every kind of save and end came up.
    assert {s["save"] for s in steps} == {None, "now", "soon"}
    assert [f["stop_reason"] for f in finals] == ["done", "done", "error", "needs_login", "cancelled", "error"]

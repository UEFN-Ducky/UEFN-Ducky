"""What every coding-agent CLI turn shares: Rust (`agent/cli/shared.rs`) answers as
`cli_shared.py`, `core_tools.py` and `readiness.py` do — exit codes and details, the tool
result trim, the turn's result, the always-load tools, and the wait for the tool server.
"""

from __future__ import annotations

import dataclasses
import json
import threading
from types import SimpleNamespace
from typing import Any

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

EXIT_CODES = [0, 1, 255, 256, -1, 3221225477, 2**40 + 5]
DETAILS = [
    {"proc": {"returncode": 1, "stderr_tail": ""}, "label": "Codex"},
    {"proc": {"returncode": 3221225477, "stderr_tail": "one\n\n  two  \nC:\\Users\\kim\\a.txt gone\n/home/kim/x and /Users/Kim/y\n"}, "label": "Claude Code"},
    {"proc": {"returncode": 2, "stderr_tail": "d:/users/Ann Lee/p é"}, "label": "Cursor"},
]
TRUNCATE = [
    {"text": "  short  ", "max": 4000},
    {"text": "x" * 5000, "max": 4000},
    {"text": "é✓" * 3000, "max": 100},
    {"text": '{"ok":true,"images":[' + ",".join('{"t":%d}' % i for i in range(900)) + "]}", "max": 4000},
    {"text": "{" + "y" * 33000 + "}", "max": 4000},
    {"text": "", "max": 10},
]
BASE = {"reply": "", "streamed": False, "blocks": [], "session_id": "", "new_session": "n1", "usage": {}, "label": "Codex",
        "timeout_s": 600.9, "error_text": "", "stale": []}
FINALIZE = [
    {**BASE, "proc": {"returncode": 0, "cancelled": True}, "reply": "part", "streamed": True},
    {**BASE, "proc": {"returncode": 0, "timed_out": True}},
    {**BASE, "proc": {"returncode": 1, "stderr_tail": "Please run codex login\n", "raw_tail": "{raw}"}},
    {**BASE, "proc": {"returncode": 0}, "error_text": "OAuth token expired"},
    {**BASE, "proc": {"returncode": 1}, "session_id": "old", "new_session": "old", "error_text": "No conversation found with id", "stale": ["no conversation found"]},
    {**BASE, "proc": {"returncode": 1}, "reply": "still answered", "usage": {"input_tokens": 3}},
    {**BASE, "proc": {"returncode": 0}, "reply": "done", "blocks": [{"type": "text", "text": "done"}], "usage": {"output_tokens": 2}},
]
TOOLS = [
    {"name": "workspace_read_file"},
    {"name": "ducky_rename_self", "_meta": {"other": 1}},
    {"name": "view_image", "_meta": {"anthropic/alwaysLoad": True}},
    {"name": "web_search"},
]
READY = [
    {"enabled": False, "start": "ok", "answers_at": 0},
    {"start": "ok", "answers_at": 8, "session_id": "existing-thread"},
    {"start": "ok", "answers_at": None, "session_id": "existing"},
    {"start": "ok", "answers_at": None, "in_host": True, "session_id": "s"},
    {"start": "error", "answers_at": None, "in_host": True},
    {"start": "refused", "answers_at": 0},
    {"start": "error", "answers_at": 0},
    {"start": "ok", "answers_at": 0, "cancel": "before"},
    {"start": "ok", "answers_at": 0, "cancel": "during"},
]
SCALE = 20.0  # Python waits 20 s on a fake clock; Rust waits 1 s for real


def _proc(row: dict[str, Any]):
    from backend.agent.coding_agents.proc_exec import ProcResult

    return ProcResult(returncode=row.get("returncode", 0), timed_out=row.get("timed_out", False), cancelled=row.get("cancelled", False),
                      stderr_tail=row.get("stderr_tail", ""), raw_tail=row.get("raw_tail", ""))


def _result(result) -> dict[str, Any]:
    return json.loads(json.dumps(dataclasses.asdict(result)))


def _ready(monkeypatch, case: dict[str, Any]) -> dict[str, Any]:
    from backend.agent.coding_agents import readiness
    from backend.agent.coding_agents.base import CodingAgentLaunchResult
    from backend.bridge import shared_mcp

    now = [0.0]
    cancel = threading.Event() if case.get("cancel") else None
    if case.get("cancel") == "before":
        cancel.set()
    if case.get("in_host"):
        monkeypatch.setenv(shared_mcp.SLOT_ENV, "0")
    else:
        monkeypatch.delenv(shared_mcp.SLOT_ENV, raising=False)
    monkeypatch.setattr(shared_mcp, "enabled", lambda settings=None: case.get("enabled", True))
    monkeypatch.setattr(readiness.time, "monotonic", lambda: now[0])
    monkeypatch.setattr(readiness.time, "sleep", lambda seconds: now.__setitem__(0, now[0] + seconds))

    def start():
        if case["start"] == "error":
            raise OSError("boom")
        return {"ok": case["start"] == "ok"}

    def answers(timeout_s):
        if case.get("cancel") == "during":
            cancel.set()
        if case["answers_at"] is not None and now[0] >= case["answers_at"]:
            return True
        now[0] += min(timeout_s, 0.05 * SCALE)
        return False

    monkeypatch.setattr(shared_mcp, "start_daemon_from_app", start)
    monkeypatch.setattr(shared_mcp, "_daemon_answers", answers)
    launched = []

    def launch(**kwargs):
        launched.append(True)
        return CodingAgentLaunchResult(ok=True, status="launched", upstream_session_id=kwargs.get("session_id", ""))

    result = readiness.launch_with_ready_tools(SimpleNamespace(launch=launch), session_id=case.get("session_id", ""), cancel=cancel)
    return {"launched": bool(launched), "result": _result(result)}


def test_cli_turn_helpers_answer_the_same(rust, monkeypatch) -> None:  # noqa: F811
    from backend.agent.coding_agents import cli_shared, core_tools

    want_finalize = [
        _result(cli_shared.finalize_cli_turn(
            proc=_proc(f["proc"]), reply=f["reply"], streamed=f["streamed"], blocks=f["blocks"], session_id=f["session_id"],
            new_session=f["new_session"], usage=f["usage"], agent_label=f["label"], timeout_s=f["timeout_s"],
            error_text=f["error_text"], stale_session_markers=tuple(f["stale"])))
        for f in FINALIZE
    ]
    tools = {row["name"]: SimpleNamespace(meta=dict(row["_meta"]) if "_meta" in row else None) for row in TOOLS}
    marked = core_tools.mark_always_load(SimpleNamespace(_tool_manager=SimpleNamespace(_tools=tools)))
    want_ready = [_ready(monkeypatch, case) for case in READY]

    rust_ready = [{**case, "answers_at_s": None if case["answers_at"] is None else case["answers_at"] / SCALE, "deadline_s": 20.0 / SCALE} for case in READY]
    status, got = rust.request("/__rs/cli/shared", {"exit_codes": EXIT_CODES, "details": DETAILS, "truncate": TRUNCATE,
                                                    "finalize": FINALIZE, "tools": TOOLS, "ready": rust_ready})
    assert status == 200 and got.pop("ok") is True, got
    assert got["exit_codes"] == [cli_shared.exit_code_text(code) for code in EXIT_CODES]
    assert got["details"] == [cli_shared.exit_detail(_proc(d["proc"]), d["label"]) for d in DETAILS]
    assert got["truncate"] == [cli_shared.truncate_tool_result(t["text"], t["max"]) for t in TRUNCATE]
    assert got["finalize"] == want_finalize
    assert got["core_tools"] == list(core_tools.CORE_TOOLS)
    assert got["marked"] == marked
    for row in got["tools"]:
        assert row.get("_meta") == tools[row["name"]].meta, row
    for case, mine, want in zip(READY, got["ready"], want_ready):
        assert mine == want, case

"""A CLI run's usage: Rust (`cli/runner/usage.rs`) books it as `record_coding_agent_usage`
does (ledger row, token log, stats, cursors, the panel event), on made-up runs.
"""

from __future__ import annotations

import copy
import time
from types import SimpleNamespace
from typing import Any

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

NOW = 1_800_000_000.25
CONV = {"id": "c1", "title": "Lead chat", "ducky_name": "", "coding_agent": "Claude_Code", "messages": [{"role": "user", "content": "hi"}],
        "token_usage": None, "coding_agent_stats": None}


def _claude(cost: Any, session: str, **extra: Any) -> dict[str, Any]:
    return {"usage": {"input_tokens": 100, "output_tokens": 20, "cache_read_tokens": 50, "cost_usd": cost, **extra}, "upstream_session_id": session}


def _thread(thread: str, inp: int, cached: int, out: int) -> dict[str, Any]:
    return {"usage": {"cumulative_thread": thread, "input_tokens": inp, "cache_read_tokens": cached, "output_tokens": out, "model": "gpt-x"}, "upstream_session_id": thread}


RUNS = [
    {"agent": "claude_code", "model": "opus", "result": None},
    {"agent": "claude_code", "model": "opus", "result": _claude(0.5, "s1", context_tokens=9000, num_turns=3, context_limit=200000, cache_expires_at=99.5)},
    {"agent": "claude_code", "model": "opus", "result": _claude(0.75, "s1")},
    {"agent": "claude_code", "model": "opus", "result": _claude(0.6, "s1")},
    {"agent": "claude_code", "model": "", "result": _claude(0.1, " s2 ", model="sonnet")},
    {"agent": "codex", "model": "default", "result": _thread("t1", 1000, 200, 50)},
    {"agent": "codex", "model": "default", "result": _thread("t1", 1500, 300, 80)},
    {"agent": "codex", "model": "default", "result": _thread("t1", 1500, 300, 80)},
    {"agent": "codex", "model": "default", "result": _thread("t2", 10, 0, 5)},
    {"agent": "cursor", "model": "auto", "result": {"usage": {"output_tokens": 7, "cost_usd": "1", "cache_write_tokens": 3}}},
    {"agent": "cursor", "model": "auto", "result": {"usage": "not a dict"}},
]


class _Repo:
    def __init__(self) -> None:
        self.rows: list[dict[str, Any]] = []

    def insert(self, entry: dict[str, Any], retention_s: float | None = None) -> None:
        self.rows.append(entry)


def test_usage_booking_matches(rust, monkeypatch) -> None:  # noqa: F811
    from backend.agent.coding_agents import runner
    from frontend.ui_web import provider_usage_log as log

    repo = _Repo()
    monkeypatch.setattr(log, "_use_db", lambda: True)
    monkeypatch.setattr(log, "_repo", lambda: repo)
    monkeypatch.setattr(time, "time", lambda: NOW)

    conv = SimpleNamespace(**copy.deepcopy(CONV))
    want = []
    for run in RUNS:
        events: list[dict[str, Any]] = []
        repo.rows.clear()
        result = None if run["result"] is None else SimpleNamespace(**run["result"])
        runner.record_coding_agent_usage(conv, run["agent"], run["model"], result, events.append)
        want.append({"ledger": repo.rows[0] if repo.rows else None, "event": events[0] if events else None, "conv": copy.deepcopy(vars(conv))})

    runs = [{**run, "result": run["result"] or None} for run in RUNS]
    runs[0]["conv"] = CONV
    status, got = rust.request("/__rs/cli/runner_usage", {"now": NOW, "runs": runs})
    assert status == 200 and got["ok"] is True, got
    for i, (mine, theirs) in enumerate(zip(got["runs"], want, strict=True)):
        assert mine == theirs, i
    # The runs reach the cursors: a session total booked by its delta, a thread restarted.
    assert want[2]["ledger"]["cost_usd"] == 0.25 and want[3]["ledger"]["cost_usd"] == 0.6
    assert want[6]["ledger"]["input_tokens"] == 500 and want[7]["ledger"] is None and want[8]["ledger"]["input_tokens"] == 10

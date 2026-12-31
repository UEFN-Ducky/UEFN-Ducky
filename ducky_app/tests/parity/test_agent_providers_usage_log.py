"""The token ledger: Rust (`providers/usage_log.rs`) makes the rows `provider_usage_log.py`
logs and answers its usage pages the same, on made-up calls and chats.
"""

from __future__ import annotations

import time
from types import SimpleNamespace
from typing import Any

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

DAY = 86400.0

CALLS = [
    {"provider": " Anthropic ", "model": " fake-a ", "input_tokens": 120, "output_tokens": 30, "conv_id": "c1", "agent": " Claude_Code ", "ducky_label": " Builder ", "ts": 1000.5},
    {"provider": "openai", "input_tokens": -5, "output_tokens": 0, "cache_read_tokens": 7, "cost_usd": 0.25, "ts": 2000},
    {"provider": "openai", "model": "fake-b", "input_tokens": 0, "output_tokens": 0},
    {"provider": "", "input_tokens": 10},
    {"provider": "gemini", "input_tokens": 3.9, "output_tokens": None, "cache_write_tokens": 2, "cost_usd": "1.5", "ts": 3000},
]

GATEWAY = [
    {"provider": "anthropic", "model": "fake-a", "usage": {"input_tokens": 50, "output_tokens": 5}},
    {"provider": "openai", "model": "fake-b", "usage": {}, "estimate_chars": 4003, "cost_usd": 0.5},
    {"provider": "openai", "model": "fake-b", "usage": None, "estimate_chars": 2},
    {"provider": "openai", "model": "", "usage": {}, "context": {"agent": "codex", "conv_id": "c9", "ducky_label": "Ctx"}},
    {"provider": "openai", "model": "", "usage": {"cache_read_tokens": 4}, "given": {"agent": "mine"}, "context": {"agent": "codex", "conv_id": "c9", "ducky_label": "Ctx"}},
]

CHATS = [
    {"id": "c1", "title": "Builder chat", "ducky_name": "Builder", "coding_agent": "Claude_Code", "profile_id": "p1", "updated": 50.0},
    {"id": "c2", "title": "", "ducky_name": "builder", "coding_agent": "codex", "profile_id": "", "updated": 70.0},
    {"id": "c3", "title": "Team", "ducky_name": "Lead", "profile_id": "p2", "group_members": [{"profile_id": "p1"}, "x"], "updated": 10.0},
    {"id": "", "title": "no id"},
]

CONTRIBUTIONS = [
    {"id": "anthropic", "plugin_id": "Anthropic-Plugin"},
    {"id": "claude-code", "plugin_id": "anthropic-plugin"},
    {"id": "openai", "plugin_id": "openai-plugin"},
    {"id": "codex", "plugin_id": "openai-plugin"},
    "not a row",
]

REPORTS = [{"provider": "", "days": 7}, {"provider": "Anthropic", "days": 0}, {"provider": "openai", "days": 30}, {"provider": "codex", "days": 2}, {"provider": "nobody", "days": -4}]
DUCKIES = [
    {"name": "Builder", "profile_id": "p1", "days": 7},
    {"name": " builder ", "profile_id": "", "days": 30},
    {"name": "", "profile_id": "p2", "days": 7},
    {"name": "Ghost", "profile_id": "", "days": 7},
    {"name": "", "profile_id": "", "days": 1},
]

# What one ducky's report says of _rows: its chats, or its name on a call, or a group it is in.
_C1 = {"conv_id": "c1", "title": "Builder chat", "updated": 50.0}
_C2 = {"conv_id": "c2", "title": "builder", "updated": 70.0}
_C3 = {"conv_id": "c3", "title": "Team", "updated": 10.0}
DUCKY_REPORTS = [
    {"call_count": 4, "total_input": 557, "total_output": 980, "total_cache_read": 233, "total_cache_write": 4, "cost_usd": 0.75, "chats": [_C1, _C3]},
    {"call_count": 3, "total_input": 507, "total_output": 930, "total_cache_read": 33, "total_cache_write": 4, "cost_usd": 0.75, "chats": [_C2, _C1]},
    {"call_count": 1, "total_input": 50, "total_output": 50, "total_cache_read": 200, "total_cache_write": 0, "cost_usd": None, "chats": [_C3]},
    {"call_count": 0, "total_input": 0, "total_output": 0, "total_cache_read": 0, "total_cache_write": 0, "cost_usd": None, "chats": []},
    {"call_count": 0, "total_input": 0, "total_output": 0, "total_cache_read": 0, "total_cache_write": 0, "cost_usd": None, "chats": []},
]


def _rows(now: float) -> list[dict[str, Any]]:
    """Calls over the last month; no model has a price, so only reported costs count."""
    return [
        {"ts": now - 60, "provider": "anthropic", "model": "fake-a", "input_tokens": 100, "output_tokens": 20, "cache_read_tokens": 33, "cache_write_tokens": 0, "conv_id": "c1", "agent": "", "ducky_label": "", "cost_usd": 0.5},
        {"ts": now - DAY - 5, "provider": "claude_code", "model": "", "input_tokens": 400, "output_tokens": 10, "cache_read_tokens": 0, "cache_write_tokens": 4, "conv_id": "c2", "agent": "claude_code", "ducky_label": "Builder"},
        {"ts": now - 3 * DAY, "provider": "openai", "model": "fake-b", "input_tokens": 7, "output_tokens": 900, "cache_read_tokens": 0, "cache_write_tokens": 0, "conv_id": "", "agent": "", "ducky_label": "builder", "cost_usd": 0.25},
        {"ts": now - 3 * DAY - 9, "provider": "codex", "model": "fake-c", "input_tokens": 50, "output_tokens": 50, "cache_read_tokens": 200, "cache_write_tokens": 0, "conv_id": "c3", "agent": "", "ducky_label": ""},
        {"ts": now - 10 * DAY, "provider": "openai", "model": "fake-b", "input_tokens": 5, "output_tokens": 5, "cache_read_tokens": 0, "cache_write_tokens": 0, "conv_id": "c404abcdef99", "agent": "", "ducky_label": "", "cost_usd": 1.25},
        {"ts": now - 40 * DAY, "provider": "openai", "model": "old", "input_tokens": 9, "output_tokens": 9, "cache_read_tokens": 0, "cache_write_tokens": 0, "conv_id": "c1", "agent": "", "ducky_label": ""},
    ]


class _Repo:
    def __init__(self, rows: list[dict[str, Any]]) -> None:
        self.rows, self.inserted = rows, []

    def insert(self, entry: dict[str, Any], retention_s: float | None = None) -> None:
        assert retention_s == 7 * DAY
        self.inserted.append(entry)

    def since(self, ts: float) -> list[dict[str, Any]]:
        return [dict(r) for r in self.rows if r["ts"] >= ts]


def _no_ts(row: dict[str, Any] | None) -> dict[str, Any] | None:
    return None if row is None else {k: v for k, v in row.items() if k != "ts"}


def test_ledger_rows_and_reports_match(rust, monkeypatch) -> None:  # noqa: F811
    from backend.agent import model_pricing
    from backend.uefn_plugins.plugin_host import ui_registry
    from frontend.ui_web import provider_usage_log as log
    from frontend.ui_web.chats import conversations

    now = time.time()
    repo = _Repo(_rows(now))
    monkeypatch.setattr(log, "_use_db", lambda: True)
    monkeypatch.setattr(log, "_repo", lambda: repo)
    monkeypatch.setattr(model_pricing, "get_model_info", lambda *a, **k: None)
    monkeypatch.setattr(ui_registry, "get_contributions", lambda: {"llm_providers": CONTRIBUTIONS[:1] + CONTRIBUTIONS[2:3], "llm_coding_agents": CONTRIBUTIONS[1:2] + CONTRIBUTIONS[3:]})
    monkeypatch.setattr(conversations, "list_all_conversation_metadata", lambda: [SimpleNamespace(**c) for c in CHATS])

    entries = []
    for call in CALLS:
        repo.inserted.clear()
        log.log_call(**call)
        entries.append(repo.inserted[0] if repo.inserted else None)
    gateway = []
    for g in GATEWAY:
        repo.inserted.clear()
        given = g.get("given") or {}
        ctx = g.get("context") or {}
        tokens = log.bind_usage_context(**ctx)
        try:
            log.log_gateway_usage(provider=g["provider"], model=g["model"], usage=g["usage"], estimate_chars=g.get("estimate_chars", 0), cost_usd=g.get("cost_usd"), **given)
        finally:
            log.reset_usage_context(tokens)
        gateway.append(_no_ts(repo.inserted[0] if repo.inserted else None))
    reports = [log.usage_report(r["provider"], r["days"]) for r in REPORTS]

    status, got = rust.request(
        "/__rs/providers/usage_log",
        {"now": now, "calls": CALLS, "gateway": GATEWAY, "rows": _rows(now), "chats": CHATS, "contributions": CONTRIBUTIONS, "reports": REPORTS, "duckies": DUCKIES},
    )
    assert status == 200 and got["ok"] is True, got
    assert got["entries"] == entries
    assert [_no_ts(row) for row in got["gateway"]] == gateway
    for mine, theirs in zip(got["reports"], reports, strict=True):
        assert mine == theirs
    for mine, asked, totals in zip(got["duckies"], DUCKIES, DUCKY_REPORTS, strict=True):
        assert mine == {
            "ducky_name": asked["name"].strip(), "profile_id": asked["profile_id"], "days": asked["days"],
            "chat_count": len(totals["chats"]), "total_tokens": totals["total_input"] + totals["total_output"], **totals}
    # The reports saw calls, costs and cache reads, not only empty days.
    assert reports[0]["call_count"] == 4 and reports[0]["cost_usd"] == 0.75 and reports[0]["cache_hit_rate"] > 0
    assert reports[1]["call_count"] == 2

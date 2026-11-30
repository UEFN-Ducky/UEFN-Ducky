"""A chat's token log: both backends clean a stored log, add calls, report the totals and
cache hit rates, and push the same `usage` event."""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from frontend.ui_web import token_usage
from frontend.ui_web.agent_turns import run

_STORED = [
    None,
    "junk",
    {"total_input": "12", "total_output": -3, "calls": [{"ts": "1.5", "step": 2.9, "input_tokens": 8, "provider": 5, "cost_usd": True},
                                                          "bad", {"model": "m", "cost_usd": "0.1", "cache_read_tokens": 3}]},
    {"total_input": 0, "total_output": 0, "total_cache_read": 7, "calls": [{"input_tokens": 1} for _ in range(502)]},
]
_CALLS = [
    [],
    [{"input_tokens": 0, "output_tokens": 0}],
    [{"input_tokens": 1000, "output_tokens": 50, "cache_read_tokens": 125, "step": 1, "provider": "anthropic", "model": "opus", "cost_usd": 0.25},
     {"input_tokens": 800, "output_tokens": -5, "cache_read_tokens": 333, "cache_write_tokens": 9, "step": -2}],
    [{"input_tokens": 3, "cache_read_tokens": 1}],
]
_MESSAGES = [{"role": "assistant", "usage": {"input_tokens": 40, "output_tokens": "2"}}, {"usage": "x"}, {}]


@pytest.mark.parametrize("calls", _CALLS)
@pytest.mark.parametrize("stored", _STORED)
def test_usage_log_matches(rust_store, monkeypatch, stored, calls) -> None:
    monkeypatch.setattr(token_usage.time, "time", lambda: 1700000000.25)
    status, ours = rust_store.request("/__rs/agent/turn/usage", {
        "stored": stored, "calls": calls, "ts": 1700000000.25, "messages": _MESSAGES, "conv_id": "c1",
        "push": [11, 22, 3, {"cache_read_tokens": 4, "cache_write_tokens": None}],
    })
    assert status == 200, ours
    conv = SimpleNamespace(id="c1", token_usage=stored, messages=_MESSAGES)
    for call in calls:
        # Python's caller always names output_tokens; Rust reads a missing one as 0.
        token_usage.record_api_call(conv, **{"output_tokens": 0, **call})
    pushed: list[dict] = []
    run._push_token_usage(conv, pushed.append, call_input=11, call_output=22, step=3, usage={"cache_read_tokens": 4, "cache_write_tokens": None})
    assert ours == {
        "normalized": token_usage.normalize_token_usage(stored),
        "log": token_usage.normalize_token_usage(conv.token_usage),
        "report": token_usage.token_usage_report(conv),
        "event": pushed[0],
    }

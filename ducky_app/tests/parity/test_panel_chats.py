"""``panel_chats/{file_range,context_limit,live_runs}.rs`` against ``file_range.py``,
``context_limit.py`` and ``live_agent_runs.py``, through ``/__rs/panel_chats/{function}``
(one shared ducky.db for the kv rows). Skips until the backend serves that route."""

from __future__ import annotations

from pathlib import Path
from types import SimpleNamespace

import pytest

from frontend.ui_web import context_limit, live_agent_runs
from frontend.ui_web.file_range import _plan_file_range


def _rust(rust_store, function: str, body: dict):
    status, reply = rust_store.request(f"/__rs/panel_chats/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/panel_chats yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


RANGES = [None, "", "bytes=0-9", "bytes=-10", "bytes=-500", "bytes=50-", "bytes=5-1000", "bytes= 1_0 - 2_0 , 3-4",
          "bytes=-0", "bytes=100-", "bytes=9-5", "bytes=5--5", "items=0-1", "bytes=5", "bytes=-", "bytes=a-1",
          "bytes=1-b", "bytes=+3-", "bytes=0-", "bytes=0-9437183", "bytes=-9437184"]


@pytest.mark.parametrize("size", [0, 1, 100, 10 * 1024 * 1024])
def test_file_ranges_plan_alike(rust_store, tmp_path: Path, size: int) -> None:
    f = tmp_path / "clip.mp4"
    with f.open("wb") as fh:
        fh.truncate(size)
    for header in RANGES:
        ours = _rust(rust_store, "plan_file_range", {"size": size, "range": header})
        assert ours == list(_plan_file_range(f, header)), (size, header)


def test_tokens_and_step_lines_read_alike(rust_store) -> None:
    for value in ["200k", "1.5m", "200,000", " 77K ", "", "abc", "1.2.3", "5 kb", "12", "1.", ".5", "3 M"]:
        assert _rust(rust_store, "parse_tokens", {"value": value}) == context_limit.parse_tokens(value), value
    steps = [None, "", "context:2m", "Context: 200kb", "  - **Context: 150k** tokens", "No context here",
             {"content": "Port it", "body_markdown": "Why\n> **Context: 150k** tokens"},
             {"content": "Context: 1,500", "body_markdown": None}, {"content": None}]
    for step in steps:
        assert _rust(rust_store, "step_limit", {"step": step}) == context_limit.step_limit(step), step


def test_the_limit_resolves_alike(rust_store, monkeypatch) -> None:
    from frontend import settings
    from frontend.ui_web import context_tokens

    cases = [
        ({"context_limit_tokens": 90_000, "model": "m"}, "Context: 10k", 0, 0),
        ({"context_limit_tokens": 90_000, "model": "m"}, None, 0, 0),
        ({}, None, 50_000, 0),
        ({"model": "m"}, None, 0, 200_000),
        ({"model": "m", "coding_agent": "claude_code"}, None, 0, 1_000_000),
        ({"coding_agent_stats": {"context_limit": 1_000_000}}, None, 0, 0),
        ({}, None, 0, 0),
    ]
    for conv, step, setting, window in cases:
        monkeypatch.setattr(settings.PanelSettings, "load", staticmethod(lambda s=setting: SimpleNamespace(context_limit_tokens=s)))
        monkeypatch.setattr(context_tokens, "context_limit_for_model", lambda *_a, w=window: w)
        monkeypatch.setattr(context_tokens, "_coding_agent_context_limit", lambda *_a, w=window: w)
        theirs = context_limit.resolve_limit(SimpleNamespace(**conv), step)
        ours = _rust(rust_store, "resolve_limit", {"conv": conv, "step": step, "settings_limit": setting, "model_window": window})
        assert ours == theirs, conv
    for limit in [0, 77_000, 600_000, 2_000_000]:
        assert _rust(rust_store, "handoff_prompt", {"limit": limit}) == context_limit.handoff_prompt(limit)


def test_the_fresh_session_base_and_request_are_shared(rust_store, monkeypatch) -> None:
    from frontend.ui_web.chats import conversations

    monkeypatch.setattr(conversations, "load_conversation", lambda *_a, **_k: SimpleNamespace(is_group=False))

    def theirs(used: int, limit: int):
        monkeypatch.setattr(context_limit, "used_tokens", lambda _c: used)
        monkeypatch.setattr(context_limit, "resolve_limit", lambda _c, _s=None: limit)
        out = context_limit.over_limit("c1")
        return list(out) if out else None

    def ours(used: int, limit: int):
        return _rust(rust_store, "over_limit", {"conv_id": "c1", "used": used, "limit": limit})

    assert ours(700_000, 600_000) == theirs(700_000, 600_000) == [700_000, 600_000]  # no base yet
    assert ours(500_000, 0) == theirs(500_000, 0) is None
    _rust(rust_store, "measure_base_next", {"conv_id": "c1"})
    assert ours(166_000, 77_000) is None  # records the fresh session's size as its base
    assert theirs(250_000, 77_000) == ours(250_000, 77_000) == [250_000, 77_000]
    context_limit._measure_base_next("c1")
    assert theirs(166_000, 77_000) is None
    assert ours(200_000, 77_000) == theirs(200_000, 77_000) is None

    assert _rust(rust_store, "requested_handoff", {"conv_id": "c1"}) is context_limit.requested_handoff("c1") is None
    context_limit.request_fresh("c1", "Done X; next Y.")
    assert _rust(rust_store, "requested_handoff", {"conv_id": "c1"}) == context_limit.requested_handoff("c1") == "Done X; next Y."
    _rust(rust_store, "clear_request", {"conv_id": "c1"})
    assert context_limit.requested_handoff("c1") is None


def test_the_live_writer_replays_alike(rust_store, monkeypatch) -> None:
    steps = [["recent", 0], ["set", " r1 ", {"name": "Coder", "source": None}], ["recent", 1], ["add", "r2"], ["recent", 2],
             ["discard", "r2", 3], ["recent", 3], ["discard", "r1", 10], ["recent", 100], ["recent", 100.5],
             ["set", "", {"x": 1}], ["add", " "], ["set", "r3", None], ["recent", 101], ["discard", "r3", 200], ["recent", 290]]
    live_agent_runs.reset_for_tests()
    theirs = []
    for step in steps:
        if step[0] == "add":
            live_agent_runs.add_live_run_id(step[1])
        elif step[0] == "set":
            live_agent_runs.set_live_writer(step[1], step[2])
        elif step[0] == "discard":
            monkeypatch.setattr(live_agent_runs, "time", SimpleNamespace(time=lambda at=step[2]: at))
            live_agent_runs.discard_live_run_id(step[1])
        else:
            theirs.append(live_agent_runs.recent_agent_writer(now=step[1]))
    live_agent_runs.reset_for_tests()
    assert _rust(rust_store, "live_writer", {"steps": steps}) == theirs

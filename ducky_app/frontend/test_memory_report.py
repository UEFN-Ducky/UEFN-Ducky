"""``ducky_memory_report``: the sections it answers, a big module global named among the
containers, and tracemalloc's diff showing an allocation made between two calls."""

from __future__ import annotations

import json
import os
import sys

import pytest

from frontend import memory_report

# The report walks everything this process holds, so what earlier tests left open (a database
# connection) can be collected in here: their leftover, not the report's.
pytestmark = [
    pytest.mark.filterwarnings("ignore::ResourceWarning"),
    pytest.mark.filterwarnings("ignore::pytest.PytestUnraisableExceptionWarning"),
]

BIG: list[bytes] = []  # a module global the report must find


def test_the_report_has_every_section_and_names_a_big_global() -> None:
    BIG[:] = [bytes(1024) + i.to_bytes(4, "little") for i in range(4096)]  # ~4 MB, each its own object
    try:
        got = memory_report.report(top=200, walk_budget_s=30)
    finally:
        BIG.clear()
    assert got["process"]["pid"] > 0 and got["process"]["python_threads"] >= 1
    assert "rss_mb" in got["process"] and "private_mb" in got["process"]
    assert got["gc"]["tracked"] > 0 and got["gc"]["types"][0]["count"] > 0
    row = next(r for r in got["containers"]["top"] if r["name"].endswith("test_memory_report.BIG"))
    assert row["len"] == 4096 and row["mb"] >= 4
    assert "tracemalloc" not in got  # only once asked for
    if sys.platform == "win32":  # native memory no Python object accounts for (DPAPI, C libraries)
        native = got["native"]
        assert native["heaps_allocated_mb"] > 0 and native["private_committed_mb"] >= native["heaps_committed_mb"] * 0.5
        assert 0 <= native["heap_free_mb"] <= native["heaps_committed_mb"]
    json.dumps(got)  # the tool answers it as JSON


def test_pythons_own_blocks_are_told_as_used_and_free() -> None:
    before = memory_report._python_heap()
    kept = [(i, i + 0.5) for i in range(200_000)]  # small objects: about 24 MB of Python's own blocks
    full = memory_report._python_heap()
    assert full["used_mb"] - before["used_mb"] >= 10
    survivors = kept[::500]  # one object holds its whole 1 MB block
    kept.clear()
    after = memory_report._python_heap()
    # Beside "full": blocks that earlier tests freed may have taken the objects in.
    assert after["used_mb"] < full["used_mb"] - 10 and after["free_mb"] > full["free_mb"] + 5, (before, full, after)
    assert after["committed_mb"] >= after["used_mb"] and survivors


def test_what_is_printed_after_the_python_heap_was_read_still_reaches_stderr(capfd) -> None:
    memory_report._python_heap()
    os.write(2, b"still here\n")
    assert capfd.readouterr().err == "still here\n"


def test_tracemalloc_diff_shows_what_grew_between_two_calls() -> None:
    kept: list[bytes] = []
    try:
        first = memory_report.report(start_trace=True, collect=False, walk_budget_s=1)
        assert first["tracemalloc"]["tracing"] and "grew" not in first["tracemalloc"]
        kept.extend(bytes(1024) for _ in range(8192))  # ~8 MB on this line
        second = memory_report.report(collect=False, walk_budget_s=1)
        grew = second["tracemalloc"]["grew"]
        assert any("test_memory_report.py:" in g["site"] and g["mb"] >= 7 for g in grew), grew[:5]
    finally:
        assert memory_report.report(stop_trace=True, collect=False, walk_budget_s=1)["tracemalloc"] == {"tracing": False}
        kept.clear()


def test_the_tool_answers_in_the_app_process(monkeypatch) -> None:
    from backend.tools.panel import ducky_panel
    from frontend.ui_web.agent_turns.testing import patch_turns

    patch_turns(monkeypatch, "_in_bridge_process", lambda: False)
    got = json.loads(ducky_panel.ducky_memory_report(collect=False, top=5))
    assert {"process", "gc", "containers"} <= set(got)

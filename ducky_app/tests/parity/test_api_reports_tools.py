"""Error, perf and memory report tools on both backends, on one temp ducky.db.

The rows are made up here (no account, no personal text); the perf rows carry pids no
process has, so both name their process "gone".
"""

from __future__ import annotations

import json
import time
from typing import Any

import pytest

from .test_api_account_tools import rust_call
from .test_tools_core import python_call


def text_of(result: dict[str, Any]) -> Any:
    return json.loads(result["content"][0]["text"])


def _rows() -> None:
    from backend.store.repos import events
    from frontend import error_log

    error_log.record_error("tool", "first failure")
    error_log.record_error("agent", "second failure")
    now = time.time()
    rows = [
        ("perf-a-999991", {"kind": "conv_save", "duration_ms": 40}),
        ("perf-a-999991", {"kind": "ui_js", "source": "load_messages", "js_bytes": 2_000_000, "duration_ms": 900}),
        ("perf-a-999991", {"kind": "ui_stall", "duration_ms": 300, "pc_gpu": 0.9, "blocked_ms": 70, "panel": "Map"}),
        ("perf-b-999992", {"kind": "ui_js_big", "name": "get_chats", "js_bytes": 900_000}),
    ]
    for source, payload in rows:
        events.insert("perf", ts=now, source=source, payload=payload)
    events.insert("verse_stat", ts=now, source="verse", payload={"kind": "compile", "codes": {"3506": 2, "3100": 2}, "files": ["a.verse"]})
    events.insert("verse_stat", ts=now, source="verse", payload={"kind": "tool_failure", "tool": "workspace_compile_verse"})


@pytest.fixture
def rows(rust_store):
    _rows()
    return rust_store


@pytest.mark.parametrize("args", [{}, {"limit": 1}, {"limit": 999}])
def test_errors_and_verse_stats_match(rows, args: dict[str, Any]) -> None:
    ours, theirs = text_of(rust_call(rows, "ducky_get_errors", args)), text_of(python_call("ducky_get_errors", args))
    assert ours == theirs


def test_per_process_numbers_match(rows) -> None:
    ours = text_of(rust_call(rows, "ducky_perf_report", {}))["per_process"]
    theirs = text_of(python_call("ducky_perf_report", {}))["per_process"]
    assert ours == theirs
    assert [p["role"] for p in ours["processes"]] == ["gone", "gone"]


def test_memory_report_names_the_same_process_fields(rust_store) -> None:
    ours = text_of(rust_call(rust_store, "ducky_memory_report", {}))
    from frontend.memory_report import report

    theirs = report(start_trace=False, stop_trace=False, collect=False, top=5)
    assert set(ours["process"]) <= set(theirs["process"]) | {"peak_wset_mb"}
    assert ours["process"]["pid"] != theirs["process"]["pid"]

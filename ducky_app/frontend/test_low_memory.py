"""A nearly full PC is named before Ducky dies of it (Oct 30 2026: 0.5 GB free at launch;
Nov 4 2026: 0.8-1.1 GB free and no warning before Ducky closed)."""

from __future__ import annotations

import os

import pytest

from backend.util import proc_table
from frontend import low_memory

GB = 1024**3
ME = os.getpid()


def _proc(pid: int, ppid: int, name: str, gb: float) -> proc_table.Proc:
    started = 100.0 if pid == ME else 200.0  # Ducky started before everything it started
    return proc_table.Proc(pid, ppid, name, 0, int(gb * GB), 1, 1, 0.0, started)


def _pc_table() -> dict[int, proc_table.Proc]:
    rows = [
        _proc(ME, 1, "UEFN Ducky.exe", 0.6), _proc(9001, ME, "msedgewebview2.exe", 0.5),
        _proc(9002, ME, "claude.exe", 0.4), _proc(9003, 9002, "node.exe", 0.3),
        _proc(5, 1, "Memory Compression", 9.0), _proc(10, 1, "chrome.exe", 4.0), _proc(11, 1, "chrome.exe", 2.2),
        _proc(20, 1, "UnrealEditorFortnite.EXE", 5.1), _proc(30, 1, "Discord.exe", 0.9), _proc(40, 1, "node.exe", 0.2),
    ]
    return {p.pid: p for p in rows}


@pytest.fixture
def pc(monkeypatch):
    state = {"growth": None}
    monkeypatch.setattr(proc_table, "table", _pc_table)
    monkeypatch.setattr(low_memory, "_uefn_growth", lambda: state["growth"])
    return state


def test_ducky_and_everything_it_started_count_as_one_program(pc) -> None:
    # Ducky 0.6 + WebView2 0.5 + claude 0.4 + its node 0.3; the other node.exe stays apart.
    assert low_memory.describe(1.1, 16).startswith(
        "Low RAM: 1.1 GB of 16 GB free. Biggest users: chrome 6.2 GB, UnrealEditorFortnite 5.1 GB, UEFN Ducky + agents 1.8 GB.")


def test_a_grown_uefn_on_top_adds_the_restart_line_and_a_fresh_one_does_not(pc) -> None:
    top = [{"name": "UnrealEditorFortnite", "gb": 10.8}, {"name": "chrome", "gb": 3.2},
           {"name": low_memory.DUCKY_LABEL, "gb": 0.9}]
    pc["growth"] = {"grown_gb": 6.2, "limit_gb": 4.0}
    text = low_memory.describe(0.6, 16, rows=top, freed={"freed_mb": 1434.0, "did": []})
    assert text == ("Low RAM: 0.6 GB of 16 GB free. Ducky already freed 1.4 GB. Biggest users: "
                    "UnrealEditorFortnite 10.8 GB, chrome 3.2 GB, UEFN Ducky + agents 0.9 GB. "
                    "UEFN grew 6.2 GB since the island loaded: save and restart UEFN to get it back.")
    pc["growth"] = {"grown_gb": 0.4, "limit_gb": 4.0}  # a fresh UEFN
    assert "restart UEFN" not in low_memory.describe(0.6, 16, rows=top)
    pc["growth"] = {"grown_gb": 6.2, "limit_gb": 4.0}  # grown, but chrome is the biggest user
    assert "restart UEFN" not in low_memory.describe(0.6, 16, rows=top[1:])

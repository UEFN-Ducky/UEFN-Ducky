"""A busy PC: freezes say what the PC was short of, the window keeps its priority, and a
start on a full graphics card draws without the card."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path

import pytest

from backend.util.proc_table import Proc
from frontend import busy_pc, low_memory


@pytest.fixture
def pc(monkeypatch, tmp_path: Path):
    monkeypatch.setattr(busy_pc, "note_path", lambda: tmp_path / "launcher" / "gpu.json")
    monkeypatch.setattr(busy_pc, "pc_now", {})
    monkeypatch.setattr(busy_pc, "raise_window_priority", lambda: 0)
    monkeypatch.setattr(busy_pc, "_room", {"beats": 0, "told": True})  # no real notice from a test run
    monkeypatch.setattr(busy_pc, "light", False)
    monkeypatch.setattr(busy_pc, "_tell_windows", lambda events: None)  # no real window to tell
    monkeypatch.setenv("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", busy_pc.BROWSER_ARGS)  # drawn with the card
    monkeypatch.setattr(low_memory, "last_gpu_share", None)
    return tmp_path


def test_a_long_freeze_is_recorded_with_the_pcs_last_sample(pc, monkeypatch) -> None:
    monkeypatch.setattr(low_memory, "last_gpu_share", 0.96)
    busy_pc.on_heartbeat({"free_gb": 12.2})
    meta = busy_pc.freeze_meta("ui_stall", 900.0)
    assert meta["pc_gpu"] == 0.96 and meta["pc_free_gb"] == 12.2
    assert busy_pc.freeze_meta("ui_stall", 60.0) == {}  # a short one: no extra columns
    assert busy_pc.freeze_meta("ui_frame", 900.0) == {}


def test_the_health_report_says_what_the_pc_was_short_of() -> None:
    rows = [{"pc_gpu": 0.96, "pc_cpu": 36.0, "pc_free_gb": 12.2}, {"pc_gpu": 0.97, "pc_cpu": 40.0, "pc_free_gb": 11.0},
            {"duration_ms": 300}]
    assert busy_pc.freeze_cause(rows) == ("During them the graphics card was 97% full, the CPU 40% busy "
                                          "and 12.2 GB of memory was free.")
    assert busy_pc.freeze_cause([{"pc_cpu": 91.0}]) == "During them the CPU 91% busy."
    assert busy_pc.freeze_cause([{"duration_ms": 300}]) == ""


def test_the_health_report_says_what_the_window_sent_with_its_freezes() -> None:
    rows = [{"blocked_ms": 0, "panel": "road-network:main", "light": True},
            {"blocked_ms": 12, "panel": "road-network:main"},
            {"blocked_ms": 361, "panel": "kanban:board", "pc_soft": 1.0, "pc_gpu": 0.93},
            {"blocked_ms": True}, {"duration_ms": 300}]  # a wrong type and an older window's row: not counted
    assert busy_pc.freeze_cause(rows) == (
        "During them the graphics card was 93% full. "
        "The page itself was busy in 1 of 3; in the others it waited for the screen. "
        "With the road-network:main panel on screen: 2. "
        "Drawn without the graphics card: 1. In light drawing: 1.")
    assert busy_pc.freeze_cause([{"blocked_ms": 0}]) == (
        "The page itself was busy in 0 of 1; in the others it waited for the screen.")


def test_a_full_card_draws_light_until_it_has_room_again(pc, monkeypatch) -> None:
    told: list[dict] = []
    monkeypatch.setattr(busy_pc, "_tell_windows", told.extend)
    on, off = {"type": "pc_draw", "light": True}, {"type": "pc_draw", "light": False}
    assert not busy_pc.light_draw(0.85) and told == []  # never full: nothing to say
    assert busy_pc.light_draw(0.91) and told == [on]
    assert busy_pc.light_draw(0.85) and told == [on, on]  # under full but no room yet: said again
    assert not busy_pc.light_draw(0.79) and told == [on, on, off]  # room: said once
    assert not busy_pc.light_draw(0.85) and len(told) == 3  # and 85% alone does not bring it back
    assert busy_pc.light_draw(0.95) and not busy_pc.light_draw(None) and told[-2:] == [on, off]  # card unknown: normal
    monkeypatch.setattr(low_memory, "last_gpu_share", 0.96)
    busy_pc.on_heartbeat({})  # the 30 s sample decides it
    assert busy_pc.light and told[-1] == on


def test_a_window_drawn_without_the_card_always_draws_light(pc, monkeypatch) -> None:
    told: list[dict] = []
    monkeypatch.setattr(busy_pc, "_tell_windows", told.extend)
    monkeypatch.setenv("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", f"{busy_pc.BROWSER_ARGS} --disable-gpu")
    assert busy_pc.light_draw(0.20) and busy_pc.light_draw(None)
    assert told == [{"type": "pc_draw", "light": True}] * 2
    busy_pc.pc_now["gpu"] = 0.20
    assert busy_pc.freeze_meta("ui_stall", 900.0) == {"pc_gpu": 0.20, "pc_soft": 1.0}
    assert busy_pc.freeze_meta("ui_stall", 60.0) == {}


def test_a_window_that_cannot_be_told_changes_nothing_else(pc, monkeypatch) -> None:
    def gone(events):
        raise OSError("no window")

    monkeypatch.setattr(busy_pc, "_tell_windows", gone)
    assert busy_pc.light_draw(0.95)  # still decided, never raised


def test_a_start_just_after_a_full_card_draws_without_it(pc, monkeypatch) -> None:
    assert busy_pc.browser_arguments() == busy_pc.BROWSER_ARGS  # no note yet
    monkeypatch.setattr(low_memory, "last_gpu_share", 0.96)
    busy_pc.on_heartbeat({})
    note = json.loads(busy_pc.note_path().read_text(encoding="utf-8"))
    assert note["share"] == 0.96 and abs(note["at"] - time.time()) < 5
    assert busy_pc.gpu_was_full() and busy_pc.browser_arguments().endswith(" --disable-gpu")
    assert not busy_pc.gpu_was_full(now=time.time() + busy_pc.NOTE_MAX_AGE_S + 1)  # hours later: the card again
    monkeypatch.setattr(low_memory, "last_gpu_share", 0.61)
    busy_pc.on_heartbeat({})
    assert not busy_pc.gpu_was_full() and busy_pc.browser_arguments() == busy_pc.BROWSER_ARGS


def test_a_restart_does_not_carry_the_no_gpu_drawing(monkeypatch) -> None:
    from frontend import app_versions

    monkeypatch.setenv("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", f"{busy_pc.BROWSER_ARGS} --disable-gpu")
    assert app_versions.hand_off_env()["WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"] == busy_pc.BROWSER_ARGS
    monkeypatch.setenv("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", "--disable-gpu")
    assert "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS" not in app_versions.own_start_env()  # the next start decides


def test_room_on_the_card_again_is_told_once(monkeypatch) -> None:
    told = []
    monkeypatch.setattr(busy_pc, "_room", {"beats": 0, "told": False})
    monkeypatch.setenv("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", "--disable-gpu")
    say = lambda *a, **k: told.append(a)  # noqa: E731
    assert not busy_pc.gpu_back(0.6, say)
    assert not busy_pc.gpu_back(0.95, say)  # full again: the count starts over
    assert not busy_pc.gpu_back(0.6, say)
    assert busy_pc.gpu_back(0.6, say) and len(told) == 1
    assert not busy_pc.gpu_back(0.6, say) and len(told) == 1  # once per session
    monkeypatch.setattr(busy_pc, "_room", {"beats": 0, "told": False})
    monkeypatch.setenv("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", busy_pc.BROWSER_ARGS)
    assert not busy_pc.gpu_back(0.1, say) and not busy_pc.gpu_back(0.1, say)  # drawn with the card: nothing to say


def test_an_unknown_card_writes_no_note(pc) -> None:
    busy_pc.on_heartbeat({"free_gb": 3.0})
    assert not busy_pc.note_path().exists() and "gpu" not in busy_pc.pc_now


def _proc(pid: int, ppid: int, name: str) -> Proc:
    return Proc(pid, ppid, name, 0, 0, 1, 1, 0.0, 0.0)


def test_only_the_windows_own_processes_are_raised() -> None:
    procs = {p.pid: p for p in (
        _proc(10, 1, "Ducky-Launcher.exe"), _proc(11, 10, "msedgewebview2.exe"), _proc(12, 11, "msedgewebview2.exe"),
        _proc(20, 10, "UEFN-Ducky.exe"), _proc(21, 20, "msedgewebview2.exe"), _proc(22, 20, "claude.exe"),
        _proc(30, 1, "msedgewebview2.exe"))}
    # Under the launcher: it, its WebView2 and the backend's browser panes; never the backend or an agent.
    assert sorted(busy_pc.window_pids(procs, me=20, launcher=10)) == [10, 11, 12, 21]
    # The Python window: this process and its WebView2.
    assert sorted(busy_pc.window_pids(procs, me=20)) == [20, 21]


@pytest.mark.skipif(os.name != "nt", reason="Windows priority classes")
def test_only_a_normal_priority_window_process_is_raised(monkeypatch) -> None:
    # Windows itself is faked: a test run inside a job with a priority limit can't raise anything.
    classes = {11: 0x20, 12: 0x40, 13: 0x8000}  # Normal, Idle (a hidden page), already Above Normal

    class K32:
        def OpenProcess(self, access, inherit, pid):
            return pid if pid in classes else None  # 14: gone, or not ours to open

        def GetPriorityClass(self, handle):
            return classes[handle]

        def SetPriorityClass(self, handle, value):
            classes[handle] = value
            return 1

        def CloseHandle(self, handle):
            return 1

    monkeypatch.setattr(busy_pc, "_kernel32", K32)
    monkeypatch.setattr(busy_pc, "window_pids", lambda *a, **k: [11, 12, 13, 14])
    assert busy_pc.raise_window_priority() == 1
    assert classes == {11: 0x8000, 12: 0x40, 13: 0x8000}
    assert busy_pc.raise_window_priority() == 0


@pytest.mark.skipif(os.name != "nt", reason="Windows priority classes")
def test_the_real_windows_calls_reach_a_real_process(monkeypatch) -> None:
    child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"])
    try:
        monkeypatch.setattr(busy_pc, "window_pids", lambda *a, **k: [child.pid])
        assert busy_pc.raise_window_priority() in (0, 1)  # 0 inside a job that pins the priority
    finally:
        child.kill()
        child.wait(10)

"""Soak: twelve agents working side by side in one plugin host, each in a chat of its own.

``test_host_soak`` runs one turn at a time. On Dec 25 2026 its limits were green while a real
host with 14 agents held 1.6 GB: every running turn saved its whole reply again and again, and
what that left behind never went back to Windows. Here twelve real turns (chat load,
checkpoints, saves) of a stub CLI run at once, with tool results of 1 to 40 KB of text that
differs, so no copy is shared by chance.

``DUCKY_SOAK_STEPS`` and ``DUCKY_SOAK_PAUSE`` make it as long as a real job (600 and 0.9: ten
minutes).
"""

from __future__ import annotations

import os
import sys
import threading
import time
from pathlib import Path

import pytest

from tests.perf import test_host_soak as soak
from tests.perf.test_process_budgets import _isolated

pytestmark = [
    pytest.mark.slow,
    pytest.mark.skipif(sys.platform != "win32", reason="private bytes are read with the Win32 API"),
]

AGENTS = 12
STEPS = int(os.environ.get("DUCKY_SOAK_STEPS") or 150)
PAUSE_S = float(os.environ.get("DUCKY_SOAK_PAUSE") or 0.1)
OLD_ROWS = 60  # about 1.3 MB of history a chat
FORGET_S = 60  # the host's five minutes until unused chat texts go, shortened for the test
END_MB = 600
# Measured Dec 27 2026 over ten minutes: +99 and +102 MB, and no more after 72 turns (+104). At
# most half of it is the turn's own code, which "start" is read before (+50 after a short run).
# The goal is 100; the rest is room for the few MB two runs differ by.
GROWTH_MB = 120

_STUB = r"""
import json, random, sys, time
steps, pause = int(sys.argv[2]), %r
rng = random.Random()
words = ["".join(rng.choices("abcdefghijklmnopqrstuvwxyz_", k=rng.randint(3, 12))) for _ in range(4000)]
def text(size):
    out, n = [], 0
    while n < size:
        out.append(rng.choice(words)); n += len(out[-1]) + 1
    return " ".join(out)
def say(row):
    sys.stdout.write(json.dumps(row) + "\n"); sys.stdout.flush()
for i in range(steps):
    if i %% 5 == 0:
        say({"type": "text", "text": text(300)})
    tool = {"id": f"c{i}", "name": "Read", "arguments": {"path": f"src/f{i}.py"}}
    say({"type": "tool", "tool": tool})
    say({"type": "tool_done", "tool": {**tool, "status": "success", "result": text(rng.randint(1024, 40 * 1024))}})
    time.sleep(pause)
""" % PAUSE_S


def _host_script() -> str:
    """The soak's host with one seeded chat per agent, and turns that know their own chat."""
    script = soak._HOST
    for old, new in (
        ("def seed():", "def seed(cid):"),
        ('title="soak", conv_id="chat"', 'title="soak", conv_id=cid'),
        ("Thread(target=seed)", f"Thread(target=lambda: [seed(f'chat{{i}}') for i in range({AGENTS})])"),
        ('RunContext(run_id="turn", conv_id="chat"', 'RunContext(run_id="turn", conv_id=a[0].id'),
        ('raise SystemExit(sidecar.main(["--only"', "from frontend import heap_trim\n"
         f'heap_trim.FORGET_EVERY_S = {FORGET_S}\nraise SystemExit(sidecar.main(["--only"'),
    ):
        assert script.count(old) == 1, old
        script = script.replace(old, new)
    return script


@pytest.mark.timeout(STEPS * (PAUSE_S + 0.5) + 900)
def test_twelve_agents_side_by_side(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(soak, "_HOST", _host_script())
    monkeypatch.setattr(soak, "_STUB_CLI", _STUB)
    host = soak._Host(tmp_path, _isolated(tmp_path, soak._needs_backend()), "chat", str(STEPS), str(OLD_ROWS))
    failed: list[BaseException] = []

    def turn(chat: int, run: str, steps_timeout: float) -> None:
        try:
            host.ask("coding_agent_turn", timeout=steps_timeout, conv_id=f"chat{chat}", run_id=run, text="go", model="model")
        except BaseException as exc:  # noqa: BLE001 - told on the test's thread
            failed.append(exc)

    try:
        host.ask("hello", timeout=300)
        time.sleep(3.0)
        readings = [("start", host.mb())]
        limit = STEPS * (PAUSE_S + 0.5) + 300
        threads = [threading.Thread(target=turn, args=(n, f"run-{n}", limit), daemon=True) for n in range(AGENTS)]
        began = time.monotonic()
        for thread in threads:
            thread.start()
        every = max(5.0, STEPS * PAUSE_S / 12)
        while any(thread.is_alive() for thread in threads):
            time.sleep(every)
            readings.append((f"{time.monotonic() - began:.0f} s", host.mb()))
        assert not failed, failed[0]
        report = host.ask("memory_report", timeout=300, collect=False, top=15)
        native, python = report["native"], report.get("python_heap")
        print(f"\nWindows heap: {native['heaps_allocated_mb']} MB used, {native['heap_free_mb']} free; "
              f"all of the process {native['private_committed_mb']}; Python's blocks: {python}")
        time.sleep(15.0)
        readings.append(("15 s after", host.mb()))
        time.sleep(2 * FORGET_S)
        readings.append(("chat texts unused", host.mb()))
        soak._print_report(f"{AGENTS} agents, {STEPS} steps each", readings, report)
        end, growth = readings[-1][1], readings[-1][1] - readings[0][1]
        assert end < END_MB and growth < GROWTH_MB, f"the host ends at {end:.0f} MB, {growth:+.0f} MB"
    finally:
        host.stop()

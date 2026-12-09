"""ducky.db growth budget: file history stays capped, a repeated script is stored once,
untouched projects are pruned and the freed pages go back to the disk.

The scenario is the Rust test ``files::journal::tests::history_growth_budget`` (it drives
``Ledger::prune_all`` and the start-time vacuum directly); this runs it and shows its numbers.
"""

from __future__ import annotations

import shutil
import subprocess
from pathlib import Path

import pytest

pytestmark = pytest.mark.slow

_NATIVE = Path(__file__).resolve().parents[2] / "native_launcher"


def test_file_history_growth_stays_under_budget() -> None:
    cargo = shutil.which("cargo")
    if cargo is None:
        pytest.skip("cargo is not installed")
    run = subprocess.run(
        [cargo, "test", "-p", "backend", "--lib", "history_growth_budget", "--", "--ignored", "--nocapture"],
        cwd=str(_NATIVE), capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=1800,
    )
    lines = [line for line in run.stdout.splitlines() if line.startswith("history:")]
    print("\n".join(lines))
    assert run.returncode == 0, (run.stdout + run.stderr)[-4000:]
    assert lines, "the budget test printed no numbers (was it filtered out?)"

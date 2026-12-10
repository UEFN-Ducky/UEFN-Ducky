"""A fresh plugin host loads neither numpy nor tokenizers: 27 MB of DLLs (OpenBLAS, the
tokenizer) and OpenBLAS's threads that only a search needs, loaded on its first use. What
it does load stays under its budget."""

from __future__ import annotations

import json
import subprocess
import sys
import time
from pathlib import Path

from tests.perf.test_process_budgets import FRESH_HOST_BUDGET_MB, PYTHON, _DUCKY_APP, _child_env, private_mb, within_budget

LAZY = ("numpy", "tokenizers")
READY_TIMEOUT_S = 120.0

# The real host (`--plugin-host`), plus one op that answers which of LAZY it has loaded.
_HOST = r"""
import sys
from backend.uefn_plugins.plugin_host import sidecar

real = sidecar.handlers
sidecar.handlers = lambda only, skip: {**real(only, skip), "loaded": lambda req: [m for m in req["names"] if m in sys.modules]}
raise SystemExit(sidecar.main([]))
"""


def test_a_fresh_host_has_not_loaded_numpy_or_tokenizers(tmp_path: Path) -> None:
    env = _child_env(LOCALAPPDATA=str(tmp_path), DUCKY_TESTS_ISOLATED_APPDATA="1",
                     UEFN_DUCKY_DOCUMENTS_DIR=str(tmp_path / "Documents"))
    log = open(tmp_path / "host.log", "wb")  # noqa: SIM115 — closed below
    proc = subprocess.Popen([PYTHON, "-c", _HOST], cwd=str(_DUCKY_APP), env=env, stdin=subprocess.PIPE,
                            stdout=subprocess.PIPE, stderr=log)
    next_id = iter(range(1, 1_000_000))

    def ask(op: str, **fields) -> object:
        rid = next(next_id)
        proc.stdin.write(json.dumps({"id": rid, "op": op, **fields}).encode() + b"\n")
        proc.stdin.flush()
        for raw in proc.stdout:
            row = json.loads(raw)
            if row.get("id") == rid:
                assert row["ok"], row
                return row["result"]
        raise AssertionError((tmp_path / "host.log").read_text(encoding="utf-8", errors="replace")[-2000:])

    try:
        deadline = time.monotonic() + READY_TIMEOUT_S
        while not ask("status").get("ready"):
            assert time.monotonic() < deadline, "the host never finished loading its plugins"
            time.sleep(0.25)
        time.sleep(2.0)  # what boot starts on threads after ready
        assert ask("loaded", names=list(LAZY)) == []
        if sys.platform == "win32":  # private bytes are read with the Win32 API
            within_budget("fresh plugin host", private_mb(proc.pid), FRESH_HOST_BUDGET_MB)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)
        proc.stdin.close()
        proc.stdout.close()
        log.close()

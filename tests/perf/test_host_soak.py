"""Soak: 50 coding agent turns through a real plugin host leave it where it started.

The host (``plugin_host/sidecar.py``) runs from source in its own process, as the Rust backend
starts it, and is sent ``coding_agent_turn`` requests on its pipe. Each turn's agent is a stub
CLI, a child process printing 2 MB of stream events (thinking, tool calls, tool results); its
adapter pushes every event, as the real adapters do, and the host writes each one out as an
event line. Private MB is read after every 10 turns.

ponytail: report-only (the readings and the growth are printed, not asserted) until a few runs
show the noise; assert ``growth <= SOAK_GROWTH_MB`` then. What the stub stands in for: the
conversation file, the MCP config and the prompt build (as ``test_runner_turn_start`` does).
"""

from __future__ import annotations

import json
import subprocess
import sys
import threading
import time
from pathlib import Path

import pytest

from tests.perf.test_process_budgets import _DUCKY_APP, _child_env, private_mb

pytestmark = [
    pytest.mark.slow,
    pytest.mark.skipif(sys.platform != "win32", reason="private bytes are read with the Win32 API"),
]

TURNS = 50
EVERY = 10
SOAK_GROWTH_MB = 30
TURN_BYTES = 2 * 1024 * 1024
TURN_TIMEOUT_S = 120.0

# The stub coding agent: 2 MB of stream-json lines on stdout, then it exits.
_STUB_CLI = r"""
import json, sys
total, i = int(sys.argv[1]), 0
while total > 0:
    for row in (
        {"type": "thinking", "text": "t" * 2048},
        {"type": "tool_call", "id": f"c{i}", "name": "Read", "arguments": {"path": f"src/f{i}.py"}},
        {"type": "tool_result", "id": f"c{i}", "text": "r" * 8192},
    ):
        line = json.dumps(row)
        sys.stdout.write(line + "\n")
        total -= len(line) + 1
    i += 1
"""

# The host, with a stub adapter registered: then sidecar.main(), as `--plugin-host` runs it.
_HOST = r"""
import json, subprocess, sys
from pathlib import Path
from types import SimpleNamespace
from _pytest.monkeypatch import MonkeyPatch

from backend.agent.coding_agents import file_changes, mcp_inject, readiness, runner
from backend.agent.coding_agents.base import CodingAgentLaunchResult
from backend.uefn_plugins.plugin_host import sidecar
from backend.uefn_plugins.plugin_host.testing import patch_host
from backend.workspace.identity import RunContext
from frontend import settings
from frontend.ui_web import live_agent_runs, workspace_bootstrap
from frontend.ui_web.chats import conversations

stub, turn_bytes, tmp = sys.argv[1], sys.argv[2], Path(sys.argv[3])

def launch(**kw):
    blocks = []
    cli = subprocess.Popen([sys.executable, "-c", stub, turn_bytes], stdout=subprocess.PIPE, text=True,
                           creationflags=subprocess.CREATE_NO_WINDOW)
    for line in cli.stdout:
        event = json.loads(line)
        kw["push"](event)
        if event["type"] != "thinking":
            blocks.append(event)
    cli.wait()
    return CodingAgentLaunchResult(ok=True, effective_mode="agent", reply_text="done", blocks=blocks)

class Changes:
    def __init__(self, *a): pass
    def wrap(self, push): return push
    def enrich_blocks(self, blocks): pass
    def close(self, status): pass

adapter = SimpleNamespace(label="Stub CLI", detect=lambda _: SimpleNamespace(available=True),
                          capabilities=SimpleNamespace(resume=False), launch=launch)
mp = MonkeyPatch()
mp.setattr(mcp_inject, "build_uefn_mcp_servers", lambda settings=None: {})
mp.setattr(mcp_inject, "coding_agents_tmp_dir", lambda: tmp)
mp.setattr(mcp_inject, "deployed_skill_packs", lambda *a: ("", []))
mp.setattr(runner, "normalize_coding_agent", lambda _: "codex")
mp.setattr(runner, "get_adapter", lambda _: adapter)
mp.setattr(runner, "coding_mode_launch_kwargs", lambda *a: {})
mp.setattr(runner.PanelSettings, "load", lambda *a, **kw: settings.PanelSettings(uefn_project_root=str(tmp)))
mp.setattr(settings, "apply_workspace_env", lambda *a: None)
mp.setattr(runner, "apply_workspace_env", lambda *a: None)
mp.setattr(runner, "coding_agent_cfg", lambda *a: {})
mp.setattr(runner, "bootstrap_system_prompt", lambda **kw: "")
mp.setattr(runner, "memory_hint", lambda *a: "")
mp.setattr(runner, "launch_env", lambda **kw: {})
mp.setattr(runner, "_normalize_launch_model", lambda *a: "model")
mp.setattr(runner, "record_coding_agent_usage", lambda *a, **kw: None)
mp.setattr(runner, "checkpoint_coding_turn", lambda *a, **kw: None)
mp.setattr(runner, "_emit_assistant", lambda *a, **kw: kw)
mp.setattr(runner, "_agent_host_env", lambda: {})
patch_host(mp, "get_coding_agent_registration", lambda *a: {})
mp.setattr(workspace_bootstrap, "build_run_context",
           lambda *a, **kw: RunContext(run_id="turn", conv_id="chat", coding_agent="codex"))
mp.setattr(workspace_bootstrap, "build_journal", lambda: None)
mp.setattr(workspace_bootstrap, "record_external_edits", lambda *a: [])
mp.setattr(file_changes, "TurnFileChanges", Changes)
mp.setattr(live_agent_runs, "set_live_writer", lambda *a: None)
mp.setattr(readiness, "launch_with_ready_tools", lambda adapter, **kw: adapter.launch(**kw))
mp.setattr(conversations, "load_conversation", lambda conv_id: SimpleNamespace(
    id=conv_id, coding_agent="codex", messages=[], ducky_name="", ducky_personality="",
    coding_agent_stats={}, model="model"))
# --only: no Store plugin and no tool server, only the request loop and its agent turns
raise SystemExit(sidecar.main(["--only", "soak-none"]))
"""


def test_fifty_agent_turns_leave_the_host_where_it_started(tmp_path: Path) -> None:
    env = _child_env(LOCALAPPDATA=str(tmp_path), DUCKY_TESTS_ISOLATED_APPDATA="1",
                     UEFN_DUCKY_DOCUMENTS_DIR=str(tmp_path / "Documents"))
    log = open(tmp_path / "host.log", "wb")  # noqa: SIM115 — closed below
    proc = subprocess.Popen(
        [sys.executable, "-c", _HOST, _STUB_CLI, str(TURN_BYTES), str(tmp_path)], cwd=str(_DUCKY_APP), env=env,
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=log, creationflags=subprocess.CREATE_NO_WINDOW,
    )
    answers: dict[int, dict] = {}
    events = [0]
    answered = threading.Condition()

    def drain() -> None:  # every event line is read, as the backend does, or the pipe fills
        for raw in proc.stdout:
            row = json.loads(raw)
            with answered:
                if row.get("id") is None:
                    events[0] += 1
                else:
                    answers[row["id"]] = row
                    answered.notify_all()

    threading.Thread(target=drain, daemon=True).start()

    def turn(i: int) -> None:
        proc.stdin.write(json.dumps({"id": i, "op": "coding_agent_turn", "conv_id": "chat", "run_id": f"turn-{i}",
                                     "text": f"turn {i}", "model": "model"}).encode() + b"\n")
        proc.stdin.flush()
        with answered:
            assert answered.wait_for(lambda: i in answers or proc.poll() is not None, TURN_TIMEOUT_S), f"turn {i} hung"
        assert i in answers, (tmp_path / "host.log").read_text(encoding="utf-8", errors="replace")[-2000:]
        row = answers.pop(i)
        assert row["ok"], f"turn {i} failed: {row.get('error')}"

    try:
        turn(0)  # the first turn imports the runner and its helpers
        time.sleep(1.0)
        start = private_mb(proc.pid)
        readings = []
        for i in range(1, TURNS + 1):
            turn(i)
            if i % EVERY == 0:
                readings.append(private_mb(proc.pid))
        growth = readings[-1] - start
        print(f"\nplugin host, {TURN_BYTES // (1024 * 1024)} MB of stream events a turn, {events[0]} event lines: "
              f"start {start:.0f} MB; turns {'/'.join(str(n) for n in range(EVERY, TURNS + 1, EVERY))}: "
              f"{' / '.join(f'{mb:.0f}' for mb in readings)} MB; growth {growth:+.0f} MB "
              f"({growth / TURNS:+.2f} MB a turn, budget {SOAK_GROWTH_MB} MB)")
        assert len(readings) == TURNS // EVERY
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)
        proc.stdin.close()
        proc.stdout.close()
        log.close()

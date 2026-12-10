"""Soak: what a real plugin host holds after many agent turns and tool calls.

The host (``plugin_host/sidecar.py``) runs from source in its own process, as the Rust backend
starts it, and is sent requests on its pipe. Three cases:

- **stub chat**: 50 ``coding_agent_turn`` requests of a stub CLI printing 2 MB of stream events,
  with the chat, its saves, the MCP config and the prompt build stubbed (as
  ``test_runner_turn_start`` does).
- **long chat**: a chat seeded with ~7 MB of history (300 rows, tool results of 5-40 KB) and
  the real chat load, checkpoint and save; 50 turns of 150 tool events each.
- **tool calls**: 300 calls with 200 KB answers through the host's tool server, the path
  agents' Ducky tools take.

Private MB is printed at the start and every 10 turns (or 60 calls), with the host's own
memory report around the run (tracemalloc started before, ``top=15`` after).

Each case ends under ``PLUGIN_HOST_BUDGET_MB``. The stub chat and the tool calls add nothing
that stays, so they also end within ``SOAK_GROWTH_MB`` of their start (five runs on Dec 10
2026: +0 to +2 MB). The long chat grows with its own rows (+41 to +49 MB), so only its end
counts.
"""

from __future__ import annotations

import json
import socket
import struct
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

import pytest

from tests.perf.test_process_budgets import (
    PLUGIN_HOST_BUDGET_MB, PYTHON, _DUCKY_APP, _child_env, _isolated, backend_exe, private_mb, within_budget,
)

pytestmark = [
    pytest.mark.slow,
    pytest.mark.skipif(sys.platform != "win32", reason="private bytes are read with the Win32 API"),
]

TURNS = 50
EVERY = 10
SOAK_GROWTH_MB = 30
TURN_BYTES = 2 * 1024 * 1024
TURN_TIMEOUT_S = 120.0
READY_TIMEOUT_S = 120.0
CHAT_ROWS = 300
TURN_TOOL_EVENTS = 150
TOOL_CALLS = 300
TOOL_ANSWER_BYTES = 200 * 1024

# The stub coding agent. `bulk`: 2 MB of stream-json lines, at once. `turn`: a thinking line,
# then TURN_TOOL_EVENTS tool / tool_done events (results 1-8 KB), paced like a real agent so
# the turn's checkpoints (every 0.8 s) run.
_STUB_CLI = r"""
import json, sys, time
mode, total = sys.argv[1], int(sys.argv[2])
out = sys.stdout
if mode == "bulk":
    i = 0
    while total > 0:
        for row in (
            {"type": "thinking", "text": "t" * 2048},
            {"type": "tool_call", "id": f"c{i}", "name": "Read", "arguments": {"path": f"src/f{i}.py"}},
            {"type": "tool_result", "id": f"c{i}", "text": "r" * 8192},
        ):
            line = json.dumps(row)
            out.write(line + "\n")
            total -= len(line) + 1
        i += 1
else:
    out.write(json.dumps({"type": "thinking", "text": "plan " * 400}) + "\n")
    for i in range(total // 2):
        tool = {"id": f"c{i}", "name": "Read", "arguments": {"path": f"src/f{i}.py"}}
        out.write(json.dumps({"type": "tool", "tool": tool}) + "\n")
        out.write(json.dumps({"type": "tool_done", "tool": {**tool, "status": "success",
                                                           "result": "r" * (1024 * (1 + i % 8))}}) + "\n")
        out.flush()
        time.sleep(0.02)
    out.write(json.dumps({"type": "text", "text": "done"}) + "\n")
"""

# The host, then sidecar.main() as `--plugin-host` runs it. argv: mode, stub, tmp.
# - stub: a stub adapter, and the chat, its saves and the prompt build stubbed
# - chat: the same adapter; the chat is real (seeded with CHAT_ROWS rows), and so are its
#   load, checkpoints and saves
# - tools: the whole host (plugins, tool server) plus one tool answering n bytes
_HOST = r"""
import json, random, subprocess, sys
from pathlib import Path
from types import SimpleNamespace

mode, stub, tmp = sys.argv[1], sys.argv[2], Path(sys.argv[3])
from backend.uefn_plugins.plugin_host import sidecar

if mode == "tools":
    from backend.server import mcp

    @mcp.tool()
    def soak_answer(n: int = 1024) -> str:
        "The soak's tool: n bytes of text."
        return "a" * int(n)

    raise SystemExit(sidecar.main([]))

from _pytest.monkeypatch import MonkeyPatch
from backend.agent.coding_agents import file_changes, mcp_inject, readiness, runner
from backend.agent.coding_agents.base import CodingAgentLaunchResult
from backend.uefn_plugins.plugin_host.testing import patch_host
from backend.workspace.identity import RunContext
from frontend import settings
from frontend.ui_web import workspace_bootstrap
from frontend.ui_web.chats import conversations

cli_mode, cli_size = ("bulk", sys.argv[4]) if mode == "stub" else ("turn", sys.argv[4])

def launch(**kw):
    blocks = []
    cli = subprocess.Popen([sys.executable, "-c", stub, cli_mode, cli_size], stdout=subprocess.PIPE, text=True,
                           creationflags=subprocess.CREATE_NO_WINDOW)
    for line in cli.stdout:
        event = json.loads(line)
        kw["push"](event)
        if event["type"] == "tool_done":
            tool = event["tool"]
            blocks.append({"type": "tool_call", "id": tool["id"], "name": tool["name"], "arguments": tool["arguments"],
                           "status": "success", "result": {"ok": True, "data": tool["result"], "hint": ""}})
        elif event["type"] not in ("thinking", "tool", "text"):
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
mp.setattr(runner, "_agent_host_env", lambda: {})
patch_host(mp, "get_coding_agent_registration", lambda *a: {})
mp.setattr(workspace_bootstrap, "build_run_context",
           lambda *a, **kw: RunContext(run_id="turn", conv_id="chat", coding_agent="codex"))
mp.setattr(workspace_bootstrap, "build_journal", lambda: None)
mp.setattr(workspace_bootstrap, "record_external_edits", lambda *a: [])
mp.setattr(file_changes, "TurnFileChanges", Changes)
mp.setattr(readiness, "launch_with_ready_tools", lambda adapter, **kw: adapter.launch(**kw))
if mode == "stub":
    from frontend.ui_web import live_agent_runs

    mp.setattr(live_agent_runs, "set_live_writer", lambda *a: None)
    mp.setattr(runner, "checkpoint_coding_turn", lambda *a, **kw: None)
    mp.setattr(runner, "_emit_assistant", lambda *a, **kw: kw)
    mp.setattr(conversations, "load_conversation", lambda conv_id: SimpleNamespace(
        id=conv_id, coding_agent="codex", messages=[], ducky_name="", ducky_personality="",
        coding_agent_stats={}, model="model"))
else:  # a real chat of ~7 MB: user rows, and assistant rows whose tool results are 5-40 KB
    import threading
    from frontend.ui_web.chats import saves

    if len(sys.argv) > 7 and sys.argv[7] == "off":  # the run before texts were shared
        from backend.store.repos import chats as _chats

        _chats._INTERN_FREES = False

    def edit_rows(count):
        # One file edited `count` times in a row: each edit's `after` is the next one's
        # `before`, and every edit is stored as `file_edit` and in `file_edits`.
        texts = [("— a line of chat.css\n" * 10_000)[:200_000] + str(k) for k in range(count + 1)]
        rows = []
        for k in range(count):
            edit = lambda: {"path": "chat.css", "before": "".join(list(texts[k])), "after": "".join(list(texts[k + 1]))}
            block = {"type": "tool_call", "id": f"e{k}", "name": "Edit", "arguments": {}, "status": "success",
                     "result": {"ok": True, "data": "", "hint": ""}, "file_edit": edit(), "file_edits": [edit()]}
            rows.append({"role": "user", "content": f"edit {k}", "text": f"edit {k}", "ts": 1.0 + k})
            rows.append({"role": "assistant", "content": "ok", "text": "ok", "ts": 1.5 + k, "coding_agent": "codex",
                         "run_id": f"old-{k}", "blocks": [block]})
        return rows

    def seed():
        rng = random.Random(7)
        conv = conversations.create_conversation(title="soak", conv_id="chat", coding_agent="codex",
                                                 project_root=str(tmp))
        if len(sys.argv) > 6 and sys.argv[6] == "edits":
            conv.messages = edit_rows(int(sys.argv[5]) // 2)
            saves.save_conversation(conv, str(tmp), wait=True, full=True)
            return
        rows = []
        for i in range(int(sys.argv[5]) // 2):
            rows.append({"role": "user", "content": f"step {i}", "text": f"step {i}", "ts": 1.0 + i})
            blocks = [{"type": "tool_call", "id": f"h{i}-{k}", "name": "Read", "arguments": {"path": f"a/{k}.py"},
                       "status": "success", "result": {"ok": True, "data": "x" * rng.randint(5_000, 40_000), "hint": ""}}
                      for k in range(2)]
            rows.append({"role": "assistant", "content": "ok", "text": "ok", "ts": 1.5 + i, "coding_agent": "codex",
                         "run_id": f"old-{i}", "blocks": blocks})
        conv.messages = rows
        saves.save_conversation(conv, str(tmp), wait=True, full=True)

    # on a thread, as the app's own save does: the host's main thread never opens the database
    seeder = threading.Thread(target=seed)
    seeder.start()
    seeder.join()
if mode == "chat":
    import gc
    from frontend.chat_store import Conversation

    if "nogc" in sys.argv[6:]:
        # as in the live host, whose ~600k long-lived objects make a full pass rare: what a
        # finished turn leaves in a cycle stays
        gc.disable()
    real_handlers = sidecar.handlers
    sidecar.handlers = lambda only, skip: {
        **real_handlers(only, skip),
        "conversations": lambda req: sum(type(o) is Conversation for o in gc.get_objects()),
    }
# --only: no Store plugin and no tool server, only the request loop and its agent turns
raise SystemExit(sidecar.main(["--only", "soak-none"]))
"""


class _Host:
    """A host process: requests on its pipe, every line it writes read (or the pipe fills)."""

    def __init__(self, tmp: Path, env: dict[str, str], mode: str, *extra: str) -> None:
        self.tmp = tmp
        self.log = open(tmp / "host.log", "wb")  # noqa: SIM115 — closed by stop()
        self.proc = subprocess.Popen(
            [PYTHON, "-c", _HOST, mode, _STUB_CLI, str(tmp), *extra], cwd=str(_DUCKY_APP), env=env,
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=self.log, creationflags=subprocess.CREATE_NO_WINDOW,
        )
        self.answers: dict[int, dict] = {}
        self.events = 0
        self.ids = iter(range(1, 1_000_000))
        self.cv = threading.Condition()
        threading.Thread(target=self._drain, daemon=True).start()

    def _drain(self) -> None:
        for raw in self.proc.stdout:
            row = json.loads(raw)
            with self.cv:
                if row.get("id") is None:
                    self.events += 1
                else:
                    self.answers[row["id"]] = row
                    self.cv.notify_all()

    def tail(self) -> str:
        return (self.tmp / "host.log").read_text(encoding="utf-8", errors="replace")[-3000:]

    def ask(self, op: str, timeout: float = TURN_TIMEOUT_S, **fields: Any) -> Any:
        rid = next(self.ids)
        self.proc.stdin.write(json.dumps({"id": rid, "op": op, **fields}).encode() + b"\n")
        self.proc.stdin.flush()
        with self.cv:
            assert self.cv.wait_for(lambda: rid in self.answers or self.proc.poll() is not None, timeout), f"{op} hung"
        assert rid in self.answers, self.tail()
        row = self.answers.pop(rid)
        assert row["ok"], f"{op} failed: {row.get('error')}\n{self.tail()}"
        return row["result"]

    def turn(self, i: int) -> None:
        self.ask("coding_agent_turn", conv_id="chat", run_id=f"turn-{i}", text=f"turn {i}", model="model")

    def mb(self) -> float:
        return private_mb(self.proc.pid)

    def stop(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()
            self.proc.wait(timeout=10)
        self.proc.stdin.close()
        self.proc.stdout.close()
        self.log.close()


def _print_report(name: str, readings: list[tuple[str, float]], report: dict[str, Any]) -> None:
    start = readings[0][1]
    growth = readings[-1][1] - start
    print(f"\n{name}: " + " / ".join(f"{label} {mb:.0f}" for label, mb in readings)
          + f" MB; growth {growth:+.0f} MB (budget {SOAK_GROWTH_MB} MB)")
    if not report:
        return
    trace = report.get("tracemalloc") or {}
    print(f"  live Python (tracemalloc): {trace.get('traced_mb')} MB, peak {trace.get('traced_peak_mb')} MB; "
          f"process {report.get('process', {}).get('private_mb')} MB private")
    for row in (report.get("containers") or {}).get("top", [])[:10]:
        print(f"  holds {row['mb']:>6} MB  {row['name']} ({row['type']})")
    for row in (trace.get("grew") or [])[:10]:
        print(f"  grew  {row['mb']:>6} MB  {row['site']} ({row['count']} blocks)")


def _within(name: str, readings: list[tuple[str, float]], flat: bool = False) -> None:
    """The host ends under its budget; *flat*: and within SOAK_GROWTH_MB of where it started."""
    within_budget(f"plugin host after {name}", readings[-1][1], PLUGIN_HOST_BUDGET_MB)
    growth = readings[-1][1] - readings[0][1]
    assert not flat or growth <= SOAK_GROWTH_MB, f"{name}: the host grew {growth:.0f} MB"


def test_fifty_agent_turns_leave_the_host_where_it_started(tmp_path: Path) -> None:
    env = _child_env(LOCALAPPDATA=str(tmp_path), DUCKY_TESTS_ISOLATED_APPDATA="1",
                     UEFN_DUCKY_DOCUMENTS_DIR=str(tmp_path / "Documents"))
    host = _Host(tmp_path, env, "stub", str(TURN_BYTES))
    try:
        host.turn(0)  # the first turn imports the runner and its helpers
        time.sleep(1.0)
        readings = [("start", host.mb())]
        for i in range(1, TURNS + 1):
            host.turn(i)
            if i % EVERY == 0:
                readings.append((f"turn {i}", host.mb()))
        print(f"\n({host.events} event lines)")
        _print_report("stub chat", readings, {})
        assert len(readings) == TURNS // EVERY + 1
        _within("the stub chat", readings, flat=True)
    finally:
        host.stop()


def _needs_backend() -> Path:
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: its `migrate` makes the host's ducky.db")
    return exe


def test_a_long_real_chat_over_fifty_turns(tmp_path: Path) -> None:
    host = _Host(tmp_path, _isolated(tmp_path, _needs_backend()), "chat", str(TURN_TOOL_EVENTS), str(CHAT_ROWS),
                 "plain", "on", "nogc")
    try:
        host.turn(0)
        time.sleep(1.0)
        host.ask("memory_report", start_trace=True, top=15, timeout=300)
        readings = [("start", host.mb())]
        for i in range(1, TURNS + 1):
            host.turn(i)
            if i % EVERY == 0:
                readings.append((f"turn {i}", host.mb()))
        chats = host.ask("conversations")  # before the report, whose gc pass would free them
        print(f"\nchats the host holds after {TURNS} finished turns, no gc pass: {chats}")
        assert chats <= 1, f"{chats} chats: finished turns still hold theirs"
        report = host.ask("memory_report", top=15, timeout=300)
        _print_report(f"long chat ({CHAT_ROWS} rows, {TURN_TOOL_EVENTS} tool events a turn, gc off)", readings, report)
        assert len(readings) == TURNS // EVERY + 1
        _within("the long chat", readings)
    finally:
        host.stop()


EDIT_ROWS = 60  # 30 edits of one 200 KB text, each its `before` and `after` under two names
EDIT_TURNS = 10


def _edit_chat(tmp: Path, shared: bool) -> list[tuple[str, float]]:
    host = _Host(tmp, _isolated(tmp, _needs_backend()), "chat", str(TURN_TOOL_EVENTS), str(EDIT_ROWS), "edits",
                 "on" if shared else "off")
    try:
        host.turn(0)
        readings = [("start", host.mb())]
        for i in range(1, EDIT_TURNS + 1):
            host.turn(i)
            if i % 5 == 0:
                readings.append((f"turn {i}", host.mb()))
        return readings
    finally:
        host.stop()


@pytest.mark.skipif(sys.version_info < (3, 13), reason="texts are shared only where Python frees interned ones")
def test_a_chat_of_file_edits_with_and_without_shared_texts(tmp_path: Path) -> None:
    (tmp_path / "off").mkdir()
    (tmp_path / "on").mkdir()
    before = _edit_chat(tmp_path / "off", shared=False)
    after = _edit_chat(tmp_path / "on", shared=True)
    _print_report("file edits, every decode its own copy", before, {})
    _print_report("file edits, one copy of each text", after, {})
    assert len(before) == len(after) == EDIT_TURNS // 5 + 1
    _within("the chat of file edits", after)


def test_three_hundred_big_tool_calls(tmp_path: Path) -> None:
    host = _Host(tmp_path, _isolated(tmp_path, _needs_backend(), UEFN_DUCKY_SHARED_MCP_SLOT="95"), "tools")
    sock: socket.socket | None = None

    def frame(payload: dict[str, Any]) -> None:
        raw = json.dumps(payload).encode()
        sock.sendall(struct.pack(">I", len(raw)) + raw)

    def exact(n: int) -> bytes:
        buf = b""
        while len(buf) < n:
            chunk = sock.recv(n - len(buf))
            if not chunk:
                raise EOFError("the tool server closed the link")
            buf += chunk
        return buf

    def read() -> dict[str, Any]:
        (n,) = struct.unpack(">I", exact(4))
        return json.loads(exact(n))

    def call(i: int) -> None:
        frame({"op": "mcp", "id": i, "method": "tools/call",
               "params": {"name": "soak_answer", "arguments": {"n": TOOL_ANSWER_BYTES}}})
        while True:
            reply = read()
            if reply.get("op") == "mcp" and reply.get("id") == i:
                assert "a" * 100 in json.dumps(reply), str(reply)[:500]
                return

    try:
        deadline = time.monotonic() + READY_TIMEOUT_S
        state = None
        while state is None:
            assert time.monotonic() < deadline and host.proc.poll() is None, host.tail()
            for path in tmp_path.rglob("shared_mcp-h95.json"):
                try:
                    state = json.loads(path.read_text(encoding="utf-8"))
                except (OSError, ValueError):
                    pass
            time.sleep(0.25)
        sock = socket.create_connection((state.get("host") or "127.0.0.1", int(state["port"])), timeout=60)
        frame({"op": "hello", "token": state["token"], "key": state.get("key") or {}, "identity": {}})
        assert read().get("op") == "hello_ok"
        for i in range(5):  # the first calls import and start pools
            call(i)
        time.sleep(1.0)
        host.ask("memory_report", start_trace=True, top=15, timeout=300)
        readings = [("start", host.mb())]
        for i in range(1, TOOL_CALLS + 1):
            call(100 + i)
            if i % 60 == 0:
                readings.append((f"call {i}", host.mb()))
        report = host.ask("memory_report", top=15, timeout=300)
        _print_report(f"tool calls ({TOOL_CALLS} x {TOOL_ANSWER_BYTES // 1024} KB)", readings, report)
        assert len(readings) == TOOL_CALLS // 60 + 1
        _within("the tool calls", readings, flat=True)
    finally:
        if sock is not None:
            try:
                frame({"op": "bye"})
            except OSError:
                pass
            sock.close()
        host.stop()

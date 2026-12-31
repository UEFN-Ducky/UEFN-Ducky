"""``Ducky-Backend mcp`` over stdio, served from Rust once the app's backend has called
``mcp::server::start``: no Python tool server runs, so every answer is Rust's own.

Python's side is its tool server's handler (``shared_mcp._handle_mcp``) on the real
registry (``backend.server.mcp``), in a fresh process as an agent's calls reach it.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import threading
from pathlib import Path
from typing import Any

import pytest

from .parity_harness import RustBackend, backend_exe
from .sandbox_compat import LEFT_OUT_TOOLS
from .test_mcp_server import APP

INIT = {"id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                                                     "clientInfo": {"name": "test", "version": "1"}}}

# Python's tool server answering what an agent sends it; a fresh process: other tests
# add plugin and editor tools to the shared server.
PYTHON = (
    "import json, sys\n"
    "import backend.tools\n"
    "from backend.server import mcp\n"
    "from backend.bridge import shared_mcp\n"
    "mcp._ducky_skip_plugin_wait = True\n"
    "req = json.loads(sys.stdin.read())\n"
    "ident = shared_mcp.identity_from_payload(req['identity'])\n"
    "out = [shared_mcp._handle_mcp(mcp, {'id': i, **m}, ident, 0) for i, m in enumerate(req['msgs'])]\n"
    "sys.stdout.write(json.dumps(out))\n"
)


class Stdio:
    """``Ducky-Backend mcp`` as an agent starts it."""

    def __init__(self, exe: Path, env: dict[str, str]) -> None:
        self.proc = subprocess.Popen([str(exe), "mcp"], env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     text=True, encoding="utf-8")
        self.answers: dict[Any, dict[str, Any]] = {}
        self.cond = threading.Condition()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self) -> None:
        assert self.proc.stdout is not None
        for line in self.proc.stdout:
            msg = json.loads(line)
            if "id" in msg:
                with self.cond:
                    self.answers[msg["id"]] = msg
                    self.cond.notify_all()

    def ask(self, n: int, method: str, params: dict[str, Any]) -> dict[str, Any]:
        assert self.proc.stdin is not None
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": n, "method": method, "params": params}) + "\n")
        self.proc.stdin.flush()
        with self.cond:
            assert self.cond.wait_for(lambda: n in self.answers, 120), f"no answer to {method}"
            return self.answers[n]

    def close(self) -> None:
        if self.proc.stdin is not None:
            self.proc.stdin.close()
        self.proc.wait(timeout=20)
        if self.proc.stdout is not None:
            self.proc.stdout.close()


@pytest.fixture
def both(tmp_path, monkeypatch):
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    # An IDE agent with only its project: the runner's own identity (an agent terminal's
    # workspace folders, its chat) must not reach the agent started here.
    for name in ("UEFN_DUCKY_SHARED_MCP_SLOT", "UEFN_DUCKY_APP_VERSION", "DUCKY_RUN_ID", "DUCKY_CONV_ID", "DUCKY_PROFILE_ID",
                 "DUCKY_DUCKY_NAME", "DUCKY_MODEL", "DUCKY_CODING_AGENT", "DUCKY_GROUP_ID", "DUCKY_LEADER_CONV_ID",
                 "UEFN_VSCODE_WORKSPACE_FOLDERS", "DUCKY_AGENT_HOST_PIPE", "DUCKY_AGENT_HOST_KEY"):
        monkeypatch.delenv(name, raising=False)
    island = tmp_path / "island"
    island.mkdir()
    (island / "notes.txt").write_text("hello from the island\n", encoding="utf-8")
    monkeypatch.setenv("UEFN_DUCKY_PROJECT_ROOT", str(island))
    backend = RustBackend(exe)
    status, reply = backend.request("/__rs/mcp/publish", {"origin": backend.origin})  # mcp::server::start
    assert status == 200 and reply["ok"] is True
    agent = Stdio(exe, dict(os.environ))

    def python(msgs: list[dict[str, Any]]) -> list[Any]:
        req = json.dumps({"identity": {"project_root": str(island)}, "msgs": msgs})
        done = subprocess.run([sys.executable, "-c", PYTHON], cwd=APP, env=dict(os.environ), input=req,
                              capture_output=True, text=True, encoding="utf-8", timeout=600)
        assert done.returncode == 0, done.stderr[-4000:]
        return json.loads(done.stdout)

    yield agent, python
    agent.close()
    backend.close()


# Agent tools only Rust runs (e085b590c): no Python registration to compare with.
RUST_ONLY = {"ducky_accounts", "ducky_delete_plan", "ducky_delete_plan_template", "ducky_edit_agent", "ducky_feedback_card", "ducky_group_remove_member",
             "ducky_move_plan", "ducky_plugin_apply", "ducky_plugin_search", "ducky_set_account"}


def _text(result: dict[str, Any]) -> str:
    return "".join(block.get("text", "") for block in result.get("content", []))


def test_list_and_calls_match_python(both) -> None:
    agent, python = both
    init = agent.ask(0, INIT["method"], INIT["params"])["result"]
    assert init["serverInfo"]["name"] == "uefn-ducky" and init["protocolVersion"] == "2025-06-18"
    calls = [
        {"name": "workspace_read_file", "arguments": {"path": "notes.txt"}},
        {"name": "ducky_get_plan", "arguments": {"chat_id": "chat-1"}},
        {"name": "ducky_get_plan", "arguments": {"chat_id": "chat-1", "outline": True}},
    ]
    msgs = [{"method": "tools/list", "params": {}}] + [{"method": "tools/call", "params": c} for c in calls]
    py = python(msgs)

    rust_list = agent.ask(1, "tools/list", {})["result"]["tools"]
    rust_rows, py_rows = ({t["name"]: t for t in rows} for rows in (rust_list, py[0]["tools"]))
    assert len(py_rows) > 200
    assert not LEFT_OUT_TOOLS & set(rust_rows), "a tool this version leaves out is offered"
    py_rows = {name: row for name, row in py_rows.items() if name not in LEFT_OUT_TOOLS}
    assert sorted(set(rust_rows) - RUST_ONLY) == sorted(py_rows)
    assert RUST_ONLY <= set(rust_rows)
    for name, row in py_rows.items():
        assert rust_rows[name]["inputSchema"] == row["inputSchema"], name

    for n, (call, want) in enumerate(zip(calls, py[1:]), start=2):
        got = agent.ask(n, "tools/call", call)["result"]
        assert (got.get("isError", False), _text(got)) == (want.get("isError", False), _text(want)), (call, _text(got))
    assert "hello from the island" in _text(py[1])

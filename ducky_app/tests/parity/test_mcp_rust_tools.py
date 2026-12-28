"""Rust's MCP server runs the tools in its own table (``tools::table()``) and passes every
other call through to the Python tool server, with Python's gates around its own calls.

The tool server is ``test_mcp_server``'s stand-in on 127.0.0.1: a call it never sees ran in
Rust. The gates' words are compared with Python's own functions.
"""

from __future__ import annotations

import json
import urllib.error
import urllib.request
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from .parity_harness import RustBackend, backend_exe
from .test_mcp_server import CONTRACT, FakeToolServer

INIT = {"jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}}


class CountingToolServer(FakeToolServer):
    """The stand-in, keeping the name of each tool call it was sent."""

    def __init__(self, data_dir: Path) -> None:
        super().__init__(data_dir)
        self.called: list[str] = []

    def _answer(self, msg: dict[str, Any]) -> dict[str, Any]:
        if msg.get("method") == "tools/call":
            self.called.append((msg.get("params") or {}).get("name"))
        return super()._answer(msg)


def _post(url: str, msg: dict[str, Any], headers: dict[str, str]) -> tuple[int, dict[str, Any] | None, str]:
    req = urllib.request.Request(url, data=json.dumps(msg).encode(), headers={"Content-Type": "application/json", **headers})
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            raw = resp.read()
            return resp.status, (json.loads(raw) if raw else None), resp.headers.get("Mcp-Session-Id") or ""
    except urllib.error.HTTPError as err:
        return err.code, None, ""


class Agent:
    """One HTTP session on Rust's ``/mcp`` as ``identity``."""

    def __init__(self, backend: RustBackend, identity: dict[str, Any], token: str = "") -> None:
        self.url = backend.origin + "/mcp"
        self.headers = {"X-Ducky-Identity": json.dumps(identity), "X-Ducky-Mcp-Token": token or backend.mcp_token}
        status, answer, self.sid = _post(self.url, INIT, self.headers)
        assert status == 200 and answer and "result" in answer, answer

    def call(self, n: int, name: str, arguments: dict[str, Any]) -> dict[str, Any]:
        msg = {"jsonrpc": "2.0", "id": n, "method": "tools/call", "params": {"name": name, "arguments": arguments}}
        status, answer, _ = _post(self.url, msg, {**self.headers, "Mcp-Session-Id": self.sid})
        assert status == 200 and answer, status
        return answer["result"]


@pytest.fixture
def setup(tmp_path, monkeypatch):
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    for name in ("UEFN_DUCKY_SHARED_MCP_SLOT", "UEFN_DUCKY_APP_VERSION", "DUCKY_CONV_ID"):
        monkeypatch.delenv(name, raising=False)
    server = CountingToolServer(tmp_path / "UEFN-Ducky")
    backend = RustBackend(exe)
    project = tmp_path / "island"
    project.mkdir()
    (project / "notes.txt").write_text("hello from the island\n", encoding="utf-8")
    yield SimpleNamespace(server=server, backend=backend, project=project, data=tmp_path / "UEFN-Ducky")
    backend.close()
    server.close()


def _text(result: dict[str, Any]) -> str:
    return "".join(block.get("text", "") for block in result.get("content", []))


def test_a_table_tool_runs_in_rust_and_any_other_passes_through(setup) -> None:
    agent = Agent(setup.backend, {"project_root": str(setup.project)})
    read = agent.call(1, "workspace_read_file", {"path": "notes.txt"})
    assert "hello from the island" in _text(read)
    assert "workspace_read_file" not in setup.server.called
    echoed = agent.call(2, "blender_scene_info", {"query": "verse"})
    assert json.loads(_text(echoed)) == {"name": "blender_scene_info", "arguments": {"query": "verse"}}
    assert setup.server.called == ["blender_scene_info"]


def test_an_outside_agent_with_no_checkpoint_is_refused_with_pythons_words(setup) -> None:
    from backend.bridge import call_mode

    with pytest.raises(ValueError) as python:
        call_mode.calling_mode(SimpleNamespace(conv_id="", run_id="", coding_agent="codex"))
    agent = Agent(setup.backend, {"project_root": str(setup.project), "coding_agent": "codex"})
    refused = agent.call(3, "workspace_edit_file", {"path": "notes.txt", "old_text": "hello", "new_text": "bye"})
    assert refused["isError"] is True and _text(refused) == str(python.value)
    assert "hello" in (setup.project / "notes.txt").read_text(encoding="utf-8") and setup.server.called == []


def test_each_modes_block_matches_python(setup) -> None:
    from backend.agent.toolsets.plan_safe import mode_tool_block_reason

    catalog = json.loads(CONTRACT.read_text(encoding="utf-8"))
    names = sorted(set(catalog) & {
        "workspace_read_file", "workspace_read_files", "workspace_git", "workspace_list_dir", "workspace_file_outline",
        "workspace_search", "workspace_find", "workspace_tree", "workspace_write_file", "workspace_edit_file",
        "workspace_multi_edit", "workspace_replace_lines", "changeset_list", "changeset_contents", "changeset_archive",
        "uefn_editor_python_hints", "ping", "get_log", "get_editor_log", "ducky_plan_update_node", "ducky_ask_user"})
    assert len(names) >= 19
    for mode in ("agent", "ask", "plan", "yolo"):
        for name in names:
            status, reply = setup.backend.request("/__rs/mcp/gate", {"mode": mode, "name": name})
            assert status == 200
            assert (reply["refusal"] or "") == mode_tool_block_reason(mode, name, {}, catalog), (mode, name)


def test_a_published_mcp_answers_only_its_token(setup) -> None:
    status, reply = setup.backend.request("/__rs/mcp/publish", {"origin": setup.backend.origin})
    assert status == 200 and reply["ok"] is True
    state = json.loads((setup.data / "rust_mcp.json").read_text(encoding="utf-8"))
    assert state["url"] == setup.backend.origin + "/mcp" and state["token"]
    assert 0 < state["frames"] < 65536  # the app's own channel, where a relay goes
    status, _, _ = _post(state["url"], INIT, {})
    assert status == 403
    agent = Agent(setup.backend, {"project_root": str(setup.project)}, token=state["token"])
    assert "hello from the island" in _text(agent.call(4, "workspace_read_file", {"path": "notes.txt"}))

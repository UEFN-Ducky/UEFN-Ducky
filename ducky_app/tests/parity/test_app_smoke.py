"""The app as a person runs it: the Rust backend with the real plugin host, and a coding
agent plugin installed. 1.2.534 shipped with every piece's own tests green while a Claude
Code chat answered "No LLM provider" and no tool server ever started; these fail on that."""

from __future__ import annotations

import json
import sys
import time
from pathlib import Path

import pytest

from backend.store.repos import chats

APP = Path(__file__).resolve().parents[2]
REPLY = "hello from the fake CLI"

PLUGIN = {
    "id": "fake-cli",
    "kind": "plugin",
    "version": "1.0.0",
    "label": "Fake CLI",
    "min_app_version": "1.0.0",
    "default_enabled": True,
    "contributes": {"llm.coding_agents": [{"id": "claude_code", "label": "Claude Code"}]},
}
BACKEND = f'''
from types import SimpleNamespace

from backend.agent.coding_agents.base import CodingAgentLaunchResult


class Adapter:
    label = "Claude Code"
    capabilities = SimpleNamespace(resume=False, supported_modes=("agent",))

    def detect(self, *_a, **_kw):
        return SimpleNamespace(available=True, status="ok", version="1")

    def launch(self, **_kw):
        return CodingAgentLaunchResult(ok=True, effective_mode="agent", reply_text={REPLY!r}, blocks=[])


def register(api):
    api.register_coding_agent("claude_code", Adapter)
'''


@pytest.fixture
def app_env(tmp_path, monkeypatch):
    """The plugin host is this repo's Python, started with the backend, with the plugin above."""
    plugin = tmp_path / "UEFN-Ducky" / "uefn_plugins" / "fake-cli"
    (plugin / "backend").mkdir(parents=True)
    (plugin / "plugin.json").write_text(json.dumps(PLUGIN), encoding="utf-8")
    (plugin / "backend" / "__init__.py").write_text(BACKEND, encoding="utf-8")
    monkeypatch.setenv("DUCKY_PLUGIN_PYTHON", sys.executable)
    monkeypatch.setenv("DUCKY_APP_DIR", str(APP))
    monkeypatch.setenv("DUCKY_PLUGIN_HOST", "rust")
    return tmp_path


def _wait(check, seconds: float, what: str):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        got = check()
        if got:
            return got
        time.sleep(0.25)
    raise AssertionError(f"timed out after {seconds:.0f}s waiting for {what}")


def _replies(cid: str) -> list[str]:
    from frontend.ui_web.chats import saves

    saves.flush_chat_saves(cid)
    rows = (chats.conv_get(cid, with_messages=True) or {}).get("messages") or []
    return [str(m.get("text") or m.get("content") or "") for m in rows if m.get("role") == "assistant"]


def test_a_claude_code_chat_answers(app_env, rust_store) -> None:
    from frontend.ui_web.chats import store

    store._repo()
    chats.conv_save("_no_project", {"id": "cc", "title": "cc", "folder_id": "", "created": 1.0, "updated": 2.0,
                                     "sort_order": 1.0, "coding_agent": "claude_code", "model": "claude-opus-5-5",
                                     "provider": ""}, messages=[])
    status, sent = rust_store.call("send_message", "cc", "hi", "agent", "claude-opus-5-5")
    assert status == 200 and sent.get("ok"), sent
    replies = _wait(lambda: [r for r in _replies("cc") if r.strip()], 90, "the coding agent's reply")
    assert REPLY in replies[-1], replies
    assert not any("No LLM provider" in r for r in replies), replies


FIRST_SCREEN = ("get_settings", "list_all_conversations", "list_agent_profiles", "list_coding_agents")


def test_the_first_screen_answers_fast(app_env, rust_store) -> None:
    # 1.2.534: the sidebar sat empty for 30 s while these waited on the plugin host.
    slow = {}
    for method in FIRST_SCREEN:
        start = time.monotonic()
        status, answer = rust_store.call(method)
        took = time.monotonic() - start
        assert status == 200, (method, answer)
        if took > 5:
            slow[method] = round(took, 1)
    assert not slow, slow


def test_the_tool_server_starts_with_the_app(app_env, rust_store) -> None:
    # Ducky-Backend's MCP passes every tool it doesn't run itself to this server
    # (mcp/passthrough.rs); without shared_mcp.json those tools have nowhere to go.
    rust_store.request("/__rs/health")
    shared = app_env / "UEFN-Ducky" / "shared_mcp.json"
    _wait(shared.is_file, 90, f"{shared.name} from the tool server")
    from backend.bridge import shared_mcp

    assert json.loads(shared.read_text(encoding="utf-8")).get("port"), shared.read_text(encoding="utf-8")
    _wait(shared_mcp._daemon_answers, 30, "the tool server to answer a hello")


# The UEFN tools Rust leaves to Python (tools/core/listener.rs): with no UEFN open they must
# answer from Python's tool server, never "unknown tool" or "tool server not running".
PYTHON_TOOLS = ("execute_python", "listener_command", "reload_listener")


def test_tools_rust_leaves_to_python_answer(app_env, rust_store) -> None:
    import os

    from .parity_harness import backend_exe
    from .test_mcp_stdio import INIT, Stdio, _text

    _wait((app_env / "UEFN-Ducky" / "shared_mcp.json").is_file, 90, "the tool server")
    status, reply = rust_store.request("/__rs/mcp/publish", {"origin": rust_store.origin})
    assert status == 200 and reply["ok"] is True, reply
    agent = Stdio(backend_exe(), dict(os.environ))
    try:
        agent.ask(0, INIT["method"], INIT["params"])
        args = {"execute_python": {"code": "print(1)"}, "listener_command": {"command": "ping"}}
        for n, name in enumerate(PYTHON_TOOLS, start=1):
            text = _text(agent.ask(n, "tools/call", {"name": name, "arguments": args.get(name, {})})["result"])
            assert "listener offline" in text, (name, text)  # Python's own answer with no UEFN
    finally:
        agent.close()

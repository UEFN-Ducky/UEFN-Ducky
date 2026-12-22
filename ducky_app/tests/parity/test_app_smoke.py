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


def _claude_chat(cid: str) -> None:
    from frontend.ui_web.chats import store

    store._repo()
    chats.conv_save("_no_project", {"id": cid, "title": cid, "folder_id": "", "created": 1.0, "updated": 2.0,
                                     "sort_order": 1.0, "coding_agent": "claude_code", "model": "claude-opus-5-5",
                                     "provider": ""}, messages=[])


def test_a_claude_code_chat_answers(app_env, rust_store) -> None:
    _claude_chat("cc")
    # Two lines: long enough for the skill hint's search, whose numpy import deadlocked the
    # plugin host against its other threads' DLL loads (a one-word "hi" never searched).
    status, sent = rust_store.call("send_message", "cc", "line one\nline two", "agent", "claude-opus-5-5")
    assert status == 200 and sent.get("ok"), sent
    replies = _wait(lambda: [r for r in _replies("cc") if r.strip()], 90, "the coding agent's reply")
    assert REPLY in replies[-1], replies
    assert not any("No LLM provider" in r for r in replies), replies


def test_mail_wakes_an_idle_agent_and_its_sender_hears_back(app_env, rust_store) -> None:
    # 1.2.534: agent_send queued mail that no Rust code ever delivered; teams never started.
    _claude_chat("mail-lead")
    _claude_chat("mail-member")
    status, sent = rust_store.call("agent_send", "mail-lead", "mail-member", "Build the door", True, "")
    assert status == 200 and sent["ok"], sent
    try:
        replies = _wait(lambda: [r for r in _replies("mail-member") if r.strip()], 90, "the member's turn on its mail")
    except AssertionError as e:
        rows = (chats.conv_get("mail-member", with_messages=True) or {}).get("messages") or []
        running = rust_store.call("list_running_agents")
        raise AssertionError(f"{e}; running: {running}; mail: {rust_store.call('agent_broker_call', 'stats', [])}; rows: {rows}") from None
    assert REPLY in replies[-1], replies
    from frontend.ui_web.chats import saves

    saves.flush_chat_saves("mail-member")
    rows = (chats.conv_get("mail-member", with_messages=True) or {}).get("messages") or []
    asked = [str(m.get("text") or m.get("content")) for m in rows if m.get("role") == "user"]
    assert any("Build the door" in t and "A reply is expected" in t for t in asked), asked
    # The member ended without ducky_agent_send: the lead is told, as its own next turn.
    _wait(lambda: [r for r in _replies("mail-lead") if r.strip()], 90, "the lead's turn on the notice")
    rows = (chats.conv_get("mail-lead", with_messages=True) or {}).get("messages") or []
    told = [str(m.get("text") or m.get("content")) for m in rows if m.get("role") == "user"]
    assert any("finished its turn without replying" in t for t in told), told


def test_a_chat_stopped_by_an_update_continues_in_the_new_version(app_env, rust_store) -> None:
    # The switch stops running chats and lists them in handover.json; the new version's
    # first status poll must continue each one (Python did, 1.2.534's Rust never read it).
    _claude_chat("upd")
    chats.conv_save("_no_project", chats.conv_get("upd"), messages=[{"role": "user", "text": "Build the gate"}])
    versions = app_env / "UEFN-Ducky" / "versions"
    versions.mkdir(parents=True, exist_ok=True)
    handover = {"hidden": False, "from": "1.0.0", "at": time.time(), "chats": [{"conv_id": "upd", "mode": "agent"}]}
    (versions / "handover.json").write_text(json.dumps(handover), encoding="utf-8")
    status, answer = rust_store.call("get_auto_update_status")
    assert status == 200, answer
    replies = _wait(lambda: [r for r in _replies("upd") if r.strip()], 90, "the stopped chat to continue")
    assert REPLY in replies[-1], replies
    assert "chats" not in json.loads((versions / "handover.json").read_text(encoding="utf-8"))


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


def test_tools_rust_leaves_to_python_answer(uefn_closed, app_env, rust_store) -> None:
    import os

    from .parity_harness import backend_exe
    from .test_mcp_stdio import INIT, Stdio, _text

    _wait((app_env / "UEFN-Ducky" / "shared_mcp.json").is_file, 90, "the tool server")
    # As the app publishes its /mcp for stdio agents (mcp::server::publish). Under the tests' own
    # data folder it does not, and the shipped app has no /__rs probe to ask it to.
    state = {"url": f"{rust_store.origin}/mcp", "token": rust_store.mcp_token, "pid": rust_store.proc.pid}
    (app_env / "UEFN-Ducky" / "rust_mcp.json").write_text(json.dumps(state), encoding="utf-8")
    agent = Stdio(backend_exe(), dict(os.environ))
    try:
        agent.ask(0, INIT["method"], INIT["params"])
        args = {"execute_python": {"code": "print(1)"}, "listener_command": {"command": "ping"}}
        for n, name in enumerate(PYTHON_TOOLS, start=1):
            text = _text(agent.ask(n, "tools/call", {"name": name, "arguments": args.get(name, {})})["result"])
            assert "listener offline" in text, (name, text)  # Python's own answer with no UEFN
    finally:
        agent.close()

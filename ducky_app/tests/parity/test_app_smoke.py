"""The app as a person runs it: the Rust backend with the real plugin host, and a coding
agent plugin installed. 1.2.534 shipped with every piece's own tests green while a Claude
Code chat answered "No LLM provider" and no tool server ever started; these fail on that."""

from __future__ import annotations

import json
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from backend.store.repos import chats

APP = Path(__file__).resolve().parents[2]
REPLY = "hello from the fake CLI"
LISTEN = "wait for what I write next"  # the fake CLI works until the person writes again
SEND = "look both up"  # the fake CLI sends two quick helpers, and waits for one until the person writes
ANSWER_FIRST = "\n\n[Ducky: this message interrupts your job."  # steer.rs says it to an agent that takes user messages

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
import os
import queue
from pathlib import Path
from types import SimpleNamespace

from backend.agent.coding_agents.base import CodingAgentLaunchResult

WROTE = queue.Queue()
STOPPED = queue.Queue()


class Adapter:
    label = "Claude Code"
    capabilities = SimpleNamespace(resume=False, supported_modes=("agent",))

    def detect(self, *_a, **_kw):
        return SimpleNamespace(available=True, status="ok", version="1")

    def send_user_message(self, conv_id, steer_id, text):
        WROTE.put((steer_id, text))
        return True

    def stop_helper(self, conv_id, helper_id):
        STOPPED.put(helper_id)
        return True

    def with_helpers(self, push):
        blocks = {{}}

        def tell(hid, state, status, answer=""):
            helper = {{"id": hid, "call_id": "c-" + hid, "task": "Look up " + hid, "state": state, "answer": answer}}
            call = {{"id": "c-" + hid, "name": "Agent", "arguments": {{}}, "status": status}}
            push({{"type": "helper", "helper": helper, "tool": {{**call, "result": answer}}}})
            result = {{"ok": status == "success", "data": answer, "hint": ""}}
            blocks[hid] = {{"type": "tool_call", **call, "result": result, "helper": helper}}

        tell("h1", "working", "pending")
        tell("h2", "working", "pending")
        tell(STOPPED.get(timeout=60), "stopped", "cancelled")
        steer_id, text = WROTE.get(timeout=60)
        push({{"type": "user_steered", "steer_id": steer_id, "text": text}})
        tell("h1", "done", "success", "by the harbour")
        return CodingAgentLaunchResult(ok=True, effective_mode="agent", reply_text="heard: " + text, blocks=list(blocks.values()))

    def launch(self, *, prompt, push, **_kw):
        if {SEND!r} in prompt:
            return self.with_helpers(push)
        if {LISTEN!r} not in prompt:
            return CodingAgentLaunchResult(ok=True, effective_mode="agent", reply_text={REPLY!r}, blocks=[])
        Path(os.environ["LOCALAPPDATA"], "listening").touch()
        steer_id, text = WROTE.get(timeout=60)
        push({{"type": "user_steered", "steer_id": steer_id, "text": text}})
        return CodingAgentLaunchResult(ok=True, effective_mode="agent", reply_text="heard: " + text,
                                       blocks=[{{"type": "user", "text": text, "after": ""}}])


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


def test_a_message_sent_while_the_agent_works_is_the_persons_own_and_no_tool_result(app_env, rust_store) -> None:
    # Dec 22 2026: it was pasted into the next tool result, where Claude took the person's words
    # for a prompt injection and ignored them.
    from .test_mcp_rust_tools import Agent, _text

    _claude_chat("mid")
    asked = "how long until it is done?"
    assert rust_store.call("send_message", "mid", LISTEN, "agent", "claude-opus-5-5")[0] == 200
    _wait((app_env / "listening").is_file, 90, "the agent's turn")
    status, sent = rust_store.call("send_message", "mid", asked, "agent", "claude-opus-5-5")
    assert status == 200 and sent["result"].get("queued"), sent
    island = app_env / "island"
    island.mkdir()
    (island / "notes.txt").write_text("the file's own words", encoding="utf-8")
    agent = Agent(rust_store, {"conv_id": "mid", "project_root": str(island)})
    read = _text(agent.call(1, "workspace_read_file", {"path": "notes.txt"}))
    assert "the file's own words" in read and asked not in read, read
    assert rust_store.call("wait_for_agent_idle", "mid", 60)[1]["result"] is True
    # Heard once: a message the agent never confirmed would run again as the next turn.
    # Ducky's word beside it is for the agent: the chat below keeps only what the person wrote.
    [heard] = _replies("mid")
    assert heard.startswith(f"heard: {asked}{ANSWER_FIRST}"), heard
    rows = chats.conv_get("mid", with_messages=True)["messages"]
    assert [m["role"] for m in rows] == ["user", "assistant"], rows
    assert [b["text"] for b in rows[-1]["blocks"] if b.get("type") == "user"] == [asked], rows[-1]


def test_a_leads_urgent_message_reaches_its_working_member_and_stays_in_its_sub_plan(app_env, rust_store) -> None:
    from backend.store.repos import plans

    from .test_mcp_rust_tools import Agent, _text

    _claude_chat("boss")
    _claude_chat("seat")
    roster = [{"member_conv_id": "boss"}, {"member_conv_id": "seat"}]
    chats.conv_save("_no_project", {"id": "crew", "title": "Crew", "folder_id": "", "created": 1.0, "updated": 2.0, "sort_order": 1.0,
                                     "is_group": True, "leader_conv_id": "boss", "group_members": roster}, messages=[])
    chats.conv_save("_no_project", {**chats.conv_get("seat"), "parent_conv_id": "crew"}, messages=[])
    assert rust_store.call("send_message", "seat", LISTEN, "agent", "claude-opus-5-5")[0] == 200
    _wait((app_env / "listening").is_file, 90, "the member's turn")
    step = {"id": "a", "content": "First", "status": "pending", "kind": "step", "body_markdown": "", "children": []}
    section = {"id": "s", "content": "Build", "status": "pending", "kind": "subplan", "body_markdown": "Use folder A.", "assignee": "seat",
               "children": [step]}
    plans.plan_put("_no_project", "boss", "project", {
        "id": "p1", "kind": "project", "chat_id": "boss", "title": "Ship", "overview": "", "body_markdown": "", "status": "open",
        "created_at": time.time(), "updated_at": time.time(), "template_id": None, "nodes": [section]})
    island = app_env / "island"
    island.mkdir()
    (island / "notes.txt").write_text("the file's own words", encoding="utf-8")
    # The member's next tool call is where it gets it; the lead's call waits for that.
    seat = Agent(rust_store, {"conv_id": "seat", "project_root": str(island)})
    boss = Agent(rust_store, {"conv_id": "boss", "project_root": str(island)})
    order = "Wrong folder: use B."
    with ThreadPoolExecutor(1) as pool:
        sending = pool.submit(boss.call, 1, "ducky_agent_send", {"to": "seat", "message": order, "urgent": True})
        time.sleep(3)
        read = _text(seat.call(1, "workspace_read_file", {"path": "notes.txt"}))
        sent = json.loads(sending.result(timeout=60)["content"][0]["text"])  # the plan's tick line comes after it
    assert "the file's own words" in read and order not in read, read
    assert (sent["status"], sent["read"], sent["kept_in_plan"]) == ("sent", True, True), sent
    _wait(lambda: any(_replies("seat")[:1]), 60, "the member's reply")  # its row can stand before its text
    heard = _replies("seat")[0]
    assert heard.startswith("heard: [ducky:agent-message] from boss (chat boss) [claude_code]"), heard
    assert "Urgent, from your group leader" in heard and heard.endswith(order), heard
    body = plans.plan_get("_no_project", "boss")["nodes"][0]["body_markdown"]
    assert body.startswith("**From your lead, ") and order in body and body.endswith("Use folder A."), body


def test_an_agents_quick_helpers_show_while_they_work_and_one_can_be_stopped(app_env, rust_store) -> None:
    def states() -> list[str]:
        return [helper["state"] for helper in rust_store.call("list_helpers")[1]["result"].get("qh", [])]

    _claude_chat("qh")
    assert states() == []
    assert rust_store.call("send_message", "qh", SEND, "agent", "claude-opus-5-5")[0] == 200
    _wait(lambda: states() == ["working", "working"], 90, "both helpers")
    assert rust_store.call("stop_helper", "qh", "h2")[1]["result"] == {"ok": True}
    _wait(lambda: states() == ["working", "stopped"], 30, "the one to stop")
    # The agent waits for the other one, so no tool call of its own can bring it the message.
    asked = "and where is the ship?"
    assert rust_store.call("send_message", "qh", asked, "agent", "claude-opus-5-5")[1]["result"].get("queued")
    assert rust_store.call("wait_for_agent_idle", "qh", 60)[1]["result"] is True
    [heard] = _replies("qh")
    assert states() == [] and heard.startswith(f"heard: {asked}{ANSWER_FIRST}"), heard
    blocks = chats.conv_get("qh", with_messages=True)["messages"][-1]["blocks"]
    kept = [(b["helper"]["id"], b["helper"]["state"], b["helper"]["answer"]) for b in blocks if b["type"] == "tool_call"]
    assert kept == [("h1", "done", "by the harbour"), ("h2", "stopped", "")] and [b["text"] for b in blocks if b["type"] == "user"] == [asked], blocks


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


def _read_json(path: Path) -> dict:
    """{} while the file is missing or its writer still holds it (Windows then denies the read)."""
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}


def test_the_tool_server_starts_with_the_app(app_env, rust_store) -> None:
    # Ducky-Backend's MCP passes every tool it doesn't run itself to this server
    # (mcp/passthrough.rs); without shared_mcp.json those tools have nowhere to go.
    rust_store.request("/__rs/health")
    shared = app_env / "UEFN-Ducky" / "shared_mcp.json"
    _wait(lambda: _read_json(shared).get("port"), 90, f"a port in {shared.name} from the tool server")
    from backend.bridge import shared_mcp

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

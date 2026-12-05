"""``panel_chats/send.rs`` and ``conversations.rs`` against Python on what the Rust turn
API made possible: a send's files and Continue on the chat's row, the Default Model a chat
takes and the "not connected" refusal, the welcome ducky, a chat made for an unknown
project, the tool deny-list and the skill index a chat keeps. Temp app data only (the
``rust_store`` fixture); skips until the backend serves these methods."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from backend.store.repos import chats

from .test_panel_chats_conversations import _scrub
from .test_panel_chats_send import _flush, _seed, _skip_unless

_TOOL_FIELDS = ("builtin_toolsets", "mcp_plugins", "uefn_plugins", "skill_snapshot", "disabled_packs")
_HOSTED = {"api_backends": ["hosted"], "fallbacks": [{"provider": "hosted", "model": "hosted-ai", "visible": True}]}


def _rows(cid: str) -> list:
    """The chat's rows with text, as (role, text, file names)."""
    _flush(cid)
    rows = (chats.conv_get(cid, with_messages=True) or {}).get("messages") or []
    return [(m.get("role"), m.get("text") or m.get("content"), [a.get("name") for a in m.get("attachments") or []])
            for m in rows if (m.get("text") or m.get("content"))]


def _doc(cid: str, fields) -> dict:
    _flush(cid)
    doc = chats.conv_get(cid, with_messages=False) or {}
    return {name: doc.get(name) for name in fields}


def _probe(rust_store, function: str, body: dict) -> None:
    status, reply = rust_store.request(f"/__rs/panel_chats/{function}", body)
    assert status == 200 and reply == {"ok": True, "result": True}, reply


@pytest.fixture
def done_model():
    """A fake model whose every step ends the turn at once."""

    class Model(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802
            self.rfile.read(int(self.headers.get("Content-Length") or 0))
            body = json.dumps({"kind": "done"}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/x-ndjson")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{server.server_address[1]}/"
    server.shutdown()
    server.server_close()


@pytest.fixture
def quick_turns(monkeypatch):
    """Python's send runs for real up to its turn loop, which ends at once."""
    from backend.bridge import status
    from backend.uefn_plugins.plugin_host import gateways
    from frontend.ui_web.agent_turns import routing

    async def loop(conv, content, history, *, session, **kwargs):
        return None

    monkeypatch.setattr(routing, "_run_agent_loop", loop)
    monkeypatch.setattr(gateways, "resolve_gateway_credential", lambda provider: "key")
    monkeypatch.setattr(status, "fetch_listener_status", lambda *a, **kw: {"online": False})


def test_a_sends_files_and_continue_store_alike(rust_store, python, done_model, quick_turns) -> None:
    _skip_unless(rust_store, "continue_interrupted", "nope", "agent", "")
    files = [{"kind": "file", "name": "notes.txt", "text": "hello"}]
    stopped = [{"role": "user", "content": "go", "text": "go", "ts": 1.0},
               {"role": "assistant", "content": "half", "incomplete": True, "error": "Stopped", "ts": 2.0}]

    def run(call) -> list:
        _seed("files", messages=[], model="m")
        _seed("cont", messages=list(stopped), model="m")
        _seed("empty", messages=[], model="m")
        sent = call("send_message", "files", "read this", "agent", "m", "", files)
        call("wait_for_agent_idle", "files", 5.0)
        resumed = call("continue_interrupted", "cont", "agent", "m")
        call("wait_for_agent_idle", "cont", 5.0)
        nothing = call("continue_interrupted", "empty", "agent", "m")
        return _scrub([sent, _rows("files"), resumed, _rows("cont"), nothing, _rows("empty")])

    _probe(rust_store, "fake_provider", {"url": done_model})
    try:
        theirs, ours = run(python.call), run(rust_store.call)
    finally:
        _probe(rust_store, "fake_provider", {"url": ""})
    assert ours == theirs
    assert theirs[1][0] == ["user", "read this", ["notes.txt"]]
    assert theirs[3] == [["user", "go", []], ["assistant", "half", []]]  # no new person's row, the reply kept


def test_a_chat_takes_the_default_model_then_hears_its_gateway_is_off(rust_store, python, monkeypatch) -> None:
    _skip_unless(rust_store, "held_for_model", "nope")
    from frontend import favorite_models as fm

    hosted = fm.ResolveOk(coding_agent="ducky", model="hosted-ai", provider="hosted",
                          selection=fm.FavoriteSelection(backend="hosted", model_id="hosted-ai"))
    monkeypatch.setattr(fm, "fallback_selection", lambda: hosted)

    def run(call, cid: str) -> list:
        _seed(cid, messages=[])
        answer = call("send_message", cid, "hello", "agent", "")
        return [answer, call("held_for_model", cid), _doc(cid, ("model", "provider", "coding_agent")), _rows(cid)]

    _probe(rust_store, "fake_catalog", {"catalog": _HOSTED})
    try:
        theirs, ours = run(python.call, "adopt-py"), run(rust_store.call, "adopt-rs")
    finally:
        _probe(rust_store, "fake_catalog", {"catalog": None})
    assert ours == theirs
    assert theirs[0] == (200, {"ok": True, "result": {"run_id": ""}})
    assert theirs[2] == {"model": "hosted-ai", "provider": "hosted", "coding_agent": "ducky"}


def test_the_welcome_ducky_is_made_alike(rust_store, python) -> None:
    _skip_unless(rust_store, "finish_first_run_setup")
    from frontend.settings import PanelSettings

    def run(call) -> list:
        settings = PanelSettings.load()
        settings.first_run_setup, settings.welcome_ducky_offered = "open", False
        settings.save()
        made = call("finish_first_run_setup")
        touring = PanelSettings.load().first_run_setup
        again = call("finish_first_run_setup")  # closes the setup for good
        cid = (made[1].get("result") or {}).get("id", "")
        _flush(cid)
        rows = (chats.conv_get(cid, with_messages=True) or {}).get("messages") or []
        kept = [(m.get("role"), m.get("content"), m.get("tours")) for m in rows]
        after = PanelSettings.load()
        return _scrub([made, again, kept, touring, after.first_run_setup, bool(after.welcome_ducky_offered)])

    python.call("get_conversation_skills", "")  # the shipped packs, seeded before both runs
    theirs, ours = run(python.call), run(rust_store.call)
    assert ours == theirs
    assert theirs[0][1]["result"]["created"] is True and theirs[1][1]["result"] == {"ok": True, "created": False}
    assert theirs[3] == "tour:0:ID" and theirs[4] == "done"


def test_a_chats_project_tools_and_skills_store_alike(rust_store, python) -> None:
    _skip_unless(rust_store, "create_conversation", "", None, None, {"project_slug": "no-such-project"})

    def run(call) -> list:
        refused = call("create_conversation", "", None, None, {"project_slug": "no-such-project"})
        status, body = call("create_conversation", "", None, None, {"disabled_tool_ids": ["web", "nope"], "disabled_packs": ["verse"]})
        cid = body["result"]["id"]
        made = _doc(cid, _TOOL_FIELDS)
        call("apply_ducky_config", cid, {"disabled_tool_ids": []})
        cleared = _doc(cid, _TOOL_FIELDS)
        call("set_conversation_skill_selection", cid, ["uefn"], {"uefn": ["core"]})
        picked = _doc(cid, _TOOL_FIELDS)
        return _scrub([refused, status, made, cleared, picked])

    python.call("get_conversation_skills", "")  # the shipped packs, seeded before both runs
    theirs, ours = run(python.call), run(rust_store.call)
    assert ours == theirs
    assert theirs[0][1]["ok"] is False and "no-such-project" in theirs[0][1]["error"]
    assert theirs[2]["skill_snapshot"] and theirs[4]["skill_snapshot"]

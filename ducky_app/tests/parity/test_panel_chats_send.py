"""``panel_chats/send.rs`` and ``conversations.rs`` against ``panel_chats/send.py`` and
``conversations.py``: muting, Restart from here, and a send -> steer -> Stop script answer
and store alike. Rust's turn streams from a fake model on 127.0.0.1 that holds its answer
until the Stop; Python's turn loop is a stand-in that waits for its Stop the same way.
Skips until the backend serves these methods."""

from __future__ import annotations

import asyncio
import json
import re
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

# Imported before any test runs: test_agent_cli_runner puts a stand-in in ``chats.saves``, and a
# panel first imported meanwhile keeps that stand-in, so Python's rewind saved nothing.
import frontend.ui_web.panel_api  # noqa: F401
from backend.store.repos import chats

_LIST = "_no_project"
_STEP = 2**32
_UUID = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")
_MUTE = [("hub", True), ("hub", False), ("chat", 1), ("chat", ""), ("nope", True), ("", True)]
_ROWS = [
    {"role": "user", "content": "first", "text": "first", "ts": 1.0},
    {"role": "assistant", "content": "one", "ts": 2.0},
    {"role": "user", "content": "second", "text": "second", "ts": 3.0},
    {"role": "assistant", "content": "two", "ts": 4.0},
]
# (row_id, text): the second user message cut, then each refusal.
_REWINDS = [(2 * _STEP, "second"), (2 * _STEP + 1, "second"), (_STEP, "one"), (2 * _STEP, "changed"),
            (9 * _STEP, ""), ("x", "first"), (None, "first"), (0, " first ")]


def _flush(cid: str = "") -> None:
    from frontend.ui_web.chats import saves

    saves.flush_chat_saves(cid) if cid else saves.flush_chat_saves()


def _seed(cid: str, *, group: bool = False, messages: list | None = None, model: str = "") -> None:
    from frontend.ui_web.chats import store

    store._repo()
    chat = {"id": cid, "title": cid, "folder_id": "", "created": 1.0, "updated": 2.0, "sort_order": 1.0,
            "is_group": group, "model": model, "provider": "fake" if model else ""}
    chats.conv_save(_LIST, chat, messages=messages)


def _skip_unless(rust_store, method: str, *args) -> None:
    status, _ = rust_store.call(method, *args)
    if status == 404:
        pytest.skip(f"Ducky-Backend does not serve {method} yet")


def test_muting_answers_alike(rust_store, python) -> None:
    _skip_unless(rust_store, "set_muted", "nope", True)

    def run(call) -> list:
        _seed("hub", group=True)
        _seed("chat")
        out = []
        for cid, muted in _MUTE:
            answer = call("set_muted", cid, muted)
            _flush(cid)
            out.append((cid, muted, answer, (chats.conv_get(cid, with_messages=False) or {}).get("muted")))
        return out

    theirs, ours = run(python.call), run(rust_store.call)
    assert ours == theirs
    assert [row[3] for row in theirs] == [True, False, True, False, None, None]


def test_restart_from_here_cuts_alike(rust_store, python) -> None:
    _skip_unless(rust_store, "rewind_to_message", "nope", 0, "")

    def run(call) -> list:
        out = []
        for row_id, text in _REWINDS:
            _seed("rw", messages=list(_ROWS), model="m")
            answer = call("rewind_to_message", "rw", row_id, text)
            _flush("rw")
            kept = [m["content"] for m in (chats.conv_get("rw", with_messages=True) or {}).get("messages") or []]
            out.append((row_id, text, answer, kept))
        out.append(call("rewind_to_message", "nope", 0, ""))
        return out

    theirs, ours = run(python.call), run(rust_store.call)
    assert ours == theirs
    assert theirs[0][2:] == ((200, {"ok": True, "result": {"ok": True, "kept": 2}}), ["first", "one"])


@pytest.fixture
def held_model():
    """A fake model whose every step waits until ``release`` is set (the Stop's stand-in)."""
    release = threading.Event()

    class Model(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802
            self.rfile.read(int(self.headers.get("Content-Length") or 0))
            release.wait(30)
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
    release.set()
    server.shutdown()
    server.server_close()


@pytest.fixture
def python_turns(monkeypatch):
    """Python's send runs for real up to its turn loop; the loop waits for its Stop."""
    from backend.bridge import status
    from backend.uefn_plugins.plugin_host import gateways
    from frontend.ui_web.agent_turns import routing

    async def loop(conv, content, history, *, session, **kwargs):
        while not session._cancel.is_set():
            await asyncio.sleep(0.02)

    monkeypatch.setattr(routing, "_run_agent_loop", loop)
    monkeypatch.setattr(gateways, "resolve_gateway_credential", lambda provider: "key")
    monkeypatch.setattr(status, "fetch_listener_status", lambda *a, **kw: {"online": False})


def _send_script(call) -> list:
    _seed("live", model="m")
    steps = [
        ("send_message", "live", "Do the thing", "agent", "m"),
        ("list_running_agents",),
        ("steer_message", "live", "s1", "and this"),
        ("send_message", "live", "one more", "agent", "m"),  # into the running turn: queued
        ("cancel_agent", "live"),
        ("wait_for_agent_idle", "live", 5.0),
        ("list_running_agents",),
        ("steer_message", "live", "s2", "too late"),
        ("held_for_model", "live"),
        ("cancel_agent", "live"),
    ]
    out = []
    for method, *args in steps:
        out.append((method, json.loads(_UUID.sub("RUN", json.dumps(call(method, *args))))))
    _flush("live")
    rows = [(m["role"], m.get("text") or m.get("content")) for m in (chats.conv_get("live", with_messages=True) or {}).get("messages") or []]
    return out + [rows[:1]]


def test_send_steer_and_stop_answer_alike(rust_store, python, held_model, python_turns) -> None:
    _skip_unless(rust_store, "list_running_agents")
    status, reply = rust_store.request("/__rs/panel_chats/fake_provider", {"url": held_model})
    assert status == 200 and reply == {"ok": True, "result": True}
    try:
        theirs = _send_script(python.call)
        ours = _send_script(rust_store.call)
    finally:
        rust_store.request("/__rs/panel_chats/fake_provider", {"url": ""})
    assert ours == theirs
    assert theirs[0] == ("send_message", [200, {"ok": True, "result": {"run_id": "RUN"}}])
    assert theirs[1] == ("list_running_agents", [200, {"ok": True, "result": ["live"]}])
    assert theirs[-1] == [("user", "Do the thing")]


def test_a_chat_with_no_model_holds_the_send(rust_store, python) -> None:
    _skip_unless(rust_store, "held_for_model", "nope")

    def run(call) -> list:
        _seed("bare")
        return [call("send_message", "bare", "hello", "agent", ""), call("held_for_model", "bare"),
                call("run_held_messages", "bare", "default"), call("held_for_model", "bare")]

    theirs, ours = run(python.call), run(rust_store.call)
    assert ours == theirs
    assert theirs[0] == (200, {"ok": True, "result": {"run_id": "", "held_for_model": "1"}})

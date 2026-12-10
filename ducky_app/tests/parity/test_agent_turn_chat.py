"""A chat's turn on the Rust runner saves the rows and pushes the events Python's turn does:
the person's message, then the run's reply row, for a text-only turn and one with a tool
call. Rust's turn streams from a fake provider on 127.0.0.1; Python's loop
(`run._run_agent_loop`) is fed the same turn events."""

from __future__ import annotations

import asyncio
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace

import pytest

from frontend.ui_web.agent_turns import run, state

_STEPS = {
    "text": [[{"kind": "text_delta", "text": "Hello."}, {"kind": "done", "usage": {"input_tokens": 4, "output_tokens": 1}}]],
    "tool": [
        [{"kind": "text_delta", "text": "Looking."},
         {"kind": "tool_calls", "tool_calls": [{"id": "a", "name": "ping", "arguments": {"x": 1}}], "usage": {"input_tokens": 9, "output_tokens": 2}}],
        [{"kind": "text_delta", "text": "Done."}, {"kind": "done", "usage": {"input_tokens": 12, "output_tokens": 1}}],
    ],
}
_RESULTS = {"ping": [{"ok": True, "data": "pong", "duration_ms": 2}]}
_TOOLS = [{"name": "ping", "description": "Ping.", "inputSchema": {"type": "object", "properties": {"x": {"type": "integer"}}}}]
# What run._run_agent_loop pushes that the Rust turn's push (`push::to_push`) covers.
_SHOWN = {"status", "thinking", "text_delta", "tool", "tool_done", "error", "assistant_done"}


def _plain(value):
    if isinstance(value, dict):
        return {k: _plain(v) for k, v in value.items() if k not in ("ts", "started")}
    if isinstance(value, list):
        return [_plain(v) for v in value]
    return value


@pytest.fixture
def fake_provider():
    """Each POST is one step: it gets that step's events, one JSON object per line."""
    steps: list = []
    sent: list = []

    class Provider(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802
            size = int(self.headers.get("Content-Length") or 0)
            sent.append(json.loads(self.rfile.read(size) or b"{}"))
            step = steps.pop(0) if steps else [{"kind": "done"}]
            body = "\n".join(json.dumps(e) for e in step).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/x-ndjson")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{server.server_address[1]}/", steps, sent
    server.shutdown()
    server.server_close()


def _event(e: dict) -> SimpleNamespace:
    tool = e.get("tool")
    return SimpleNamespace(**{**e, "tool": SimpleNamespace(**tool) if tool else None,
                              "tools_pending": [SimpleNamespace(**t) for t in e.get("tools_pending") or []]})


def _python_loop(monkeypatch, conv_id: str, text: str, events: list[dict], run_id: str):
    """Python's loop around the turn: the reply rows it saves and what it pushes."""
    from backend.agent.coding_agents import runner as coding_runner
    from frontend import usage_stats
    from frontend.ui_web.chats import saves as chat_saves

    class FakeRunner:
        def __init__(self, config): pass
        def set_approval_callback(self, cb): pass
        def cancel(self): pass

        async def run_turn(self, *a, **kw):
            for e in events:
                yield _event(e)

    class FakeCkpt:
        def __init__(self, *a): pass
        def wrap(self, push): return push
        def seed(self): pass
        def flush(self, **kw): pass
        def close(self): pass

    saved: list[dict] = []
    monkeypatch.setattr(run, "AgentRunner", FakeRunner)
    monkeypatch.setattr(coding_runner, "_TurnCheckpoint", FakeCkpt)
    monkeypatch.setattr(chat_saves, "upsert_in_flight_assistant", lambda conv, msg, *, run_id, **kw: saved.append({**msg, "run_id": run_id}))
    monkeypatch.setattr(run, "save_conversation", lambda conv, *a, **kw: None)
    monkeypatch.setattr(run, "record_api_call", lambda *a, **kw: None)
    monkeypatch.setattr(run, "_push_token_usage", lambda *a, **kw: None)
    monkeypatch.setattr("frontend.ui_web.generated_images.turn_attachments", lambda conv_id, since: [])
    monkeypatch.setattr(state, "close_changeset_run", lambda *a: None)
    monkeypatch.setattr(usage_stats, "run_end", lambda *a, **kw: None)
    session = SimpleNamespace(_cancel=threading.Event(), set_runner=lambda *a, **kw: None, clear_runner=lambda *a, **kw: None)
    pushed: list[dict] = []
    reason = asyncio.run(run._run_agent_loop(
        SimpleNamespace(id=conv_id), text, [], config=SimpleNamespace(provider="fake", model="m"),
        push=pushed.append, session=session, run_id=run_id))
    assert reason == "done"
    # routing.run_message saves the person's row before the turn starts.
    rows = [{"role": "user", "content": text, "text": text}] + saved
    return rows, [e for e in pushed if e.get("type") in _SHOWN]


@pytest.mark.parametrize("turn", sorted(_STEPS))
def test_a_rust_turn_saves_and_pushes_what_pythons_does(rust_store, fake_provider, monkeypatch, turn) -> None:
    from backend.store import switch
    from backend.store.repos import chats as repo

    url, steps, sent = fake_provider
    steps.extend(_STEPS[turn])
    conv_id, text = f"rust-turn-{turn}", "Check the  server"
    monkeypatch.setattr(switch, "use_db", lambda table: True)
    repo.conv_save("proj_turn", {"id": conv_id, "title": "c", "created": 1.0, "updated": 1.0, "provider": "fake", "model": "m"}, messages=[])

    status, ours = rust_store.request("/__rs/agent/turn/chat/rust_turn", {
        "conv_id": conv_id, "text": text, "provider_url": url, "results": _RESULTS, "tools": _TOOLS})
    assert status == 200, ours
    assert ours["outcome"] == {"status": "done", "conv_id": conv_id}
    # One POST a step, the person's words first.
    assert len(sent) == len(_STEPS[turn]) and sent[0]["messages"][0]["content"] == text
    run_id = ours["rows"][-1]["run_id"]
    assert run_id

    rows, pushes = _python_loop(monkeypatch, conv_id, text, ours["events"], run_id)
    assert _plain(ours["rows"]) == _plain(rows)
    # The usage push and agent_stopped Python sends from elsewhere (patched out above).
    shown = [p for p in ours["pushes"] if p.get("type") in _SHOWN]
    assert _plain(shown) == _plain(pushes)
    kinds = [p["type"] for p in shown]
    assert kinds[-1] == "assistant_done" and ("tool_done" in kinds) == (turn == "tool")
    assert ours["pushes"][-1]["type"] == "agent_stopped" and ours["pushes"][-1]["reason"] == "done"
    assert any(p["type"] == "usage" for p in ours["pushes"])

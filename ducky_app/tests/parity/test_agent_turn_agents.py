"""What the team tools read of turns: both backends flatten a transcript, name an agent's
state, write a recycle's texts and read a Yes/No card the same way; Rust's card waits for
its answer and counts a Stop or a card it can't show as No."""

from __future__ import annotations

import json
import threading

import pytest

from backend.agent.a2a_format import flatten_transcript
from backend.tools.panel import panel_plugin_data, panel_ui, team_waits
from backend.tools.panel.ducky_panel import build_recycle_spawn_message, next_subagent_title
from frontend.ui_web.agent_state import classify

_MESSAGES = [
    {"role": "user", "content": "  build it  "},
    {"role": "assistant", "content": [{"type": "text", "text": "x"}], "text": "done ✓"},
    {"role": "tool", "content": "hidden"},
    {"role": "assistant", "content": "   "},
    {"role": None, "content": "x"},
    {"role": "assistant", "content": None, "text": None},
    {"role": "user", "content": "é" * 50},
]
_STATES = [
    [{"prompt": "Pick?", "age_s": 2.5}, {"command": "rm"}, None, 1.0, 100.0],
    [{"prompt": None, "age_s": None}, None, None, None, 100.0],
    [None, {"created_at": 90.5, "command": "x" * 300}, None, None, 100.0],
    [None, {"created_at": 0, "command": None}, {"tool": "t", "age_s": 99}, None, 100.0],
    [None, None, {"tool": "slow", "age_s": 30.5}, None, 0.0],
    [None, None, {"tool": "quick", "age_s": 30}, 60.0, 0.0],
    [None, None, None, 60.5, 0.0],
    [None, None, None, 3.5, 0.0],
    [None, None, None, None, 0.0],
]
_RECYCLE = [["", ""], ["  did A  ", " now B "], ["h" * 9000, "c"]]
_TWINS = ["Coder", "Coder (v2)", "Coder (V9)  ", "", "  ", "x (v)"]
_ANSWERS = [{"answers": {"ok": {"selected": ["yes"]}}}, {"answers": {"ok": {"selected": ["no"]}}},
            {"skipped_all": True, "answers": {"ok": {"selected": ["yes"]}}}, {"answers": {}}, {}]


@pytest.mark.parametrize("max_chars", [24000, 60])
def test_pure_parts_match(rust_store, monkeypatch, max_chars) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/agents", {
        "messages": _MESSAGES, "max_chars": max_chars, "states": _STATES, "recycle": _RECYCLE, "twins": _TWINS,
        "answers": _ANSWERS, "handoffs": [[{"assistant_text": " hi "}, 1], [{"status": "timeout"}, 120.4], [{"error": "boom"}, 1], [{}, 1]],
        "rows": [{"conv_id": "me", "last_ts": 1}, {"conv_id": "b", "ducky_name": "D", "project_id": "p", "files": ["a"], "last_ts": 95.7}],
        "me": "me", "now": 100.0,
    })
    assert status == 200, ours
    assert ours["transcript"] == flatten_transcript(_MESSAGES, max_chars=max_chars)
    assert ours["states"] == [classify(*case) for case in _STATES]
    assert ours["recycle"] == [build_recycle_spawn_message(*case) for case in _RECYCLE]
    assert ours["twins"] == [next_subagent_title(t) for t in _TWINS]
    # The handoff fallbacks as ducky_recycle_member writes them inline.
    assert ours["handoffs"] == ["hi", "(handoff timed out after 120s — predecessor may still be finishing)", "boom", "empty handoff"]
    # The rows _active_work returns from the journal's.
    assert ours["active"] == [{"conv_id": "b", "ducky": "D", "project": "p", "files": ["a"], "seconds_ago": 4}]
    budget = team_waits.Budget()
    assert ours["budget"] == pytest.approx([budget.handoff(180), budget.handoff(10), budget.reply(180), budget.reply(1)], abs=1)
    said = []
    for answer in _ANSWERS:
        monkeypatch.setattr(panel_ui, "ducky_ask_user", lambda questions, title="", a=answer: json.dumps(a))
        said.append(panel_plugin_data._confirm("Archive?"))
    assert ours["yes"] == said


_NOTICES = [
    ["c1", "Coder", "ducky", "r1", "receiver-cancelled", ""],
    ["c2", "  ", "codex", "r2", "timed-out", "  crashed  "],
    ["c3", "Lead", "", "r3", "quiet", ""],
    ["c4", "X", "cursor", "r4", "something-else", "why"],
] + [["c5", "T", "ducky", "r5", reason, ""] for reason in ("turn-ended", "exited", "user-stopped", "errored", "awaiting-input")]
_RUNS = [["m1", "Do the thing", "agent", "lead-1"], ["m2", "x", "", ""]]


def test_notices_and_run_requests_match(rust_store, monkeypatch) -> None:
    from backend.agent.a2a_format import format_agent_notice
    from frontend.ui_web.agent_turns import routing

    status, ours = rust_store.request("/__rs/agent/turn/agents", {"notices": _NOTICES, "run_requests": _RUNS})
    assert status == 200, ours
    keys = ("receiver_conv_id", "receiver_title", "receiver_coding_agent", "response_id", "reason", "detail")
    assert ours["notices"] == [format_agent_notice(**dict(zip(keys, case))) for case in _NOTICES]
    posted = []
    monkeypatch.setattr(routing, "_in_bridge_process", lambda: True)
    monkeypatch.setattr(routing, "_post_panel_run", lambda payload, http_timeout: posted.append(payload) or {"status": "done"})
    for conv, text, mode, parent in _RUNS:
        routing.run_message_and_wait(conv, text, mode or "agent", timeout_sec=0, cancel_on_timeout=False, parent=parent, queue_if_busy=True)
    assert ours["run_requests"] == posted


@pytest.fixture
def fake_page(tmp_path, rust_store):
    """The page's `/__panel_run` and `/__panel_api/cancel_agent` on 127.0.0.1, named in
    `panel_port.json` (the listener's port, one above the page's). Rust runs chats by
    default, so the setting `agent_runner` "python" (the escape hatch) hands them here."""
    import threading
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    rust_store.store("settings", "save_fields", new_values={"agent_runner": "python"}, defaults={})

    seen: list = []
    delay = {"run": 0.2}

    class Page(BaseHTTPRequestHandler):
        def do_POST(self):  # noqa: N802
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
            seen.append([self.path, body])
            if self.path == "/__panel_run":
                threading.Event().wait(delay["run"])
            out = json.dumps({"status": "done"} if self.path == "/__panel_run" else {"result": True}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            self.wfile.write(out)

        def log_message(self, *_args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Page)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    data = tmp_path / "UEFN-Ducky"
    data.mkdir(parents=True, exist_ok=True)
    (data / "panel_port.json").write_text(json.dumps({"port": server.server_address[1] + 1}), encoding="utf-8")
    yield seen, delay
    server.shutdown()
    rust_store.store("settings", "save_fields", new_values={"agent_runner": ""}, defaults={})


def test_chat_turn_runs_on_the_panels_send(rust_store, fake_page) -> None:
    seen, _delay = fake_page
    status, ours = rust_store.request("/__rs/agent/turn/chat_turn", {"conv_id": "m1", "text": "Do the thing", "parent": "lead-1"})
    assert status == 200, ours
    assert ours == {"outcome": {"status": "done", "conv_id": "m1"}, "running": False, "parent": "lead-1"}
    assert seen == [["/__panel_run", {"conv_id": "m1", "text": "Do the thing", "mode": "agent", "model": "", "wait": True,
                                      "queue_if_busy": True, "timeout_sec": 0.0, "cancel_on_timeout": False,
                                      "parent_conv_id": "lead-1", "attachments": None}]]


def test_a_stop_of_the_run_stops_the_panels_turn(rust_store, fake_page) -> None:
    seen, delay = fake_page
    delay["run"] = 5.0
    status, ours = rust_store.request("/__rs/agent/turn/chat_turn", {"conv_id": "m2", "text": "long", "stop_ms": 1500})  # the run (5 s) has started by then, even on a slow CI Mac
    assert status == 200, ours
    assert ours["running"] is False
    assert [path for path, _ in seen] == ["/__panel_run", "/__panel_api/cancel_agent"]
    assert seen[1][1] == {"args": {"conv_id": "m2"}}


_BADGES = [
    {"member_conv_id": "hub-m1", "name": "Seat", "ducky": "Coder", "group_id_path": [" outer ", " ", "g1", "inner"]},
    {"member_conv_id": "hub-m2", "name": "Solo"},
    {"member_conv_id": "hub-m3", "group_id_path": None},
]


@pytest.mark.parametrize("badge", _BADGES)
def test_a_group_turn_registers_the_same_hubs(rust_store, monkeypatch, badge) -> None:
    from types import SimpleNamespace

    from frontend.ui_web import group_orchestrator as go
    from frontend.ui_web.agent_turns import routing, state

    member = badge["member_conv_id"]
    seen = {}
    monkeypatch.setattr(go, "load_conversation", lambda cid: None if cid == "g1" else SimpleNamespace(model="", coding_agent="ducky"))
    monkeypatch.setattr(go, "build_member_prompt", lambda **_k: "p")
    monkeypatch.setattr(go, "_track_group_turn", lambda *_a, **_k: None)
    monkeypatch.setattr(go, "_settle_group_turn", lambda *_a, **_k: None)
    monkeypatch.setattr(state, "is_agent_running", lambda _cid: False)

    def wait(cid, *_a, **_k):
        hit = go.lookup_member_hub(cid)
        seen["during"] = [hit[0], hit[1]] if hit else None
        return {"status": "done", "assistant_text": "ok"}

    monkeypatch.setattr(routing, "run_message_and_wait", wait)
    go._run_member_turn(group_id="g1", speaker=badge, members=[], pending_text="hi", pending_from="Lead", mode="agent",
                        model="", timeout_sec=5, roundtable=False, cancel=threading.Event())
    assert go.lookup_member_hub(member) is None
    status, ours = rust_store.request("/__rs/agent/turn/member_hub", {
        "member_id": member, "group_id": "g1", "badge": badge, "author": go.author_payload(badge)})
    assert status == 200, ours
    assert ours["during"] == seen["during"]
    assert ours["after"] is None and ours["outcome"]["status"] == "done"


@pytest.mark.parametrize(("body", "yes"), [
    ({"payload": {"ok": True, "answers": {"ok": {"selected": ["yes"]}}}}, True),
    ({"payload": {"ok": True, "answers": {"ok": {"selected": ["no"]}}}}, False),
    ({"stop": True}, False),
    ({"shown": False}, False),
])
def test_yes_no_card_waits_for_its_answer(rust_store, body, yes) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/questions/confirm", {"conv_id": "lead-1", **body})
    assert status == 200, ours
    assert ours == {"yes": yes, "open": False}

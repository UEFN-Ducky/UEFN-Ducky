"""A busy chat's waiting sends keep their mode, and a wait never cancels someone else's turn."""

from __future__ import annotations

from types import SimpleNamespace

from frontend.ui_web.agent_turns import pending, routing, state
from frontend.ui_web.agent_turns.run import _turn_mode


def test_a_queued_ask_message_keeps_its_mode(monkeypatch) -> None:
    import backend.agent.a2a_broker as broker

    monkeypatch.setattr(broker, "_retry_queue_later", lambda _cid: None)
    monkeypatch.setattr(pending, "_deliver_when_idle", lambda _cid: None)
    monkeypatch.setattr(pending, "_pending_person_sends", {})
    monkeypatch.setattr(pending, "_pending_agent_messages", {})
    assert pending._queue_person_send("c1", "what does this do?", "ask", {}) == "queued"
    assert pending._pending_person_sends["c1"] == [{"text": "what does this do?", "mode": "ask", "attachments": None}]
    assert "c1" not in pending._pending_agent_messages


def test_waiting_on_a_busy_chat_returns_queued_and_cancels_nothing(monkeypatch) -> None:
    cancelled: list[str] = []
    monkeypatch.setattr(routing, "_in_bridge_process", lambda: False)
    monkeypatch.setattr(routing, "get_active_conv_id", lambda: "")
    monkeypatch.setattr(routing, "run_message", lambda *a, **k: "queued")
    monkeypatch.setattr(routing, "cancel_agent", lambda cid=None, **k: cancelled.append(cid))
    out = routing.run_message_and_wait("c1", "hi", "agent", "", timeout_sec=0.01)
    assert out["status"] == "queued"
    assert cancelled == []


def test_a_timeout_never_cancels_a_turn_it_did_not_start(monkeypatch) -> None:
    monkeypatch.setitem(state._sessions, "c2", SimpleNamespace(run_id="theirs"))
    assert routing._another_run("c2", "mine")
    assert not routing._another_run("c2", "theirs")
    assert not routing._another_run("nobody", "mine")  # unknown here: the old rule stands


def test_a_resume_keeps_the_turn_s_mode() -> None:
    assert _turn_mode(SimpleNamespace(mode="ask"), False) == "ask"
    assert _turn_mode(SimpleNamespace(mode=None), True) == "plan"
    assert _turn_mode(SimpleNamespace(mode=""), False) == "agent"

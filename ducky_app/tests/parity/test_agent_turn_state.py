"""A turn's ask_user questions: both backends save the same open questions in ``meta``,
so one asked by either outlives a reload and a restart, and both take the same answers.

Rust answers through its test probe (``/__rs/agent/turn/questions/<what>``); Python is
``frontend.ui_web.ui_rpc``, sharing the same ducky.db."""

from __future__ import annotations

import json

import pytest

from backend.store.repos import kv
from frontend.ui_web import ui_rpc

_KEY = "ui_rpc:questions"
_QUESTIONS = [
    {"id": "pick", "prompt": "Which one?", "options": [{"id": "a", "label": "A"}], "allow_free_text": False},
    {"id": "note", "prompt": "Anything else?", "required": False},
]


def _python_restart() -> None:
    with ui_rpc._lock:
        ui_rpc._pending.clear()
        ui_rpc._restored_store = ""


def _rust(rust_store, what: str, **body):
    status, reply = rust_store.request(f"/__rs/agent/turn/questions/{what}", body)
    assert status == 200 and "error" not in reply, reply
    return reply


def _saved() -> dict:
    return json.loads(kv.meta_get(_KEY) or "{}")


def _params(conv: str) -> dict:
    return {"conv_id": conv, "title": "A choice", "questions": _QUESTIONS}


def test_a_python_question_survives_a_restart_into_rust(rust_store) -> None:
    _python_restart()
    rid, event = ui_rpc.submit("ask_user", _params("c1"))
    _rust(rust_store, "restart")
    listed = _rust(rust_store, "list")["questions"]
    assert listed == [{**event, "params": _params("c1")}]
    pending = _rust(rust_store, "pending", conv_id="c1")
    _python_restart()
    assert pending["open"] is True and pending["question"] == ui_rpc.pending_question("c1")
    # Not answers: the window closing, a skipped required question.
    for payload in ({}, {"ok": True, "answers": {}}, {"ok": True, "answers": {"pick": {"skipped": True}, "note": {}}}):
        assert _rust(rust_store, "respond", request_id=rid, payload=payload)["ok"] is False
    assert list(_saved()) == [rid]
    assert _rust(rust_store, "respond", request_id=rid, payload={"ok": False}, free_text="the red one")["ok"] is True
    assert _saved() == {}
    assert _rust(rust_store, "respond", request_id=rid, payload={"ok": True, "answers": {"pick": {"selected": ["a"]}}})["ok"] is False
    _python_restart()
    assert ui_rpc.pending_questions() == []


def test_a_rust_question_survives_a_restart_into_python(rust_store) -> None:
    asked = _rust(rust_store, "ask", params=_params("c2"))
    rid = asked["request_id"]
    saved = _saved()
    assert list(saved) == [rid] and saved[rid]["questions"] == _QUESTIONS and isinstance(saved[rid]["_asked_at"], float)
    _python_restart()
    assert ui_rpc.pending_questions() == [asked["event"]]
    assert ui_rpc.drop_for_conv("c2") == [rid]
    _rust(rust_store, "restart")
    assert _rust(rust_store, "list")["questions"] == []
    assert _rust(rust_store, "pending", conv_id="c2") == {"question": None, "open": False}


_ANSWERS = (
    ({"ok": True, "answers": {"pick": {"selected": ["a"]}, "note": {"skipped": True}}}, ""),
    ({"ok": True, "answers": {"pick": {"text": "   "}, "note": {}}}, ""),
    ({"ok": True, "answers": {"pick": {"selected": ["a"]}}}, ""),
    ({"ok": 1, "answers": {"pick": {"text": "x"}, "note": {}}}, ""),
    ({"ok": True, "answers": {"pick": "a", "note": {}}}, ""),
    ({}, "typed instead"),
    ({"ok": True, "answers": {"pick": {"selected": ["a"]}}, "free_text": "and this"}, ""),
)


@pytest.mark.parametrize(("payload", "free_text"), _ANSWERS)
def test_both_take_the_same_answers(rust_store, payload, free_text) -> None:
    _python_restart()
    rid, _ = ui_rpc.submit("ask_user", _params("py"))
    theirs = ui_rpc.respond(rid, json.loads(json.dumps(payload)), free_text)
    python_result = ui_rpc.wait(rid, 0) if theirs else None
    mine = _rust(rust_store, "ask", params=_params("rs"))["request_id"]
    ours = _rust(rust_store, "respond", request_id=mine, payload=payload, free_text=free_text)["ok"]
    assert ours == theirs
    if theirs:
        assert python_result["answers"]  # the merged answer Rust hands its turn is unit-tested in questions.rs
    ui_rpc.drop_for_conv("py")
    _rust(rust_store, "drop", conv_id="rs")

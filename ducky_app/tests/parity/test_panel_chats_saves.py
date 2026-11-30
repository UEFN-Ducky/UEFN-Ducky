"""``panel_chats/{saves,errors}.rs`` against ``chats/saves.py``'s heals and
``agent_turns/errors.py``'s auto-resume: the same chats, healed by each backend in turn on
one shared ducky.db, end with the same rows. Skips until the backend serves
``/__rs/panel_chats``."""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from backend.store.repos import chats
from frontend.ui_web.agent_turns import errors, routing
from frontend.ui_web.chats import saves

_LIST = "_no_project"


def _rust(rust_store, function: str, body: dict):
    status, reply = rust_store.request(f"/__rs/panel_chats/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/panel_chats yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


def _user(ts: float = 10.0) -> dict:
    return {"role": "user", "content": "go", "ts": ts}


def _reply(**fields) -> dict:
    return {"role": "assistant", "content": "half", "ts": 12.0, **fields}


# id -> (messages, token_usage calls, extra chat fields)
_CHATS = {
    "orphan": ([_user()], [{"ts": 11.0}], {}),
    "answered": ([_user(), _reply()], [{"ts": 11.0}], {}),
    "old_usage": ([_user()], [{"ts": 9.0}], {}),
    "recent": ([_user(50.0)], [{"ts": 51.0}], {}),  # sent after sent_before: may still run
    "no_usage": ([_user()], [], {}),
    "killed_prompt": ([_user()], [], {"coding_agent": " codex "}),
    "killed_partial": ([_user(), _reply(run_id="r1", incomplete=True)], [], {}),
    "killed_errored": ([_user(), _reply(run_id="r1", incomplete=True, error="boom")], [], {}),
    "killed_other": ([_user(), _reply(run_id="r2", incomplete=True)], [], {}),
    "killed_done": ([_user(), _reply(run_id="r1")], [], {}),
}
_KILLED = [(cid, "r1") for cid in _CHATS if cid.startswith("killed")] + [("nobody", "r1"), ("killed_prompt", " ")]


def _seed() -> None:
    from frontend.ui_web.chats import store

    store._repo()
    for cid, (messages, calls, extra) in _CHATS.items():
        doc = {"id": cid, "title": cid, "folder_id": "", "created": 1.0, "updated": 2.0, "sort_order": 1.0,
               "token_usage": {"calls": calls}, **extra}
        chats.conv_save(_LIST, doc, messages=[dict(m) for m in messages])


def _rows() -> dict:
    """Every chat's rows, with the time a heal wrote left out."""
    out = {}
    for cid in _CHATS:
        saves.flush_chat_saves(cid)  # Python's heal row goes through the chat writer
        doc = chats.conv_get(cid, with_messages=True) or {}
        out[cid] = [{k: ("T" if k == "ts" and float(v or 0) > 1e6 else v) for k, v in m.items()} for m in doc.get("messages") or []]
    return out


def test_dead_turns_heal_alike(rust_store) -> None:
    _seed()
    healed = _rust(rust_store, "heal_orphans", {"project_id": _LIST, "sent_before": 40.0})
    killed = [_rust(rust_store, "heal_killed", {"conv_id": cid, "run_id": rid}) for cid, rid in _KILLED]
    ours = _rows()

    _seed()
    theirs_healed = saves.heal_usage_orphaned_turns_for_project(None, sent_before=40.0)
    theirs_killed = [saves.heal_killed_coding_turn(cid, rid) for cid, rid in _KILLED]
    assert sorted(healed) == sorted(theirs_healed) == ["orphan"]
    assert killed == theirs_killed
    assert ours == _rows()


def test_one_automatic_continue_per_ten_minutes(rust_store, monkeypatch) -> None:
    steps = [{"conv": "c", "at": 1000.0}, {"conv": "c", "at": 1500.0}, {"conv": "d", "at": 1500.0},
             {"conv": "c", "at": 1600.0}, {"conv": "c", "at": 1700.0}]
    ours = _rust(rust_store, "auto_resume", {"steps": steps})
    clock, timers = [0.0], []
    monkeypatch.setattr(errors, "_auto_resumed_at", {})
    monkeypatch.setattr(errors, "time", SimpleNamespace(time=lambda: clock[0]))
    monkeypatch.setattr(errors.threading, "Timer", lambda delay, fn: SimpleNamespace(daemon=True, start=lambda: timers.append(fn)))
    theirs = []
    for step in steps:
        clock[0] = step["at"]
        theirs.append(errors._schedule_auto_resume(step["conv"], "busy", "agent"))
    assert ours == theirs

    # The timer's check: resume only while the chat's last row is still this crash.
    resumed = []
    monkeypatch.setattr(routing, "run_message", lambda conv_id, *a, **k: resumed.append(conv_id))
    for rows in ([_reply(incomplete=True, error="busy")], [_reply(incomplete=True, error="other")],
                 [_reply(incomplete=True, error="busy"), _user()], [_reply(error="busy")], [], ["text"]):
        resumed.clear()
        monkeypatch.setattr(errors, "load_conversation", lambda conv_id, rows=rows: SimpleNamespace(messages=rows))
        timers[0]()
        assert _rust(rust_store, "still_due", {"doc": {"messages": rows}, "error": "busy"}) == bool(resumed), rows

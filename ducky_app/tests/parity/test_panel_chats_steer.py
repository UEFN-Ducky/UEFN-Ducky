"""``panel_chats/{steer,seat_queue}.rs`` against ``steer.py`` and ``seat_queue.py``: the same
steps on a fake clock (and, for the seat line, fake admission slots) give the same answers.
Through ``/__rs/panel_chats/{steer,seat_queue}``; skips until the backend serves them."""

from __future__ import annotations

from collections import deque
from types import SimpleNamespace

import pytest

from frontend.ui_web import admission, seat_queue, steer


def _rust(rust_store, function: str, body: dict):
    status, reply = rust_store.request(f"/__rs/panel_chats/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/panel_chats yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


_STEER = [
    {"op": "post", "conv": "c", "sid": "s1", "text": "hi", "running": False},
    {"op": "post", "conv": "c", "sid": "s1", "text": " hi ", "running": True},
    {"op": "post", "conv": "c", "sid": "s1", "text": "again", "running": True},  # same id: kept once
    {"op": "post", "conv": "c", "sid": "s2", "text": "two", "running": True},
    {"op": "post", "conv": " c ", "sid": "", "text": "no id", "running": True},
    {"op": "has_queued", "conv": "c", "at": 1.0},
    {"op": "take", "conv": "c", "at": 1.0, "lease_id": "L1"},
    {"op": "has_queued", "conv": "c", "at": 2.0},
    {"op": "take", "conv": "c", "at": 2.0, "lease_id": "L2"},  # L1 still open: nothing
    {"op": "has_queued", "conv": "c", "at": 13.0},  # L1 lapsed: back in the queue
    {"op": "take", "conv": " c", "at": 13.0, "lease_id": "L3"},
    {"op": "ack", "conv": "c", "lease_id": "L1"},
    {"op": "post", "conv": "c", "sid": "s2", "text": "", "running": True},  # taken back, leased too
    {"op": "ack", "conv": "c", "lease_id": "L3"},
    {"op": "ack", "conv": "c", "lease_id": ""},
    {"op": "was_delivered", "conv": "c", "sid": "s1"},
    {"op": "was_delivered", "conv": "c", "sid": "s2"},
    {"op": "post", "conv": "c", "sid": "s3", "text": "three", "running": True, "at": 20.0},
    {"op": "end_run", "conv": "c"},
    {"op": "take", "conv": "c", "at": 21.0, "lease_id": "L4"},
    {"op": "was_delivered", "conv": " c ", "sid": "s1 "},
    {"op": "take", "conv": "nobody", "at": 21.0, "lease_id": "L5"},
]


def _py_steer(monkeypatch) -> list:
    clock, leases, pushed, running = [0.0], [], [], [False]
    monkeypatch.setattr(steer, "_inbox", {})
    monkeypatch.setattr(steer, "_delivered", {})
    monkeypatch.setattr(steer, "_forwarded", {})
    monkeypatch.setattr(steer, "_run_push", {})
    monkeypatch.setattr(steer, "_now", lambda: clock[0])
    monkeypatch.setattr(steer, "_host_of", lambda conv_id: None)
    monkeypatch.setattr(steer, "uuid", SimpleNamespace(uuid4=lambda: SimpleNamespace(hex=leases.pop(0))))
    from frontend.ui_web.agent_turns import state

    monkeypatch.setattr(state, "is_agent_running", lambda conv_id: running[0])
    out = []
    for step in _STEER:
        clock[0], conv = step.get("at", 0.0), step.get("conv", "")
        steer.bind_run(conv.strip(), pushed.append)
        op = step["op"]
        if op == "post":
            running[0] = step["running"]
            out.append(steer.post(conv, step["sid"], step["text"]))
        elif op == "has_queued":
            out.append(steer.has_queued(conv))
        elif op == "take":
            leases.append(step["lease_id"])
            got = steer.take(conv)
            if not got["lease_id"]:
                leases.clear()
            out.append(got)
        elif op == "ack":
            pushed.clear()
            steer.ack(conv, step["lease_id"])
            out.append(list(pushed))
        elif op == "was_delivered":
            out.append(steer.was_delivered(conv, step["sid"]))
        else:
            steer.end_run(conv)
            out.append(None)
    return out


def test_held_messages_lease_and_land_alike(rust_store, monkeypatch) -> None:
    ours = _rust(rust_store, "steer", {"steps": _STEER})
    assert ours == _py_steer(monkeypatch)


_TOOLS_DOWN = "Ducky's tools didn't connect"
_SEATS = [
    {"op": "request", "conv": "a"},
    {"op": "request", "conv": "a"},  # busy
    {"op": "request", "conv": "b"},
    {"op": "request", "conv": "c"},
    {"op": "request", "conv": "d"},  # the wave is full
    {"op": "request", "conv": "e"},
    {"op": "status"},
    {"op": "agent", "conv": "a", "on": True},
    {"op": "agent", "conv": "b", "on": True},
    {"op": "busy", "conv": "c", "at": 1.0},
    {"op": "next_wave", "at": 5.0},  # c ran no agent for 5 s: its slot is freed too
    {"op": "busy", "conv": "c", "at": 5.0},
    {"op": "cap", "n": 2, "at": 5.0},
    {"op": "request", "conv": "f", "at": 6.0},
    {"op": "end", "conv": "a", "reason": "done", "at": 6.0},  # a done turn keeps its slot
    {"op": "end", "conv": "b", "reason": "cancelled", "at": 6.0},
    {"op": "agent", "conv": "f", "on": True},
    {"op": "lag", "ms": 800, "at": 6.0},
    {"op": "status", "at": 6.0},
    {"op": "drop", "conv": "g"},
    {"op": "request", "conv": "g", "at": 6.5},
    {"op": "drop", "conv": "g"},
    {"op": "lag", "ms": 0, "at": 7.0},
    {"op": "lag", "ms": 0, "at": 7.0},
    {"op": "lag", "ms": 0, "at": 7.0},
    {"op": "end", "conv": "f", "detail": _TOOLS_DOWN, "at": 8.0},  # retried once
    {"op": "end", "conv": "f", "detail": "x " + _TOOLS_DOWN, "at": 9.0},  # then the lead hears
    {"op": "cap", "n": 0, "at": 9.0},
    {"op": "request", "conv": "h", "at": 9.0},  # its start raises
    {"op": "status", "at": 20.0},
]
_FAIL = ["h"]


def _py_seats(monkeypatch) -> list:
    clock, held, agents, log = [0.0], set(), set(), []
    for name, value in {"_line": deque(), "_starting": set(), "_user_cap": None, "_seen": set(), "_first_starts": deque(),
                        "_wave_timer": False, "_starts": {}, "_retried": set(), "_idle_since": {}, "_lag_ms": 0.0}.items():
        monkeypatch.setattr(seat_queue, name, value)
    monkeypatch.setattr(seat_queue, "_now", lambda: clock[0])
    monkeypatch.setattr(seat_queue, "_ensure_watch", lambda: None)
    monkeypatch.setattr(seat_queue, "_agent_running", lambda conv_id: conv_id in agents)
    monkeypatch.setattr(seat_queue, "_spawn", lambda fn, name: fn())
    monkeypatch.setattr(seat_queue, "_spawn_later", lambda delay, fn: log.append({"wait": delay}))
    monkeypatch.setattr(seat_queue, "_notify_lead", lambda conv_id, text: notices.append(text))
    monkeypatch.setattr(seat_queue, "pc_limit", lambda: 4)
    monkeypatch.setattr(admission, "_running", held)
    monkeypatch.setattr(admission, "release", held.discard)

    def start_for(conv: str):
        def start() -> None:
            log.append({"start": conv})
            if conv in _FAIL:
                raise RuntimeError("could not run")
            held.add(conv)

        return start

    out = []
    for step in _SEATS:
        clock[0], conv, op = step.get("at", 0.0), step.get("conv", ""), step["op"]
        log.clear()
        notices: list[str] = []
        if op == "request":
            answer = seat_queue.request(conv, start_for(conv))
        elif op == "end":
            seat_queue.on_turn_end(conv, step.get("reason", ""), step.get("detail", ""))
            answer = notices[0] if notices else None
        elif op == "drop":
            answer = seat_queue.drop(conv)
        elif op == "next_wave":
            answer = seat_queue._next_wave()
        elif op == "cap":
            answer = seat_queue.set_run_at_once(step["n"])
        elif op == "lag":
            answer = seat_queue._lag_sample(step["ms"])
        elif op == "agent":
            (agents.add if step["on"] else agents.discard)(conv)
            answer = None
        elif op == "busy":
            answer = seat_queue.is_busy(conv)
        else:
            answer = seat_queue.status()
        out.append({"answer": answer, "log": list(log), "held": sorted(held)})
    return out


def test_the_seat_line_starts_alike(rust_store, monkeypatch) -> None:
    ours = _rust(rust_store, "seat_queue", {"steps": _SEATS, "fail": _FAIL, "pc_limit": 4})
    theirs = _py_seats(monkeypatch)
    for n, (step, a, b) in enumerate(zip(_SEATS, ours, theirs)):
        assert a == b, (n, step)
    assert len(ours) == len(theirs)

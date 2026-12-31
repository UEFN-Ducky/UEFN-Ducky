"""In-flight call counter (frontend.ui_web.inflight)."""

from __future__ import annotations

import threading

import pytest

from frontend.ui_web import inflight


@pytest.fixture(autouse=True)
def fresh(monkeypatch):
    monkeypatch.setattr(inflight, "_live", {})
    monkeypatch.setattr(inflight, "_lost", 0)
    yield


def test_concurrent_enter_leave_totals():
    start = threading.Barrier(50)
    held: list[int] = []
    lock = threading.Lock()

    def work(i: int) -> None:
        start.wait()
        tokens = [inflight.enter("bridge", f"m{i % 5}") for _ in range(20)]
        for t in tokens[:10]:
            inflight.leave(t)
        with lock:
            held.extend(tokens[10:])

    threads = [threading.Thread(target=work, args=(i,)) for i in range(50)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert inflight.total() == 500
    assert sum(r["count"] for r in inflight.top(10)) == 500
    for t in held:
        inflight.leave(t)
    assert inflight.total() == 0
    inflight.leave(held[0])  # twice is harmless
    inflight.leave(None)
    assert inflight.total() == 0


def test_top_orders_by_count_then_age(monkeypatch):
    now = [100.0]
    monkeypatch.setattr(inflight, "_clock", lambda: now[0])
    inflight.enter("bridge", "old_one")
    now[0] = 103.9
    for _ in range(3):
        inflight.enter("bridge", "group_members")
    inflight.enter("http", "POST /__panel_rpc")
    rows = inflight.top()
    assert rows[0] == {"source": "bridge", "method": "group_members", "count": 3, "oldest_s": 0.0}
    assert rows[1]["method"] == "old_one" and rows[1]["oldest_s"] == 3.9
    assert rows[2]["source"] == "http"
    assert len(inflight.top(1)) == 1


def test_old_entries_move_to_lost(monkeypatch):
    now = [0.0]
    monkeypatch.setattr(inflight, "_clock", lambda: now[0])
    inflight.enter("bridge", "never_answered")
    keep = inflight.enter("bridge", "answered")
    now[0] = 599.0
    assert inflight.total() == 2 and inflight.lost() == 0
    now[0] = 600.0
    assert inflight.total() == 0
    assert inflight.lost() == 2
    inflight.leave(keep)
    assert inflight.top() == []

"""heap_trim: what a trim reports, the give-back loop, no-op off Windows, and a real trim that
gives a freed 300 MB back to Windows."""

from __future__ import annotations

import gc
import sys
import threading

import pytest

from frontend import heap_trim


def _fake(monkeypatch) -> None:
    calls: list[str] = []
    monkeypatch.setattr(heap_trim.sys, "platform", "win32")
    monkeypatch.setattr(heap_trim, "_compact", lambda: calls.append("compact"))
    monkeypatch.setattr(heap_trim, "_private_bytes", lambda: 1000 * heap_trim.MB - len(calls) * 600 * heap_trim.MB)


def test_trim_returns_freed_mb_and_time(monkeypatch) -> None:
    _fake(monkeypatch)
    got = heap_trim.trim()
    assert got["freed_mb"] == 600.0 and got["took_ms"] >= 0


def test_a_failing_compact_never_raises(monkeypatch) -> None:
    _fake(monkeypatch)

    def boom() -> None:
        raise OSError("no heap")

    monkeypatch.setattr(heap_trim, "_compact", boom)
    got = heap_trim.trim()
    assert got["freed_mb"] == 0.0 and "no heap" in got["error"]


def test_noop_off_windows_and_linux(monkeypatch) -> None:
    monkeypatch.setattr(heap_trim.sys, "platform", "darwin")  # Linux trims with malloc_trim
    monkeypatch.setattr(heap_trim, "_compact", lambda: pytest.fail("compacted off Windows"))
    assert heap_trim.trim() == {"freed_mb": 0.0, "took_ms": 0.0, "skipped": "not win32"}


def _rounds(monkeypatch, *, turns_after: dict[int, int], rounds: int, every_s: float) -> list[str]:
    """What the give-back thread's loop does in *rounds* rounds, on a clock of its own.
    *turns_after*: {round: turns that ended just before it}."""
    did: list[str] = []
    clock = [1000.0]
    monkeypatch.setattr(heap_trim.time, "monotonic", lambda: clock[0])
    monkeypatch.setattr(heap_trim.sys, "platform", "win32")
    monkeypatch.setattr(heap_trim, "_turn_over", threading.Event())
    monkeypatch.setattr(heap_trim, "_k32", lambda: None)
    monkeypatch.setattr(heap_trim, "_optimize_resources", lambda _k32: did.append("hand back"))
    monkeypatch.setattr(heap_trim, "_compact", lambda: did.append("compact"))
    monkeypatch.setattr(heap_trim.gc, "collect", lambda *a: pytest.fail("a gc pass in a loop"))

    class Stop:
        at = 0

        def wait(self, _s: float) -> bool:
            clock[0] += every_s
            for _ in range(turns_after.get(self.at, 0)):
                heap_trim.turn_ended()
            self.at += 1
            return self.at > rounds

    heap_trim._give_back_loop(Stop())
    return did


def test_freed_blocks_go_back_every_round_and_a_turns_end_compacts(monkeypatch) -> None:
    assert _rounds(monkeypatch, turns_after={2: 1}, rounds=5, every_s=5.0) == [
        "hand back", "hand back", "compact", "hand back", "hand back"]


def test_many_turns_ending_compact_once_a_minute(monkeypatch) -> None:
    did = _rounds(monkeypatch, turns_after={n: 3 for n in range(24)}, rounds=24, every_s=5.0)  # two minutes
    assert did.count("compact") == 2 and did[0] == "compact" and did[12] == "compact"


def test_unused_chat_texts_are_dropped_every_five_minutes_then_compacted(monkeypatch) -> None:
    forgot: list[int] = []

    def forget() -> None:
        forgot.append(1)
        raise RuntimeError("a cache that breaks never ends the thread")

    monkeypatch.setattr(heap_trim, "_forget_unused", forget)
    did = _rounds(monkeypatch, turns_after={}, rounds=125, every_s=5.0)  # ten minutes and a bit
    assert len(forgot) == 2
    assert [n for n, what in enumerate(did) if what == "compact"] == [59, 119]


def test_forgetting_reaches_the_chat_account_and_big_text_caches(monkeypatch) -> None:
    from backend.store import account_rows
    from backend.store.repos import chats
    from backend.uefn_plugins import data_crypto

    monkeypatch.setattr(data_crypto, "_unseal", lambda stored, _entropy: stored)
    data_crypto._open_big("a big sealed text", b"")
    chats._part_keep("acct", "d1", "a part")
    account_rows.forget()
    monkeypatch.setattr(account_rows, "open_text", lambda stored, _account: "a title")
    account_rows.open_cached("enc1:title", "acct")
    try:
        heap_trim._forget_unused()
        assert data_crypto._open_big.cache_info().currsize == 0 and ("acct", "d1") in chats._parts_open
        assert len(account_rows._opened) == 1
        heap_trim._forget_unused()
        assert ("acct", "d1") not in chats._parts_open and not account_rows._opened
    finally:
        chats.forget_parts()
        account_rows.forget()
        data_crypto._open_big.cache_clear()


def test_a_failing_round_does_not_end_the_thread(monkeypatch) -> None:
    calls: list[int] = []

    def boom(_compact: bool) -> None:
        calls.append(1)
        raise OSError("no heap")

    monkeypatch.setattr(heap_trim, "_give_back", boom)
    stop = threading.Event()
    waits = iter([False, False, False, True])
    monkeypatch.setattr(stop, "wait", lambda _s: next(waits), raising=False)
    heap_trim._give_back_loop(stop)
    assert len(calls) == 3


def test_the_give_back_thread_starts_once_and_not_on_a_mac(monkeypatch) -> None:
    monkeypatch.setattr(heap_trim, "_giving", None)
    monkeypatch.setattr(heap_trim.sys, "platform", "darwin")
    assert heap_trim.keep_giving_back() is False and heap_trim._giving is None
    monkeypatch.setattr(heap_trim.sys, "platform", "win32")
    stop = threading.Event()
    before = set(threading.enumerate())  # a test that started a plugin host in this process left its own
    try:
        assert heap_trim.keep_giving_back(stop) and heap_trim.keep_giving_back(stop)
        assert sum(t.name == "heap-give-back" for t in set(threading.enumerate()) - before) == 1
    finally:
        stop.set()
        heap_trim._giving.join(5)


@pytest.mark.skipif(sys.platform != "win32", reason="Windows heap")
def test_a_freed_300_mb_goes_back_to_windows() -> None:
    # 8 KB blocks: past pymalloc, inside the heap's low-fragmentation buckets.
    blocks = [bytearray(8 * 1024) for _ in range(300 * 128)]
    peak = heap_trim._private_bytes()
    blocks.clear()
    got = heap_trim.trim()
    dropped_mb = (peak - heap_trim._private_bytes()) / heap_trim.MB
    assert dropped_mb >= 150, (got, dropped_mb)
    assert got["took_ms"] < 2000


@pytest.mark.skipif(sys.platform != "win32", reason="Windows heap")
def test_trim_on_a_fragmented_heap_never_grows_it() -> None:
    # One survivor in 50 pins the buckets: trim can only give back whole free pages.
    blocks = [bytearray(8 * 1024) for _ in range(100 * 128)]
    keep = blocks[::50]
    blocks.clear()
    gc.collect()
    before = heap_trim._private_bytes()
    got = heap_trim.trim()
    assert got["freed_mb"] >= 0 and "error" not in got
    assert heap_trim._private_bytes() <= before + 8 * heap_trim.MB
    keep.clear()

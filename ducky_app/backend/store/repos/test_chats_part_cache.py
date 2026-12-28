"""Opened chat parts are kept process-wide, so a part is opened (DPAPI) once, not per read."""

from __future__ import annotations

import sys
import threading
import time
import zlib

import pytest

from backend.store import account_rows
from backend.store.repos import chats as repo

PROJECT = "proj_part_cache"


@pytest.fixture(autouse=True)
def _empty_cache():
    repo.forget_parts()
    yield
    repo.forget_parts()


def _counting_open(monkeypatch) -> list[str]:
    """Count part opens; the real open still runs."""
    calls: list[str] = []
    real = account_rows.open_blob

    def counted(raw: bytes, account: str) -> bytes:
        calls.append(account)
        return real(raw, account)

    monkeypatch.setattr(account_rows, "open_blob", counted)
    return calls


def _fake_open(monkeypatch) -> list[str]:
    """Parts as plain zlib (no key): for reader-level tests with made-up blobs."""
    calls: list[str] = []
    monkeypatch.setattr(account_rows, "open_blob", lambda raw, account: calls.append(account) or raw)
    return calls


def _result(seed: str, size: int = 20_000) -> str:
    line = f"{seed}: tool output line for the part cache\n"
    return (line * (size // len(line) + 1))[:size]


def _assistant(*texts: str) -> dict:
    blocks = [{"type": "tool_call", "id": f"c{i}", "name": "workspace_read_file", "status": "success",
               "arguments": {}, "result": {"ok": True, "text": t}} for i, t in enumerate(texts)]
    return {"role": "assistant", "content": "done", "ts": time.time(), "blocks": blocks}


def _drop_row_cache() -> None:
    # The keeper's chats fall out of the 8-chat row cache; this is that case.
    with repo._opened_lock:
        repo._opened.clear()
        repo._opened_size = 0


def test_a_thousand_reads_open_each_part_once(monkeypatch) -> None:
    texts = [_result("a"), _result("b"), _result("c")]
    messages = [{"role": "user", "content": "go", "ts": 1.0}, _assistant(*texts)]
    repo.conv_save(PROJECT, {"id": "pc1", "title": "pc1", "created": 1.0, "updated": 1.0}, messages=messages)
    repo.forget_parts()
    calls = _counting_open(monkeypatch)

    t0 = time.perf_counter()
    for _ in range(1000):
        _drop_row_cache()
        got = repo.messages_get("pc1")
        assert [b["result"]["text"] for b in got[1]["blocks"]] == texts
    took = time.perf_counter() - t0
    print(f"1,000 reads: opens {len(calls)} (was {3 * 1000}); {took * 1000:.0f} ms")
    assert len(calls) == 3


@pytest.mark.skipif(sys.version_info < (3, 13), reason="3.12 never frees an interned string")
def test_an_edit_text_is_one_object_across_names_rows_and_loads() -> None:
    texts = [("— line of the edited file\n" * 800)[:20_000] + str(i) for i in range(4)]  # 20 KB, wide

    def edit_row(i: int) -> dict:
        def edit() -> dict:  # fresh copies of the texts: equal, never the same object
            return {"path": "src/chat.css", "before": "".join(list(texts[i])), "after": "".join(list(texts[i + 1]))}
        block = {"type": "tool_call", "id": f"e{i}", "name": "Edit", "status": "success", "arguments": {},
                 "result": {"ok": True, "data": "", "hint": ""}, "file_edit": edit(), "file_edits": [edit()]}
        return {"role": "assistant", "content": "edited", "ts": time.time(), "blocks": [block]}

    repo.conv_save(PROJECT, {"id": "edits", "title": "edits", "created": 1.0, "updated": 1.0},
                   messages=[edit_row(i) for i in range(3)])
    seen: dict[str, list[str]] = {}
    for _ in range(2):
        _drop_row_cache()
        repo.forget_parts()
        for row in repo.messages_get("edits"):
            block = row["blocks"][0]
            for edit in (block["file_edit"], block["file_edits"][0]):
                for side in ("before", "after"):
                    seen.setdefault(edit[side], []).append(edit[side])
    assert sorted(seen) == sorted(texts[:4])
    for copies in seen.values():
        assert len(copies) >= 4 and all(c is copies[0] for c in copies), "one object per text"


def test_another_account_opens_the_same_digest_itself(monkeypatch) -> None:
    calls = _fake_open(monkeypatch)
    blob = zlib.compress(b'"secret"')
    for account in ("acct_a", "acct_a", "acct_b", "acct_b"):
        assert repo._part_reader(lambda: {"d1": blob}, account)("d1") == '"secret"'
    assert calls == ["acct_a", "acct_b"]
    assert repo._part_cached("acct_c", "d1") is None


def test_the_size_bound_holds_over_ten_thousand_parts(monkeypatch) -> None:
    _fake_open(monkeypatch)
    monkeypatch.setattr(repo, "_PARTS_MAX_BYTES", 200_000)
    packed = {f"d{i}": zlib.compress(("x%05d" % i * 20).encode()) for i in range(10_000)}
    read = repo._part_reader(lambda: packed, "acct")
    for i in range(10_000):
        assert read(f"d{i}") == "x%05d" % i * 20
    assert repo._parts_bytes == sum(sys.getsizeof(t) for t in repo._parts_open.values()) <= 200_000
    assert ("acct", "d9999") in repo._parts_open and ("acct", "d0") not in repo._parts_open


def test_a_part_bigger_than_the_cache_is_not_kept(monkeypatch) -> None:
    _fake_open(monkeypatch)
    monkeypatch.setattr(repo, "_PARTS_MAX_BYTES", 60)
    assert repo._part_reader(lambda: {"big": zlib.compress(b"y" * 50)}, "acct")("big") == "y" * 50
    assert repo._parts_bytes == 0 and not repo._parts_open


def test_a_whole_file_text_is_opened_each_time_not_kept(monkeypatch) -> None:
    """Dec 10 2026: four 3.8 MB file texts filled 31 of the cache's 32 MB."""
    _fake_open(monkeypatch)
    big = "—" + "f" * (600 * 1024)  # ~1.2 MB held: one wide character makes it 2 bytes a character
    packed = {"file": zlib.compress(big.encode()), "small": zlib.compress(b"s" * 100)}
    read = repo._part_reader(lambda: packed, "acct")
    assert read("file") == big and read("small") == "s" * 100
    assert repo._part_cached("acct", "file") is None
    assert repo._part_cached("acct", "small") == "s" * 100


def test_five_thousand_20_kb_parts_stay_under_32_mb_newest_kept(monkeypatch) -> None:
    _fake_open(monkeypatch)
    assert repo._PARTS_MAX_BYTES == 32 * 1024 * 1024
    packed = {f"d{i}": zlib.compress(_result(f"p{i}").encode()) for i in range(5000)}
    read = repo._part_reader(lambda: packed, "acct")
    for i in range(5000):
        read(f"d{i}")
    assert repo._parts_bytes == sum(sys.getsizeof(t) for t in repo._parts_open.values()) <= 32 * 1024 * 1024
    assert ("acct", "d4999") in repo._parts_open and ("acct", "d0") not in repo._parts_open


def test_wide_text_counts_its_real_bytes(monkeypatch) -> None:
    # One non-Latin-1 character makes every character 2 bytes: the bound counts those bytes.
    _fake_open(monkeypatch)
    monkeypatch.setattr(repo, "_PARTS_MAX_BYTES", 100_000)
    wide = "—" + "w" * 19_999  # 20,000 characters, ~40 KB
    packed = {f"d{i}": zlib.compress((wide + str(i)).encode()) for i in range(10)}
    read = repo._part_reader(lambda: packed, "acct")
    for i in range(10):
        read(f"d{i}")
    assert len(repo._parts_open) == 2  # 5 by character count; 2 by bytes
    assert repo._parts_bytes <= 100_000


def test_sixteen_threads_read_correct_text(monkeypatch) -> None:
    _fake_open(monkeypatch)
    monkeypatch.setattr(repo, "_PARTS_MAX_BYTES", 5_000)  # small: evictions race the reads
    packed = {f"d{i}": zlib.compress(f"part {i} ".encode() * 10) for i in range(500)}
    errors: list[str] = []

    def work(seed: int) -> None:
        read = repo._part_reader(lambda: packed, "acct")
        for n in range(2000):
            i = (n * 7 + seed) % 500
            if read(f"d{i}") != f"part {i} " * 10:
                errors.append(f"d{i}")

    threads = [threading.Thread(target=work, args=(s,)) for s in range(16)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert not errors
    assert repo._parts_bytes == sum(sys.getsizeof(t) for t in repo._parts_open.values()) <= 5_000


def test_last_reply_opens_only_the_tail(monkeypatch) -> None:
    old = [_assistant(_result(f"old{i}")) for i in range(20)]
    last = {"role": "assistant", "content": "  BLOCKED: needs the CLI  ", "ts": 2.0,
            "blocks": [{"type": "tool_call", "result": {"text": _result("tail")}}]}
    messages = [{"role": "user", "content": "go", "ts": 1.0}, *old, last,
                {"role": "assistant", "content": "", "ts": 3.0}]
    repo.conv_save(PROJECT, {"id": "pc2", "title": "pc2", "created": 1.0, "updated": 1.0}, messages=messages)
    repo.forget_parts()
    _drop_row_cache()
    calls = _counting_open(monkeypatch)
    assert repo.last_reply("pc2") == ("BLOCKED: needs the CLI", 22)
    assert len(calls) == 1  # the tail's one part; the 20 older replies stay closed
    assert repo.last_reply("no-such-chat") == ("", 0)


def test_parts_nobody_used_between_two_calls_go_and_the_read_one_stays(monkeypatch) -> None:
    calls = _fake_open(monkeypatch)
    packed = {f"d{i}": zlib.compress(f"part {i}".encode()) for i in range(3)}
    read = repo._part_reader(lambda: packed, "acct")
    for name in packed:
        read(name)
    repo.forget_unused()  # all three were just opened
    assert len(repo._parts_open) == 3
    assert read("d1") == "part 1"
    repo.forget_unused()
    assert list(repo._parts_open) == [("acct", "d1")]
    assert repo._parts_bytes == sys.getsizeof("part 1")
    repo.forget_unused()
    assert not repo._parts_open and repo._parts_bytes == 0
    assert read("d1") == "part 1" and len(calls) == 4  # opened again, the same text


def test_a_chat_nobody_used_leaves_the_row_cache_and_reads_back_the_same() -> None:
    _drop_row_cache()
    for name in ("quiet", "busy"):
        repo.conv_save(PROJECT, {"id": name, "title": name, "created": 1.0, "updated": 1.0},
                       messages=[{"role": "user", "content": "go", "ts": 1.0}, _assistant(_result(name))])
    before = repo.messages_get("quiet")
    repo.forget_unused()
    assert set(repo._opened) == {"quiet", "busy"}
    repo.messages_get("busy")
    repo.forget_unused()
    assert set(repo._opened) == {"busy"}
    assert repo._opened_size == sum(entry[2] for entry in repo._opened["busy"].values())
    assert repo.messages_get("quiet") == before


def test_a_missing_part_reads_as_none(monkeypatch) -> None:
    _fake_open(monkeypatch)
    assert repo._part_reader(lambda: {}, "acct")("nope") is None

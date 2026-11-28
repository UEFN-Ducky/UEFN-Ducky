"""The hammer guard: both backends count the same failures in a row per chat and tool,
normalize errors and write the STOP payload the same way."""

from __future__ import annotations

import backend.agent.hammer_guard as hg

_CALLS = [
    ["c1", "sync", 'Actor "B_7" not found at 12', False],
    ["c1", "status", "", True],
    ["c1", "sync", "Actor 'B_9' not found at 3", False],
    ["c2", "sync", "Actor 'B_9' not found at 3", False],
    ["c1", "sync", "actor   not found at", False],
    ["c1", "sync", "actor not found at", False],
    ["c1", "sync", "", True],
    ["c1", "sync", "actor not found", False],
    ["c1", "other", "x", False],
    ["", "sync", "e", False],
    ["", "sync", "e 2", False],
    ["", "sync", "E 3", False],
]
_NORMALIZE = ["", "  A\t\nB  ", "x" * 500, "é ÉÀ 'q' \"z\" 123", "it's 'a' \"b", "٣ digits"]
_PAYLOADS = [["boom", {"type": "object", "properties": {"n": {"type": "integer"}}}], ["é", None], ["", []]]


def test_hammer_parts_match(rust_store) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/lanes", {"calls": _CALLS, "normalize": _NORMALIZE, "payloads": _PAYLOADS})
    assert status == 200, ours
    hg.reset_all()
    counts = []
    for conv, tool, error, ok in _CALLS:
        token = hg.bind_conversation(conv)
        try:
            if ok:
                hg.note_success(tool)
                counts.append([0, False])
            else:
                n = hg.note_failure(tool, error)
                counts.append([n, hg.should_stop(n)])
        finally:
            hg.reset_conversation(token)
    hg.reset_all()
    assert ours["counts"] == counts
    assert ours["normalize"] == [hg.normalize_error(t) for t in _NORMALIZE]
    assert ours["payloads"] == [hg.stop_payload(e, s) for e, s in _PAYLOADS]

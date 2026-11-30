"""App services' Ducky sync (``app_services/ducky_sync.rs``) against
``frontend/ducky_sync.py``: what this Ducky answers another one, the slim copy of a chat's
rows, and the sidebar's panel calls."""

from __future__ import annotations

from typing import Any

import pytest

from .parity_harness import check_same


def _probe(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/app_services/{what}", body)
    assert status == 200, (what, reply)
    return reply


_ROWS = [
    {"id": 1, "role": "user", "text": "hi"},
    {"id": 2, "role": "tool", "text": "t" * 500},
    {"id": 3, "role": "", "text": "é" * 4100},
    {"id": 4, "role": "assistant", "text": "   "},
    {"role": "user", "text": 7},
    "junk",
    {"id": "5", "role": "tool"},
]


@pytest.mark.parametrize("rows", [_ROWS, [], {"not": "a list"}, None])
def test_slim_rows_are_the_same(rust_store, rows):
    from frontend.ducky_sync import slim_rows

    assert _probe(rust_store, "slim_rows", rows=rows) == slim_rows(rows)


def test_link_answers_are_the_same(rust_store, python):
    from frontend import ducky_sync

    status, made = python.call("create_conversation", "")
    assert status == 200, made
    assert _probe(rust_store, "sync_answer", name="ducky_sync_chats", args={}) == {"ok": True, "result": ducky_sync.chats_for_sync()}
    assert _probe(rust_store, "sync_answer", name="ducky_sync_duckies", args={}) == {"ok": True, "result": ducky_sync.duckies_for_sync()}
    for chat in ducky_sync.chats_for_sync()[:1] + [{"id": "missing"}]:
        theirs = ducky_sync.rows_for_sync(chat["id"])
        assert _probe(rust_store, "sync_answer", name="ducky_sync_rows", args={"conv_id": chat["id"]}) == {"ok": True, "result": theirs}


@pytest.mark.parametrize(("method", "args"), [
    ("ducky_sync_list", ()),
    ("ducky_sync_copy", ("key-1", "chat-1")),
    ("ducky_sync_copy", ()),
    ("ducky_sync_forget", ("   ",)),
    ("ducky_sync_forget", ()),
])
def test_signed_out_panel_calls_are_the_same(rust_store, python, method, args):
    check_same(python, rust_store, method, *args)

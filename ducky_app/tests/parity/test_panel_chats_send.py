"""``panel_chats/conversations.rs`` against ``panel_chats/conversations.py``: muting answers
and stores alike. The send methods (send, stop, steer, rewind) stay Python until the turn
runner moves, so nothing here drives a turn. Skips until the backend serves ``set_muted``."""

from __future__ import annotations

import pytest

from backend.store.repos import chats

_LIST = "_no_project"
_SCRIPT = [("hub", True), ("hub", False), ("chat", 1), ("chat", ""), ("nope", True), ("", True)]


def _fresh() -> None:
    from frontend.ui_web.chats import store

    store._repo()
    for cid, group in (("hub", True), ("chat", False)):
        chat = {"id": cid, "title": cid, "folder_id": "", "created": 1.0, "updated": 2.0, "sort_order": 1.0, "is_group": group}
        chats.conv_save(_LIST, chat, messages=None)


def _run(call) -> list:
    from frontend.ui_web.chats import saves

    out = []
    for cid, muted in _SCRIPT:
        answer = call("set_muted", cid, muted)
        saves.flush_chat_saves(cid)
        out.append((cid, muted, answer, (chats.conv_get(cid, with_messages=False) or {}).get("muted")))
    return out


def test_muting_answers_alike(rust_store, python) -> None:
    status, _ = rust_store.call("set_muted", "nope", True)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve set_muted yet")
    _fresh()
    theirs = _run(python.call)
    _fresh()
    ours = _run(rust_store.call)
    assert ours == theirs
    assert [row[3] for row in theirs] == [True, False, True, False, None, None]

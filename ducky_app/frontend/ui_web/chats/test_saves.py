"""Chat saves: stub guards, the delta start and run rows."""

from __future__ import annotations

import pytest

from frontend.ui_web.chats import saves


@pytest.fixture(autouse=True)
def _flushed():
    yield
    saves.flush_chat_saves()


def test_a_stub_or_a_copy_without_the_assistant_keeps_the_stored_rows() -> None:
    asst = {"role": "assistant", "content": "a"}
    user = {"role": "user", "content": "q"}
    assert saves._keeps_stored_rows([], [user]) is True
    assert saves._keeps_stored_rows([user], [user, asst]) is True
    assert saves._keeps_stored_rows([user, asst], [user, asst]) is False
    assert saves._disk_has_assistant_incoming_does_not([user], [user, asst]) is True
    assert saves._disk_has_assistant_incoming_does_not([user, asst], [user]) is False


def test_the_delta_starts_at_the_last_user_message_or_lower() -> None:
    msgs = [{"role": "user"}, {"role": "assistant"}, {"role": "user"}, {"role": "assistant"}]
    assert saves._delta_start(msgs, None) == 2
    assert saves._delta_start(msgs, 1) == 1
    assert saves._delta_start(msgs, 3) == 2
    assert saves._delta_start([], None) == 0


def test_a_run_row_is_found_after_the_last_user_message_only() -> None:
    # Each turn of a run shares the run's id: the row above a user message is an earlier turn's.
    msgs = [
        {"role": "assistant", "run_id": "r"},
        {"role": "user"},
        {"role": "assistant", "run_id": "r"},
    ]
    assert saves._run_row_index(msgs, "r") == 2
    assert saves._run_row_index(msgs[:2], "r") == -1
    assert saves._run_row_index(msgs, "") == -1
    assert saves._run_row_index(msgs, "other") == -1


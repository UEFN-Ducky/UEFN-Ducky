"""An agent answers the next file picker, so a plugin's import flow can be checked without a person."""

from __future__ import annotations

import time

from frontend.ui_web import picker_queue as q


def test_the_next_pick_returns_the_queued_files_once(tmp_path, monkeypatch) -> None:
    # Oct 12 2026: a panel builder's import step waited on the person to click the Windows picker.
    clip = tmp_path / "clip.mp4"
    clip.write_bytes(b"x")
    assert not q.queue_pick([str(tmp_path / "missing.mp4")])["ok"]
    assert q.queue_pick([str(clip)])["ok"]
    assert q.take_queued_pick() == [str(clip)]
    assert q.take_queued_pick() is None  # used once
    assert q.queue_pick([], cancel=True)["next_pick"] == "cancel"
    assert q.take_queued_pick() == []  # as when the person cancels


def test_a_queued_answer_expires(tmp_path, monkeypatch) -> None:
    clip = tmp_path / "clip.mp4"
    clip.write_bytes(b"x")
    q.queue_pick([str(clip)])
    real = time.time()
    monkeypatch.setattr(q.time, "time", lambda: real + q.QUEUE_S + 1)
    assert q.take_queued_pick() is None

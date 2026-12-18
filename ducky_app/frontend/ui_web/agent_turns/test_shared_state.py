"""One session per chat however many threads ask, and held sends are kept and run as sent."""

from __future__ import annotations

import threading
import time
from types import SimpleNamespace

from frontend.ui_web.agent_turns import pending, state


def test_racing_threads_get_one_session_per_chat(monkeypatch) -> None:
    monkeypatch.setattr(state, "_sessions", {})
    start = threading.Barrier(8)
    got: list[object] = []

    def ask() -> None:
        start.wait()
        got.append(state._session("same-chat"))

    threads = [threading.Thread(target=ask) for _ in range(8)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert len({id(s) for s in got}) == 1


def test_a_repeated_held_message_is_kept_once_and_a_person_s_runs_as_theirs(monkeypatch) -> None:
    import frontend.notifications as notifications
    from frontend.ui_web.agent_turns import routing

    monkeypatch.setattr(pending, "_held_messages", {})
    monkeypatch.setattr(notifications, "alert", lambda *a, **k: None)
    conv = SimpleNamespace(id="c9", title="Builder")
    pushed: list[dict] = []
    for _ in range(2):
        pending._hold_for_model(conv, "yes", "agent", None, "", None, "No model.", pushed.append)
    pending._hold_for_model(conv, "go on", "agent", None, "lead-1", "lead-1", "No model.", pushed.append)
    # The same text delivered again while the chat waits is the same send: kept once.
    assert pending.held_for_model("c9") == 2

    runs: list[tuple[str, bool]] = []
    monkeypatch.setattr(routing, "run_message", lambda cid, text, *a, **k: runs.append((text, k["queue_if_busy"])))
    assert pending.release_held_for_model("c9") == 2
    deadline = time.monotonic() + 5
    while len(runs) < 2 and time.monotonic() < deadline:
        time.sleep(0.01)
    assert runs == [("yes", False), ("go on", True)]

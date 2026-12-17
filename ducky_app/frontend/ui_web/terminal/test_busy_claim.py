"""One command at a time per terminal: background runs never type into a busy one, and two
approved commands racing for an idle one start exactly one."""

from __future__ import annotations

import threading
from types import SimpleNamespace

from frontend.ui_web.terminal.manager import TerminalManager
from frontend.ui_web.terminal.session import TerminalSession


def test_a_background_run_into_a_busy_terminal_is_refused() -> None:
    session = TerminalSession(shell="bash", cwd="C:/repo")
    written: list[str] = []
    session.write = written.append  # type: ignore[method-assign]
    session.set_busy(True)
    result = session.run_command("npm run dev", background=True)
    assert result["ok"] is False and result["error"] == "session busy"
    assert written == []


def test_the_manager_refuses_a_background_request_while_busy() -> None:
    mgr = TerminalManager()
    session = TerminalSession(shell="bash", cwd="C:/repo")
    mgr._sessions[session.id] = SimpleNamespace(session=session, chat="", run_owned=False)  # type: ignore[assignment]
    session.set_busy(True)
    out = mgr.request_command(session.id, "npm run dev", background=True, push_pending=False)
    assert out["fail"] == "busy"


def test_two_claims_at_once_give_exactly_one_owner() -> None:
    session = TerminalSession(shell="bash", cwd="C:/repo")
    start = threading.Barrier(8)
    won: list[bool] = []

    def claim() -> None:
        start.wait()
        won.append(session.try_set_busy())

    threads = [threading.Thread(target=claim) for _ in range(8)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert won.count(True) == 1
    assert session.is_busy()

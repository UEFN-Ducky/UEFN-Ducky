"""Outside-agent terminal calls reach the window and retain approval semantics."""
import io
import json
import threading
import urllib.error
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from backend.tools.panel import ducky_panel_terminal as tools
from backend.tools.panel import permission_prompt as permissions
from frontend.ui_web import terminal
from frontend.ui_web.agent_turns.testing import patch_turns
from frontend.ui_web.terminal.manager import TerminalManager


class Window:
    """Ducky-Backend's terminal methods, answered by a Python manager."""

    def __init__(self, mgr):
        self.mgr = mgr

    def terminal_spawn(self, shell, cwd="", **kw):
        return self.mgr.spawn(shell=shell, cwd=cwd or None, **kw)

    def terminal_kill(self, session_id):
        return self.mgr.kill(session_id)

    def terminal_hold(self, session_id):
        self.mgr.hold(session_id)
        return {"ok": True}

    def terminal_let_go(self, session_id):
        self.mgr.let_go(session_id)
        return {"ok": True}

    def terminal_list(self):
        return {"sessions": self.mgr.list_sessions()}

    def terminal_read_output(self, session_id, max_chars=8000):
        return self.mgr.read_output(session_id, max_chars=max_chars)

    def terminal_request_command(self, session_id, command, agent_run=False, **kw):
        run = self.mgr.run_agent_command if agent_run else self.mgr.request_command
        return run(session_id, command, **kw)


@pytest.fixture
def forwarded(monkeypatch):
    mgr = TerminalManager()
    session = Mock(cwd="C:/repo", shell="powershell")
    session.is_busy.return_value = False
    session.is_alive.return_value = True
    session.run_command.return_value = {"ok": True, "exit_code": 0, "output_tail": "done"}
    session.read_output_tail.return_value = "done"
    monkeypatch.setattr(mgr, "get_session", lambda sid: session if sid == "s1" else None)
    monkeypatch.setattr(mgr, "list_sessions", lambda: [{"session_id": "s1", "cwd": "C:/repo"}])
    monkeypatch.setattr(terminal, "get_terminal_manager", lambda: mgr)
    patch_turns(monkeypatch, "get_panel_push", lambda: None)
    monkeypatch.setattr(tools, "tool_json", lambda value, **kw: json.dumps(value))
    monkeypatch.setattr(tools, "_terminal_chat", lambda conv: "bound-chat")
    monkeypatch.setattr(permissions, "allows_everything", lambda chat: False)
    from backend.automations import runner
    monkeypatch.setattr(runner, "typed_command_approved", lambda command: False)
    calls = []
    api = Window(mgr)

    def urlopen(request, timeout):
        name = request.full_url.rsplit("/", 1)[1]
        args = json.loads(request.data)["args"]
        calls.append((name, args, timeout))
        result = getattr(api, name)(**args)
        return io.BytesIO(json.dumps({"ok": True, "result": result}).encode())

    monkeypatch.setattr("urllib.request.urlopen", urlopen)
    return SimpleNamespace(mgr=mgr, session=session, calls=calls, api=api)


def test_open_list_read_close_use_window(forwarded, monkeypatch):
    mgr = forwarded.mgr
    monkeypatch.setattr(mgr, "spawn", Mock(return_value={"ok": True, "session_id": "s1"}))
    monkeypatch.setattr(mgr, "kill", Mock(return_value={"ok": True}))
    assert json.loads(tools.ducky_terminal_open()) == {"ok": True, "session_id": "s1"}
    assert mgr.spawn.call_args.kwargs["push_open"] is True
    assert mgr.spawn.call_args.kwargs["conv_id"] == "bound-chat"
    assert json.loads(tools.ducky_terminal_list())["sessions"][0]["session_id"] == "s1"
    assert json.loads(tools.ducky_terminal_read_output(" s1 ", 1))["output"] == "done"
    forwarded.session.read_output_tail.assert_called_with(max_chars=500)
    assert json.loads(tools.ducky_terminal_close(" s1 "))["ok"]
    mgr.kill.assert_called_once_with("s1")
    assert [c[0] for c in forwarded.calls] == ["terminal_spawn", "terminal_list", "terminal_read_output", "terminal_kill"]


def test_a_runs_hold_from_the_tool_server_reaches_the_window(forwarded):
    # Oct 28 2026: a run in the tool server held its own empty manager; the window's
    # reaper closed the release terminal between steps.
    let_go = tools._terminal_manager().hold("s1")
    assert "s1" in forwarded.mgr._held
    let_go()
    assert "s1" not in forwarded.mgr._held
    assert [c[0] for c in forwarded.calls] == ["terminal_hold", "terminal_let_go"]


@pytest.mark.parametrize("approve", [True, False])
def test_popup_allow_and_deny_return_result(forwarded, approve):
    events = []
    def push(event):
        events.append(event)
        # Decide after the runner has begun waiting, just like the UI.
        def decide():
            if approve:
                forwarded.mgr.approve_command(event["request_id"])
            else:
                forwarded.mgr.reject_command(event["request_id"], "refused")
        threading.Timer(0.03, decide).start()
    forwarded.mgr.set_push(push)
    result = json.loads(tools.ducky_terminal_run("s1", "echo done"))
    assert events[0]["type"] == "terminal_command_pending"
    assert events[0]["conv_id"] == "bound-chat"
    assert result["ok"] is approve
    if approve:
        assert result["exit_code"] == 0 and result["output_tail"] == "done"
        forwarded.session.run_command.assert_called_once()
    else:
        assert result["error"] == "refused" and result["fail"] == "not_approved"
        forwarded.session.run_command.assert_not_called()
    assert forwarded.calls[-1][2] == 450.0


@pytest.mark.parametrize("background,wait", [(False, True), (True, True), (False, False)])
def test_allow_everything_and_background(forwarded, monkeypatch, background, wait):
    events = []
    forwarded.mgr.set_push(events.append)
    monkeypatch.setattr(permissions, "allows_everything", lambda chat: chat == "bound-chat")
    result = json.loads(tools.ducky_terminal_run(
        "s1", "echo done", background=background, wait=wait, command_timeout_s=180,
    ))
    assert result["ok"] and not events
    assert forwarded.calls[-1][2] == (330.0 if wait and not background else 150.0)
    assert forwarded.calls[-1][1]["command_timeout_s"] == 180
    if background or not wait:
        assert result["status"] == "running"
        assert json.loads(tools.ducky_terminal_read_output("s1"))["output"] == "done"


def test_allow_everything_runs_a_push_in_an_ai_plugin(forwarded, monkeypatch):
    # Oct 22 2026: the old local-only refusal stopped an agent pushing the Anthropic plugin.
    monkeypatch.setattr(permissions, "allows_everything", lambda chat: True)
    result = json.loads(tools.ducky_terminal_run("s1", "git -C C:/x/uefn-plugin-anthropic push"))
    assert result["ok"] and result["exit_code"] == 0
    assert [c[0] for c in forwarded.calls] == ["terminal_request_command"]


@pytest.mark.parametrize("setup,fail,error", [
    (lambda s: setattr(s.run_command, "return_value", {"ok": True, "exit_code": 1, "output_tail": ""}),
     "exit_nonzero", "Command failed (exit code 1)."),
    (lambda s: setattr(s.is_busy, "return_value", True), "busy", "session busy"),
    (lambda s: setattr(s.run_command, "return_value", {"ok": False, "error": "command timed out"}),
     "timeout", "command timed out"),
    (lambda s: setattr(s.run_command, "return_value", {"ok": False, "error": "pty gone"}), "error", "pty gone"),
])
def test_a_failed_run_says_what_kind_of_failure(forwarded, monkeypatch, setup, fail, error):
    # Oct 29 2026: a third of terminal runs counted as failed; a non-zero exit looked like a crash.
    monkeypatch.setattr(permissions, "allows_everything", lambda chat: True)
    setup(forwarded.session)
    result = json.loads(tools.ducky_terminal_run("s1", "npm test"))
    assert result["ok"] is False and result["fail"] == fail and result["error"] == error


def test_a_run_in_a_closed_terminal_is_not_found(forwarded, monkeypatch):
    monkeypatch.setattr(permissions, "allows_everything", lambda chat: True)
    result = json.loads(tools.ducky_terminal_run("gone", "npm test"))
    assert result["ok"] is False and result.get("fail") == "not_found"


def test_an_unanswered_card_is_a_timeout(forwarded):
    result = forwarded.mgr.run_agent_command("s1", "npm test", conv_id="c1", approval_timeout_s=1)
    assert result == {"ok": False, "fail": "timeout", "error": "command not approved (timed out)"}


def test_an_agent_reads_plain_terminal_text(forwarded):
    forwarded.session.read_output_tail.return_value = "\x1b[32mbuilt\x1b[0m\r\n 10%\r100%\r\n"
    assert json.loads(tools.ducky_terminal_read_output("s1"))["output"] == "built\n100%\n"


def test_window_unavailable_never_creates_local_terminal(forwarded, monkeypatch):
    def unavailable(*a, **kw):
        raise urllib.error.URLError("connection refused")
    monkeypatch.setattr("urllib.request.urlopen", unavailable)
    monkeypatch.setattr(terminal, "get_terminal_manager", Mock(side_effect=AssertionError("local terminal")))
    result = json.loads(tools.ducky_terminal_open())
    assert result["ok"] is False and "window terminal unavailable" in result["error"]


def test_reopening_in_a_chat_reuses_its_idle_terminal(monkeypatch, tmp_path):
    """Agents that call ducky_terminal_open every turn stacked a new shell each time
    (a 60-80 MB PowerShell, a conhost and a socket bridge) until the tabs were closed."""
    from frontend.ui_web.terminal import manager as manager_mod

    spawned = []

    class FakeSession:
        def __init__(self, *, shell, cwd, title="", hidden=False, spawn_argv=None, env_extra=None, agent=False):
            self.id = f"t{len(spawned) + 1}"
            self.shell, self.cwd, self.title, self.hidden = shell, cwd, title or shell, hidden
            self.port, self.ws_url, self._exit_code = 0, "", None
            self.alive, self.running = True, False

        def spawn(self):
            spawned.append(self)

        def is_alive(self):
            return self.alive

        def has_running_command(self):
            return self.running

        def left_running(self):
            return ""

        def to_dict(self):
            return {"session_id": self.id, "shell": self.shell, "cwd": self.cwd, "alive": self.alive}

    class FakeBridge:
        port, ws_url = 1, "ws://127.0.0.1:1"

        def __init__(self, **_kwargs):
            pass

        def start(self):
            pass

        def stop(self):
            pass

    monkeypatch.setattr(manager_mod, "TerminalSession", FakeSession)
    monkeypatch.setattr(manager_mod, "TerminalBridge", FakeBridge)
    # The shell asked for is the shell it gets (on Linux with no pwsh, an agent's powershell is bash).
    monkeypatch.setattr(manager_mod, "agent_shell", manager_mod.shell_label)
    mgr, events, chat = TerminalManager(), [], ["chat-1"]
    monkeypatch.setattr(terminal, "get_terminal_manager", lambda: mgr)
    patch_turns(monkeypatch, "get_panel_push", lambda: events.append)
    monkeypatch.setattr(tools, "tool_json", lambda value, **kw: json.dumps(value))
    monkeypatch.setattr(tools, "_terminal_chat", lambda conv: chat[0])

    def open_id(shell="powershell", cwd=str(tmp_path)):
        out = json.loads(tools.ducky_terminal_open(shell=shell, cwd=cwd))
        assert out["ok"], out
        return out["session_id"]

    assert {open_id() for _ in range(5)} == {"t1"}
    assert len(spawned) == 1
    assert [e["type"] for e in events] == ["terminal_open"] * 5  # each call still lists it
    # Listed in the header, never opened as a tab over the chat the person is reading.
    assert all(e["activate"] is False for e in events)
    # Busy, dead, another shell, folder or chat: a new terminal, as before.
    spawned[0].running = True
    assert open_id() == "t2"
    spawned[1].alive = False
    assert open_id() == "t3"
    assert open_id(shell="bash") == "t4"
    assert open_id(cwd=str(tmp_path.parent)) == "t5"
    chat[0] = "chat-2"
    assert open_id() == "t6"
    assert len(mgr._sessions) == 6


def test_window_process_uses_local_manager(forwarded, monkeypatch):
    push = Mock()
    patch_turns(monkeypatch, "get_panel_push", lambda: push)
    assert tools._terminal_manager() is forwarded.mgr
    assert forwarded.mgr._push is push


def test_existing_ui_request_still_queues(forwarded):
    events = []
    forwarded.mgr.set_push(events.append)
    result = forwarded.api.terminal_request_command("s1", "echo done")
    assert result["status"] == "pending_approval"
    assert events[0]["type"] == "terminal_command_pending"
    forwarded.session.run_command.assert_not_called()



def test_real_loopback_background_output_after_sixty_seconds(monkeypatch, tmp_path):
    """A long shell run survives the HTTP return and is readable through the window."""
    import sys
    import time
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    if sys.platform == "win32":
        pytest.importorskip("winpty")
        shell, command = "powershell", "Start-Sleep -Seconds 61; Write-Output ('DUCKY_LONG_' + 'FINISHED')"
    else:
        pytest.importorskip("ptyprocess")
        shell, command = "bash", 'sleep 61; echo DUCKY_LONG_""FINISHED'
    mgr = TerminalManager()
    events = []
    mgr.set_push(events.append)
    monkeypatch.setattr(terminal, "get_terminal_manager", lambda: mgr)
    patch_turns(monkeypatch, "get_panel_push", lambda: None)
    monkeypatch.setattr(tools, "tool_json", lambda value, **kw: json.dumps(value))
    monkeypatch.setattr(tools, "_terminal_chat", lambda conv: "test-chat")
    monkeypatch.setattr(permissions, "allows_everything", lambda chat: True)
    api = Window(mgr)

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            args = json.loads(self.rfile.read(int(self.headers["Content-Length"])))["args"]
            result = getattr(api, self.path.rsplit("/", 1)[-1])(**args)
            body = json.dumps({"ok": True, "result": result}).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    monkeypatch.setattr(tools, "PANEL_LISTENER_PORT", server.server_port + 1)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        opened = json.loads(tools.ducky_terminal_open(shell=shell, cwd=str(tmp_path)))
        assert opened["ok"], opened
        sid = opened["session_id"]
        assert events[0]["type"] == "terminal_open"
        assert json.loads(tools.ducky_terminal_list())["sessions"][0]["session_id"] == sid
        started = time.monotonic()
        result = json.loads(tools.ducky_terminal_run(sid, command, background=True))
        assert result["ok"] and result["status"] == "running", result
        assert time.monotonic() - started < 10
        deadline = started + 90
        while time.monotonic() < deadline:
            output = json.loads(tools.ducky_terminal_read_output(sid))
            assert output["ok"], output
            if "DUCKY_LONG_FINISHED" in output["output"]:
                break
            time.sleep(1)
        else:
            pytest.fail(f"Missing long-run output: {output}")
        assert time.monotonic() - started > 60
        assert not [e for e in events if e["type"] == "terminal_command_pending"]
        assert json.loads(tools.ducky_terminal_close(sid))["ok"]
    finally:
        mgr.shutdown_all()
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def test_linux_output_streams_line_by_line(tmp_path):
    """Each line reaches the panel as it is printed, not when the command ends."""
    import sys
    import time

    if sys.platform == "win32":
        pytest.skip("Linux pty terminal")
    pytest.importorskip("ptyprocess")
    from frontend.ui_web.terminal.session import TerminalSession

    seen: list[tuple[float, str]] = []
    session = TerminalSession(shell="bash", cwd=str(tmp_path), agent=True,
                              on_output=lambda text: seen.append((time.monotonic(), text)))
    session.spawn()
    try:
        out = session.run_command("for i in 1 2 3; do echo STREAM_$i; sleep 0.5; done", timeout_s=20)
        assert out["ok"] and out["exit_code"] == 0, out
        assert out["output_tail"] == "STREAM_1\nSTREAM_2\nSTREAM_3"

        def first(line):
            # A line can arrive split over two chunks ("STREAM_1\r" then "\n"): match the joined text.
            joined = ""
            for t, text in seen:
                joined += text
                if line + "\r\n" in joined:
                    return t
            raise AssertionError(f"{line} never reached the panel: {seen!r}")

        assert first("STREAM_3") - first("STREAM_1") >= 0.8
    finally:
        session.kill()


def test_a_chat_less_agent_terminal_reaches_the_window_as_an_agents(forwarded, monkeypatch):
    # Nov 5 2026 soak: an agent host's call with no identity opened a terminal the window
    # took for the person's own (from_agent was dropped), so the reaper never closed it.
    monkeypatch.setattr(tools, "_terminal_chat", lambda conv: "")
    monkeypatch.setattr(forwarded.mgr, "spawn", Mock(return_value={"ok": True, "session_id": "s2"}))
    tools.ducky_terminal_open(shell="powershell")
    assert forwarded.mgr.spawn.call_args.kwargs["from_agent"] is True
    assert forwarded.mgr.spawn.call_args.kwargs["conv_id"] == ""

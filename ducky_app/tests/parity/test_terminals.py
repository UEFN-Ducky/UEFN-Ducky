"""Terminals: the command card's rule, the commit guard, the agent runs' memory split and
what an agent reads of a terminal give the same answers from both backends; a terminal
opened, run in, read and closed answers the same. Shells run in a temp folder with no
window; nothing touches the person's own terminals or repos."""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest

from .parity_harness import plain

_SHELL = "powershell" if sys.platform == "win32" else "bash"
_COMMANDS = (
    "", "git status", "git -C repo status --short", "npm run test -- --watch", "C:/Tools/Python.EXE -m pytest", "py -3 tools/x.py",
    'echo "hi there" more', "git status && git push", "ls | grep x", "echo $(whoami)", "git push origin HEAD:main", "git -C ../r push",
    "git -c core.x=1 reset --hard", "git clean -fdx", "git commit -m x --amend", "rm -rf build", "Remove-Item x", "npm publish",
    "py release/publish_app.py", "gh pr create", "taskkill /F /IM x.exe", "cargo build --force", "echo x > file", "git 'commit",
    "GIT STATUS", "cargo check -p backend", "cargo test & python evil.py", "cargo test (iex x)", "cargo test %PATH%",
    'python -c "print(1)"', "powershell -Command x", "node -e x", "cmd /c dir",
)  # fmt: skip


def _probe(rust_store: Any, what: str, **body: Any) -> Any:
    status, answer = rust_store.request(f"/__rs/terminals/{what}", body)
    assert status == 200, answer
    return answer


def test_the_cards_rule_and_its_risk_are_pythons(rust_store) -> None:
    from backend.tools.panel import permission_prompt, terminal_approval

    for command in _COMMANDS:
        assert _probe(rust_store, "rule_label", command=command) == terminal_approval.describe_command(command)["rule_label"], command
        assert _probe(rust_store, "risk", command=command) == permission_prompt._risk(command), command


def _git(repo: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True,
                   creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))


@pytest.fixture
def repo(tmp_path) -> Path:
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-q")
    _git(repo, "-c", "user.email=t@example.com", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "start")
    for rel in ("ducky_app/backend/a/x.py", "ducky_app/frontend/ui_web/y.py", "ducky_app/backend/tools/z.py", "ducky_app/tests/t.py",
                "ducky_app/frontend/x.py", "notes.md", "sub/deep/n.txt"):
        (repo / rel).parent.mkdir(parents=True, exist_ok=True)
        (repo / rel).write_text("x\n", encoding="utf-8")
    _git(repo, "add", "notes.md")
    return repo


def test_the_commit_guard_sees_the_same_files_and_warns_the_same(rust_store, repo) -> None:
    from frontend.ui_web.terminal import commit_guard

    commands = (
        "git status", "git commit -m 'Fix the login retry'", "git add ducky_app && git commit -m 'General fixes and improvements'",
        "git add -A; git commit -m wip", "git add sub/deep && git commit -m 'Add notes'", "cd sub && git add deep/*.txt && git commit -m x",
        'git commit -am "one" --message=two -mfour', "git -C . commit -a -m 'Tidy up'",
    )  # fmt: skip
    for command in commands:
        top, files = commit_guard.to_commit(command, str(repo))
        ours = _probe(rust_store, "to_commit", command=command, cwd=str(repo))
        assert ours[1] == files, command
        assert (Path(ours[0]).resolve() if ours[0] else "") == (Path(top).resolve() if top else ""), command
        assert _probe(rust_store, "warn", command=command, cwd=str(repo), conv_id="chat-1") == commit_guard.warn(command, str(repo), "chat-1"), command
        assert _probe(rust_store, "messages", command=command) == commit_guard._messages(command), command
    files = commit_guard.to_commit("git add -A && git commit -m x", str(repo))[1]
    assert _probe(rust_store, "packages", files=files) == commit_guard.packages(files)


def test_the_memory_split_and_heavy_runs_are_pythons(rust_store) -> None:
    from frontend.ui_web.terminal import resource_guard as guard

    for numbers in ([40_000, 20_000, 5_000, 32_768, 0], [40_000, 20_000, 5_000, 65_536, 12_000], [1_000, 20_000, 0, 16_384, 0], [0, 0, 0, 0, 1]):
        limit, used, agents, ram, uefn = numbers
        expected = guard.budget_mb(commit_limit_mb=limit, commit_used_mb=used, agent_used_mb=agents, ram_mb=ram, uefn_mb=uefn)
        assert _probe(rust_store, "budget", numbers=numbers) == expected, numbers
    for budget, used in ((20_000, [10, 10, 10, 10, 10, 10, 10, 6000]), (0, [5, 5]), (100, []), (9_999, [3000, 1, 7000]), (5_000, [-4, 0])):
        assert _probe(rust_store, "fill", budget=budget, used=used) == guard.fill_mb(budget, used), (budget, used)
    for command in ("py -3 -m pytest -q", "CARGO build", "pnpm build", "pnpm run build", "git status", "npm run lint"):
        assert _probe(rust_store, "heavy", command=command) == guard.is_heavy(command), command


def test_an_agent_reads_the_same_text_of_a_terminal(rust_store) -> None:
    from frontend.ui_web.terminal.session import agent_command_output, plain_terminal_text

    raw = "$ x\r\n__DUCKY_BEGIN_ab12__\r\n\x1b[32mok\x1b[0m\r\nprogress 10%\rprogress 99%\r\n__DUCKY_DONE_ab12__0__\r\n$ \x1b]0;title\x07é\ufffd"
    for text, tag in ((raw, "ab12"), (raw, ""), (raw, "zz"), ("__DUCKY_BEGIN_aa__\nfirst\n__DUCKY_DONE_bb__1__\nmore", "aa"),
                      ("plain\n__DUCKY_DONE_cc__-1__\n", ""), ("a\tb  \r\nc\x07d\x1bM", ""), ("x" * 9000, "")):
        assert _probe(rust_store, "plain", text=text) == plain_terminal_text(text)
        assert _probe(rust_store, "agent_output", text=text, tag=tag) == agent_command_output(text, tag), (text[:40], tag)


def test_the_terminal_tools_refuse_and_hint_as_python_does(rust_store) -> None:
    from backend.tools.panel.ducky_panel_terminal import early_return_hint, hides_output

    for command in ("pytest -q | Select-Object -Last 15", "x | select -first 3", "x |tail -n 5", "x | HEAD", "x | Out-Null", "x | out-string",
                    "x | more", "x | tee log", "git log --oneline", "x | tailwind", "", "echo a|head"):  # fmt: skip
        assert _probe(rust_store, "hides_output", command=command) == hides_output(command), command
    for result in ({"still_running": True, "session_id": "ab"}, {"waiting_for_approval": True}, {"ok": True},
                   {"still_running": True, "read_with": "kept"}, {"still_running": 0, "session_id": "x"}):  # fmt: skip
        assert _probe(rust_store, "early_return_hint", result=result) == early_return_hint(dict(result)), result


def test_a_workflows_typed_command_needs_no_card_and_nothing_else_does(rust_store) -> None:
    """runner.typed_command_approved / run_chat: only the exact typed command of a held grant
    skips the card; another command, a made-up grant or no grant asks (no chat here allows everything)."""
    grant = {"typed_command": "npm test", "run_chat": "parity-chat-never-allowed"}
    assert _probe(rust_store, "auto_approved", grant=grant, command="npm test", chat="") is True
    assert _probe(rust_store, "auto_approved", grant=grant, command="npm test && git push", chat="") is False
    assert _probe(rust_store, "auto_approved", grant=grant, command="npm test ", chat="parity-chat-x") is False
    assert _probe(rust_store, "auto_approved", grant={"typed_command": "", "run_chat": ""}, command="", chat="") is False
    assert _probe(rust_store, "auto_approved", made_up="not-a-grant", command="npm test", chat="") is False


def test_always_allow_on_a_card_is_kept_for_the_chat(rust_store, tmp_path) -> None:
    """1.2.534 ran the command and forgot the answer: the next run asked again."""
    from backend.tools.panel import permission_prompt, terminal_approval

    def call(method: str, *args: Any) -> Any:
        status, reply = plain(rust_store.call(method, *args))
        assert status == 200 and reply["ok"] is True, f"{method}{args}: {reply}"
        return reply["result"]

    sids: list[str] = []

    def answer(conv: str, command: str, scope: str) -> str:
        # One terminal per card: an approved command runs and keeps its terminal busy.
        sids.append(call("terminal_spawn", _SHELL, str(tmp_path), "Always")["session_id"])
        card = call("terminal_request_command", sids[-1], command, "test", conv)
        assert card.get("request_id"), card
        return call("terminal_approve_command", card["request_id"], scope, "")["saved"]

    try:
        assert answer("chat-always", "git status", "always") == "always"
        assert answer("chat-all", "git log --oneline", "all") == "all"
        assert answer("chat-push", "git push", "always") == "once"  # never remembered: a push asks every time
        assert terminal_approval.allows("chat-always", "git status") is True
        assert _probe(rust_store, "auto_approved", made_up="", command="git status", chat="chat-always") is True
        assert _probe(rust_store, "auto_approved", made_up="", command="git diff", chat="chat-always") is False
        assert permission_prompt.allows_everything("chat-all") is True
    finally:
        for sid in sids:
            call("terminal_kill", sid)


_IGNORE = ("session_id", "tab_id", "ws_url", "request_id", "cwd", "created_at")


def _python_closes_for_team(asked: bool, force: bool, background: bool, children: bool, busy: bool, quiet: float) -> bool:
    """Python's close_chat_terminals on one made-up terminal of one made-up chat."""
    import threading
    from types import SimpleNamespace

    from frontend.ui_web.terminal.manager import TerminalManager

    session = SimpleNamespace(
        id="t-1", last_activity=1000.0 - quiet,
        background_alive=lambda snapshot=None: background,
        has_running_command=lambda snapshot=None: busy or children,
    )
    killed: list[str] = []
    fake = SimpleNamespace(
        _lock=threading.Lock(), _sessions={"t-1": SimpleNamespace(session=session, chat="parity-team-seat")},
        _pending={"r-1": SimpleNamespace(session_id="t-1")} if asked else {},
        kill=lambda sid: killed.append(sid) or {"ok": True},
    )
    return TerminalManager.close_chat_terminals(fake, ["parity-team-seat"], now=1000.0, force=force) == ["t-1"] == killed


def test_closing_a_teams_terminals_keeps_the_same_ones(rust_store) -> None:
    import itertools

    for asked, force, ran, kids, busy in itertools.product((False, True), repeat=5):
        for quiet in (0.0, 5.0, 59.9, 60.0, 61.0, 3600.0):
            row = dict(asked=asked, force=force, background=ran, children=kids, busy=busy, quiet=quiet)
            assert _probe(rust_store, "closes_for_team", **row) == _python_closes_for_team(**row), row
    # Python can't fail to tell (an unreadable list reads as nothing running); Rust keeps it.
    assert _probe(rust_store, "closes_for_team", asked=False, force=False, background=None, children=False, busy=False, quiet=3600.0) is False


def _python_background_alive(ran_background: bool, ps_runs_open: bool, before: list[int], procs: list[list[int]], shell: int) -> bool:
    """Python's background_alive and its process walk on a made-up shell and process list."""
    from types import SimpleNamespace

    from frontend.ui_web.terminal.session import TerminalSession

    children: dict[int, list[int]] = {}
    for pid, ppid in procs:
        children.setdefault(ppid, []).append(pid)
    snapshot = lambda: (children, {})  # noqa: E731
    fake = SimpleNamespace(
        ran_background=ran_background, is_alive=lambda: True, _ps_bg_tags={"ab12"} if ps_runs_open else set(),
        _bg_before=set(before), _bg_idle=False, _pty=SimpleNamespace(pid=shell), _job=None,
    )
    fake._descendants = lambda snapshot=None: TerminalSession._descendants(fake, snapshot)
    return TerminalSession.background_alive(fake, snapshot)


def test_a_background_command_still_runs_by_the_same_rule(rust_store) -> None:
    tree = [[10, 1], [20, 10], [30, 20], [40, 1]]
    for ran in (False, True):
        for ps_open in (False, True):
            for before, procs in (([20], tree), ([20], tree[:2]), ([], tree[:2]), ([20, 30], tree), ([], [[10, 1]])):
                row = dict(ran_background=ran, ps_runs_open=ps_open, before=before, procs=procs, shell=10)
                assert _probe(rust_store, "background_alive", **row) == _python_background_alive(**row), row
    # A list that doesn't show the shell can't tell (Python reads it as nothing running).
    assert _probe(rust_store, "background_alive", ran_background=True, ps_runs_open=False, before=[], procs=[], shell=10) is None


def _same_shape(value: Any) -> Any:
    """A result without the ids and folders that differ by nature."""
    if isinstance(value, dict):
        # the saved answers are a Windows PC's: its shell stands for the one opened here
        return {key: _SHELL if (key, item) == ("shell", "powershell") else _same_shape(item) for key, item in value.items() if key not in _IGNORE}
    if isinstance(value, list):
        return [_same_shape(item) for item in value]
    return value


def test_a_terminal_opens_runs_reads_and_closes_the_same(rust_store, python, tmp_path, monkeypatch) -> None:
    from frontend.ui_web.terminal import manager

    monkeypatch.setattr(manager, "_alert_command", lambda *args, **kwargs: None)  # no desktop alert from a test
    seen = []
    for backend in (python, rust_store):
        def call(method: str, *args: Any, backend: Any = backend) -> Any:
            status, reply = plain(backend.call(method, *args))
            assert status == 200 and reply["ok"] is True, f"{backend.name} {method}{args}: {reply}"
            return reply["result"]

        opened = call("terminal_spawn", _SHELL, str(tmp_path), "Parity")
        sid = opened["session_id"]
        assert Path(opened["cwd"]).resolve() == tmp_path.resolve()
        listed = [row for row in call("terminal_list")["sessions"] if row["session_id"] == sid]
        ran = call("terminal_request_command", sid, "echo parity-ok", "test", "", True, True, False, 30.0, 60.0, True)
        failed = call("terminal_request_command", sid, "git --no-such-flag-xyz", "test", "", True, True, False, 30.0, 60.0, True)
        read = call("terminal_read_output", sid, 200000)
        busy = call("terminal_busy_many", [sid, sid, " "])
        card = call("terminal_request_command", sid, "git status", "test", "chat-x")
        cards = [row for row in call("terminal_pending_commands") if row["session_id"] == sid]
        rejected = call("terminal_reject_command", card["request_id"], "")
        again = call("terminal_reject_command", card["request_id"], "")
        closed, gone = call("terminal_kill", sid), call("terminal_kill", sid)
        nothing = (call("terminal_read_output", sid), call("terminal_request_command", sid, "echo x", "", "", True, True, False, 5.0, 5.0, True),
                   call("terminal_request_command", "nope", "  "), call("terminal_resize", sid, 80, 24), call("terminal_busy", sid))
        assert "parity-ok" in read["output"], backend.name
        seen.append(_same_shape([opened, listed, ran, failed["ok"], failed["fail"], failed["exit_code"] != 0, read["busy"], read["alive"],
                                 len(busy["states"]), cards, rejected, again, closed, gone, nothing]))
    theirs, ours = seen
    assert ours == theirs, f"\n rust   {ours}\n python {theirs}"


def test_a_terminals_path_ffmpeg_and_browser_are_pythons(rust_store, monkeypatch, tmp_path) -> None:
    import contextlib
    import os
    import types

    from backend.agent.video import ffmpeg_install
    from frontend.ui_web.terminal import path_env

    registry_merge = path_env.windows_merged_path
    sep = os.pathsep
    folder = str(tmp_path / "ff")
    pair = (os.path.join(folder, "ffmpeg.exe"), os.path.join(folder, "ffprobe.exe"))
    cases = (
        ({"Path": "old", "HOME": "h"}, sep.join(["/a", "/b"]), pair, "chrome"),
        ({"PATH": folder.upper() + " ", "BROWSER": "mine"}, "", pair, "chrome"),
        ({"path": "x", "BROWSER": "  "}, "", None, ""),
        ({}, "", pair, "edge"),
    )
    for base, merged, ffmpeg, browser in cases:
        monkeypatch.setattr(path_env, "windows_merged_path", lambda merged=merged: merged)
        monkeypatch.setattr(ffmpeg_install, "binaries", lambda ffmpeg=ffmpeg: ffmpeg)
        monkeypatch.setattr(path_env, "_windows_browser_exe", lambda browser=browser: browser)
        got = _probe(rust_store, "path_env", base=base, merged=merged, ffmpeg=list(ffmpeg) if ffmpeg else None, browser=browser, sep=sep)
        assert got["env"] == path_env.env_with_fresh_path(base), base

    chunks = [sep.join(["/a", "/b", ""]), sep.join(["/b", "/c", "/a"])]
    monkeypatch.setattr(path_env, "_login_path", chunks[0])
    monkeypatch.setattr(path_env.sys, "platform", "linux")
    monkeypatch.setenv("PATH", chunks[1])
    assert _probe(rust_store, "path_env", chunks=chunks, sep=sep)["posix"] == path_env._posix_merged_path()
    for stdout in ("rc noise__DUCKY_PATH__/x:/y__DUCKY_PATH__", "a__DUCKY_PATH__1__DUCKY_PATH__b__DUCKY_PATH__2__DUCKY_PATH__", "no marks", ""):
        monkeypatch.setattr(path_env, "_login_path", None)
        monkeypatch.setattr(path_env.subprocess, "run", lambda *a, stdout=stdout, **k: types.SimpleNamespace(stdout=stdout))
        assert _probe(rust_store, "path_env", stdout=stdout, sep=sep)["login"] == path_env.posix_login_path("bash"), stdout
    if sys.platform == "win32":
        import winreg

        machine, user = r" C:\A ;c:\a;;C:\B", r"C:\b;C:\C; "
        values = {winreg.HKEY_LOCAL_MACHINE: machine, winreg.HKEY_CURRENT_USER: user}
        monkeypatch.setattr(winreg, "OpenKey", lambda root, subkey: contextlib.nullcontext(root))
        monkeypatch.setattr(winreg, "QueryValueEx", lambda key, name: (values[key], winreg.REG_EXPAND_SZ))
        assert _probe(rust_store, "path_env", machine=machine, user=user, sep=sep)["windows"] == registry_merge()


def test_run_lengths_give_the_same_estimate(rust_store, monkeypatch, tmp_path) -> None:
    import json

    from frontend.ui_web.terminal import run_durations

    monkeypatch.setattr(run_durations, "_path", lambda: tmp_path / "run_durations.json")
    runs = [["ducky_terminal_run", " cargo test 12 ", 10.0], ["ducky_terminal_run", "cargo test 99", 20.004], ["sandbox_run", "npm ci", 3.0]]
    runs += [["ducky_terminal_run", "cargo test", s] for s in (30.0, 40.5, 50.0, 61.125)]
    runs += [["t", f"c{n}x", 1.0] for n in range(3)] + [["t", f"{'y' * 81}", 2.0]]
    for tool, command, seconds in runs:
        run_durations.record(tool, command, seconds)
    data = json.loads((tmp_path / "run_durations.json").read_text(encoding="utf-8"))
    for tool, command, minutes in (("ducky_terminal_run", "cargo test 7", 0.0), ("sandbox_run", "npm ci", 0.0), ("t", "c5x", 0.0), ("t", "none", 0.0), ("t", "none", 2.5), ("t", "y" * 90, 0.0)):
        got = _probe(rust_store, "run_durations", runs=runs, tool=tool, command=command, expect_minutes=minutes)
        assert got["data"] == data
        assert (got["expected_ms"], got["estimated"]) == run_durations.expected_ms(tool, command, minutes), (tool, command, minutes)

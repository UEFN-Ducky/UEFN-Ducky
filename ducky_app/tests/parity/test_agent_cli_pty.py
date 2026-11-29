"""A coding-agent CLI run in a panel terminal: Rust (`agent/cli/pty.rs`) types the same
command line and reads the same reply back as `coding_agents/cli_pty.py`.
"""

from __future__ import annotations

from types import SimpleNamespace
from typing import Any

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

ARGVS = [
    ["claude", "-p", "it's \"done\"", ""],
    ["C:\\Program Files\\x.exe", "--model=a/b:c", "@file", "100%", "é", "a b", "x;y"],
    [],
]
OUTPUTS = [
    ("", 12000),
    ("PS C:\\x>\nhello\n>\n\nworld  \n", 12000),
    ("  line one\r\nC:\\Users\\a>\r\n" + "z" * 50 + ">\nPS done>\nlast\u2028tail", 12000),
    ("abcdefghij" * 10, 25),
    ("short>\nreply é\n", 3),
]
ENVS = [
    [],
    [["DUCKY_RUN_ID", "r1"], ["", "skipped"], ["PROMPT", "two\nlines\r\nand\rmore"], ["Q", 'say "hi"']],
]


def _python_full(argv: list[str], env: list[list[str]], output: str) -> dict[str, Any]:
    """`run_cli_in_terminal` on a fake terminal manager: the line it typed and its result."""
    from backend.agent.coding_agents import cli_pty
    from frontend.ui_web import terminal

    typed: list[str] = []
    session = SimpleNamespace(run_command=lambda cmd, background, timeout_s: typed.append(cmd) or {"ok": True},
                              read_output_tail=lambda n: output)
    mgr = SimpleNamespace(spawn=lambda **kw: {"ok": True, "session_id": "t1"}, get_session=lambda sid: session)
    old = terminal.get_terminal_manager
    terminal.get_terminal_manager = lambda: mgr
    try:
        result = cli_pty.run_cli_in_terminal(argv=argv, cwd="", conv_id="c1", title="Claude Code", env=dict(env), push=None)
    finally:
        terminal.get_terminal_manager = old
    return {"typed": typed[0], "reply": result.reply_text}


def test_the_typed_line_and_the_reply_are_the_same(rust) -> None:  # noqa: F811
    from backend.agent.coding_agents import cli_pty

    commands = [{"argv": argv, "shell": shell} for argv in ARGVS for shell in ("powershell", "bash")]
    replies = [{"output": text, "max": cap} for text, cap in OUTPUTS]
    full = [{"argv": argv, "env": env} for argv in ARGVS for env in ENVS]
    status, got = rust.request("/__rs/cli/pty", {"commands": commands, "replies": replies, "full": full})
    assert status == 200 and got.pop("ok") is True, got
    assert got["commands"] == [cli_pty.build_shell_command(c["argv"], shell=c["shell"]) for c in commands]
    assert got["replies"] == [cli_pty.extract_reply_from_output(text, max_chars=cap) for text, cap in OUTPUTS]
    want = [_python_full(f["argv"], f["env"], OUTPUTS[1][0]) for f in full]
    assert got["full"] == [w["typed"] for w in want]
    assert all(w["reply"] == "hello\n\nworld" for w in want)

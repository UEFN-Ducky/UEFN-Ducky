"""A Run terminal step's typed command and the chat that started the run: which command
needs no Allow card, answered alike by both backends; a failed lookup is "not approved"."""

from __future__ import annotations

from typing import Any

import pytest


def _probe(rust: Any, what: str, body: dict[str, Any]) -> Any:
    status, reply = rust.request(f"/__rs/workflows/{what}", body)
    assert status == 200, (what, reply)
    return reply


@pytest.fixture
def python_run(monkeypatch):
    """Python's context vars for one step of a running workflow."""
    from contextvars import ContextVar

    from backend.automations import runner

    def enter(typed: dict[str, Any], local: bool) -> None:
        monkeypatch.setattr(runner, "_running_local", lambda: local)
        monkeypatch.setattr(runner, "_TYPED_ARGS", ContextVar("typed_args_test", default=typed))

    return enter


_COMMANDS = [
    ("ducky_terminal_run", {"arguments": {}}, {"command": "py -3 build.py"}, {}, True),
    ("ducky_terminal_run", {"arguments": {}}, {"command": "py -3 build.py"}, {}, False),
    ("ducky_terminal_run", {}, {"command": "py -3 build.py"}, {}, True),
    ("ducky_terminal_run", {"arguments_json": "{}"}, {"command": "echo {{ who }}"}, {"who": "me"}, True),
    ("ducky_terminal_run", {"arguments": {}}, {"command": "echo {{who}}"}, {}, True),
    ("ducky_terminal_run", {"arguments": {}}, {"command": "   "}, {}, True),
    ("ducky_terminal_run", {"arguments": {}}, {"command": 3}, {}, True),
    ("ping", {"arguments": {}}, {"command": "ls"}, {}, True),
]


@pytest.mark.parametrize("case", _COMMANDS, ids=[str(i) for i in range(len(_COMMANDS))])
def test_typed_command_is_the_same(rust_store, python_run, case):
    from backend.automations import runner

    name, cfg, raw, typed, local = case
    python_run(typed, local)
    want = runner._typed_command(name, cfg, raw)
    assert _probe(rust_store, "typed_command", {"name": name, "cfg": cfg, "raw": raw, "typed": typed, "local": local}) == want


def test_typed_args_are_the_same(rust_store, python_run):
    from backend.automations import runner

    args = {"a": "x {{who}}", "b": "{{later}}", " c ": "plain", "d": 4, "w": "wired", "": "blank"}
    wired = {"w": 1}
    outer = {"who": "me"}
    for local in (True, False):
        python_run(outer, local)
        want = runner._typed_args(args, wired)
        assert _probe(rust_store, "typed_args", {"args": args, "wired": wired, "outer": outer, "local": local}) == want


def test_code_literals_are_the_same(rust_store):
    from backend.automations.code_node import literal_strings

    code = "// 'not me'\nconst a = 'py -3 x.py'; /* \"no\" */ let b = \"echo hi\"; let c = `t ${a}`;"
    assert _probe(rust_store, "literal_strings", {"value": code}) == sorted(literal_strings(code))


def test_only_the_typed_command_skips_the_card(rust_store, monkeypatch):
    from backend.automations import runner

    commands = ["py -3 build.py", "py -3 build.py --all", "rm -rf /", ""]
    token = runner._TYPED_COMMAND.set("py -3 build.py")
    try:
        want = [runner.typed_command_approved(c) for c in commands]
    finally:
        runner._TYPED_COMMAND.reset(token)
    got = _probe(rust_store, "typed_command_approved", {"typed_command": "py -3 build.py", "run_chat": "chat-1", "commands": commands})
    assert got["approved"] == want == [True, False, False, False]
    assert got["run_chat"] == "chat-1"
    assert got["made_up"] is False  # an id the run never held is not approved and has no chat
    assert got["after_the_call"] is False  # the grant ends with its call


def test_nothing_typed_approves_nothing(rust_store):
    got = _probe(rust_store, "typed_command_approved", {"typed_command": "", "commands": ["", "ls"]})
    assert got["approved"] == [False, False]
    assert got["run_chat"] == ""

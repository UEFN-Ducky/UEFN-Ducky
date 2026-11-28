"""Project memory: the same answers and the same rows from both backends. Each backend runs
the same story on its own project in one shared ducky.db; then each reads the other's
rows. Minute stamps (``updated`` and an append's heading) are compared as present only."""

from __future__ import annotations

import re
from typing import Any

import pytest

from .parity_harness import plain

_STAMP = re.compile(r"\d{4}-\d\d-\d\d \d\d:\d\d UTC")


def _unstamped(value: Any) -> Any:
    if isinstance(value, dict):
        return {k: ("<stamp>" if k == "updated" and v else _unstamped(v)) for k, v in value.items()}
    if isinstance(value, list):
        return [_unstamped(v) for v in value]
    if isinstance(value, str):
        return _STAMP.sub("<stamp>", value)
    return value


def _story(call, root: str) -> list[Any]:
    """Every memory panel call, ok and refused, on project ``root``."""
    out = [
        call("list_memory_entries", root),
        call("save_memory_entry", "Team Workflow", "# Lanes\nOne owner per file.", "", "Ann", root),
        call("save_memory_entry", "team-workflow/Git & Worktrees", "Pull before push.", "Pull before git", "Bob", root),
        call("save_memory_entry", "bug/stat-loop", "\n\n## - Skill deploy re-walked plugins\nfixed", "", "", root),
        call("save_memory_entry", "decision", "x" * 16_050, "d" * 200, "Cy", root),
        call("save_memory_entry", "Team Workflow", "Replaced body.", "", "", root),
        call("save_memory_entry", "a/b/c", "too deep", "", "", root),
        call("save_memory_entry", "!!!", "no letters", "", "", root),
        call("save_memory_entry", "empty", "   ", "", "", root),
        call("get_memory_entry", "team-workflow", root),
        call("get_memory_entry", "Team-Workflow/git-worktrees", root),
        call("get_memory_entry", "bug", root),
        call("get_memory_entry", "nope", root),
        call("get_memory_entry", "x/y/z", root),
        call("list_memory_entries", root),
        call("delete_memory_entry", "team-workflow/git-worktrees", root),
        call("delete_memory_entry", "bug", root),
        call("delete_memory_entry", "bug", root),
        call("list_memory_entries", root),
    ]
    return [_unstamped(plain(answer)) for answer in out]


def _dirless(answers: list[Any]) -> list[Any]:
    # The folder names the project, which differs between the two runs.
    return [{**a, "result": {k: v for k, v in a["result"].items() if k != "dir"}} if isinstance(a.get("result"), dict) else a for _, a in answers]


@pytest.fixture
def roots(tmp_path):
    a, b = tmp_path / "work" / "Isle A", tmp_path / "work" / "Isle B"
    a.mkdir(parents=True)
    b.mkdir(parents=True)
    return str(a), str(b)


def test_memory_panel_calls_are_pythons(rust_store, python, roots):
    a, b = roots
    theirs = _story(python.call, a)
    ours = _story(rust_store.call, b)
    assert _dirless(ours) == _dirless(theirs)
    # Each reads the other's rows the same.
    for root in (a, b):
        for method, args in [("list_memory_entries", (root,)), ("get_memory_entry", ("team-workflow", root)), ("get_memory_entry", ("decision", root))]:
            assert _unstamped(plain(rust_store.call(method, *args))) == _unstamped(plain(python.call(method, *args))), (method, root)


def test_memory_dir_is_pythons(rust_store, python, roots):
    a, _ = roots
    assert plain(rust_store.call("list_memory_entries", a))[1]["result"]["dir"] == plain(python.call("list_memory_entries", a))[1]["result"]["dir"]


def test_private_entries_keep_their_flag(rust_store, roots):
    from backend.memory import project

    a, b = roots
    project.save_entry("notes", "mine", author="Ann", project_root=a, private=True)
    project.save_entry("notes", "still mine", project_root=a)
    status, reply = rust_store.request("/__rs/skills/save_memory", {"name": "notes", "content": "mine", "author": "Ann", "project_root": b, "private": True})
    assert status == 200 and reply["ok"], reply
    rust_store.request("/__rs/skills/save_memory", {"name": "notes", "content": "still mine", "project_root": b})
    assert _unstamped(project.read_entry("notes", b)) == _unstamped(project.read_entry("notes", a))
    assert project.read_entry("notes", b)["private"] is True


def test_append_and_roll_over_are_pythons(rust_store, roots):
    from backend.memory import project

    a, b = roots

    def rust_append(name: str, text: str, author: str = "", description: str = "", root: str = "") -> dict:
        status, reply = rust_store.request("/__rs/skills/append_memory", {"name": name, "text": text, "author": author, "description": description, "project_root": root})
        assert status == 200, reply
        return reply["result"] if reply["ok"] else {"error": reply["error"]}

    def python_append(name: str, text: str, author: str = "", description: str = "", root: str = "") -> dict:
        try:
            return project.append_entry(name, text, author=author, description=description, project_root=root)
        except ValueError as exc:
            return {"error": str(exc)}

    steps = [
        ("log", "first note", "Ann", "Run log"),
        ("log", "second note", "Bob", ""),
        ("log", "y" * 9_000, "", ""),
        ("log", "z" * 9_000, "Cy", ""),  # full: rolls to log/2
        ("log/sub", "a sub", "", ""),
        ("log/sub", "w" * 15_990, "", ""),  # full: rolls to log/sub-2
        ("log", "q" * 16_001, "", ""),  # too long for any entry
        ("log", "   ", "", ""),
    ]
    for name, text, author, description in steps:
        theirs = _unstamped(plain(python_append(name, text, author, description, a)))
        ours = _unstamped(plain(rust_append(name, text, author, description, b)))
        assert ours == theirs, name
    for name in ("log", "log/2", "log/sub", "log/sub-2"):
        assert _unstamped(project.read_entry(name, b)) == _unstamped(project.read_entry(name, a)), name

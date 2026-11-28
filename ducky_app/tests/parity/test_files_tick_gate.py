"""The tick gate (``files/tick_gate.rs``, through ``/__rs/files/tick_gate``): a member's
completed tick passes or is refused with the words Python's ``tick_gate.check_tick``
uses, on a temp git repo and a temp plugin draft outside git the test makes. A tick
whose plugin files need Python's own checks (a ``backend/*.py`` or the ``plugin.json``)
is answered ``"python"`` by Rust, and the case asserts Python is what decides it."""

from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path
from typing import Any

import pytest

_ENV = {"GIT_AUTHOR_NAME": "T", "GIT_AUTHOR_EMAIL": "t@example.invalid", "GIT_COMMITTER_NAME": "T",
        "GIT_COMMITTER_EMAIL": "t@example.invalid"}
_ZW = "​"


def _write(root: Path, files: dict[str, str]) -> None:
    for rel, text in files.items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(text, encoding="utf-8", newline="")


@pytest.fixture
def repo(tmp_path: Path) -> Path:
    if shutil.which("git") is None:
        pytest.skip("git is not installed")
    root = Path(os.path.realpath(tmp_path / "proj"))
    _write(root, {"plug/plugin.json": "{}\n", "plug/ui/app.js": "ok\n", "plug/backend/main.py": "x = 1\n", "notes/a.md": "a\n"})

    def git(*argv: str) -> None:
        subprocess.run(["git", *argv], cwd=root, check=True, capture_output=True, env={**os.environ, **_ENV})

    git("init", "-q", "-b", "main")
    git("add", ".")
    git("commit", "-q", "-m", "start")
    # The last commit (no upstream): one clean and one hidden-character UI file.
    _write(root, {"plug/ui/app.js": f"let a{_ZW} = 1;\n", "plug/ui/style.css": "a {}\n"})
    git("add", ".")
    git("commit", "-q", "-m", "ui")
    # Uncommitted: a hidden character in a Markdown file, and one outside any plugin.
    _write(root, {"plug/ui/readme.md": f"﻿hi\nthere{_ZW}‮\n", "notes/a.md": f"a{_ZW}\n"})
    return root


def _python(roots: list[str], lane: Any, monkeypatch: Any) -> Any:
    from backend.agent.coding_agents import tick_gate
    from backend.workspace import lanes

    monkeypatch.setattr(lanes, "project_roots", lambda: roots)
    monkeypatch.setattr(lanes, "resolve_lane", lambda _chat, **_kw: None if lane is None else tuple(lane))
    return tick_gate.check_tick("member-1", {"id": "n1"})


def _rust(rust: Any, roots: list[str], lane: Any) -> Any:
    status, ours = rust.request("/__rs/files/tick_gate", {"roots": roots, "lane": lane})
    assert status == 200, ours
    return ours["tick"]


@pytest.mark.parametrize("lane,python_decides", [
    (None, False),
    ([], False),
    (["notes/**"], False),          # not in a plugin: never refused
    (["plug/ui/style.css"], False),  # in a plugin, clean
    (["plug/ui/**"], False),         # committed app.js and uncommitted readme.md refuse
    (["plug/backend/**"], True),     # Python's AST scan
    (["plug/**"], True),             # the plugin.json
], ids=str)
def test_a_tick_is_decided_as_python_decides_it(repo, rust_store, monkeypatch, lane, python_decides) -> None:
    roots = [repo.as_posix()]
    theirs = _python(roots, lane, monkeypatch)
    ours = _rust(rust_store, roots, lane)
    if python_decides:
        assert ours == "python"
    else:
        assert ours == theirs, f"\nrust   {ours!r}\npython {theirs!r}"


def test_a_plugin_draft_outside_git(tmp_path, rust_store, monkeypatch) -> None:
    root = Path(os.path.realpath(tmp_path / "draft"))
    lines = "".join(f"line{n}{_ZW}\n" for n in range(25))
    _write(root, {"plug/plugin.json": "{}\n", "plug/ui/many.js": lines, "plug/node_modules/x.js": f"{_ZW}\n"})
    roots = [root.as_posix()]
    theirs = _python(roots, ["plug/ui/**"], monkeypatch)
    assert theirs and theirs.endswith(" …and 5 more.")
    assert _rust(rust_store, roots, ["plug/ui/**"]) == theirs

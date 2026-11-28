"""The tick gate (``files/tick_gate.rs``, through ``/__rs/files/tick_gate``): a member's
completed tick passes or is refused with the words of Python's ``tick_gate.check_tick``,
on a temp git repo and a temp plugin draft outside git the test makes.

Rust sends the lane's files that sit in a plugin to the plugin host's
``tick_plugin_checks``, which runs ``plugin_host.tick_checks.plugin_issues``. The probe
stands that host in with those same Python lines, so each case checks the files Rust sends,
and the refusal it makes of the lines. With no host running (this test's backend) a tick
with plugin files is refused, never passed."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path
from typing import Any

import pytest

_ENV = {"GIT_AUTHOR_NAME": "T", "GIT_AUTHOR_EMAIL": "t@example.invalid", "GIT_COMMITTER_NAME": "T",
        "GIT_COMMITTER_EMAIL": "t@example.invalid"}
_ZW = "​"
_BAD_MANIFEST = json.dumps({"id": "plug", "data_sharing": "yes", "contributes": {"ui": {"panel": "ui/missing.html"}}})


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
    # The last commit (no upstream): a hidden-character UI file, a clean one, a bad manifest.
    _write(root, {"plug/ui/app.js": f"let a{_ZW} = 1;\n", "plug/ui/style.css": "a {}\n", "plug/plugin.json": _BAD_MANIFEST})
    git("add", ".")
    git("commit", "-q", "-m", "ui")
    # Uncommitted: backend files Python's import scan refuses, and a file outside any plugin.
    _write(root, {"plug/backend/main.py": "import importlib\nimportlib.reload(importlib)\n", "plug/backend/broken.py": "def (:\n",
                  "plug/ui/readme.md": f"﻿hi\nthere{_ZW}‮\n", "notes/a.md": f"a{_ZW}\n"})
    return root


def _python(roots: list[str], lane: Any, monkeypatch: Any) -> dict[str, Any]:
    from backend.agent.coding_agents import tick_gate
    from backend.workspace import lanes

    monkeypatch.setattr(lanes, "project_roots", lambda: roots)
    monkeypatch.setattr(lanes, "resolve_lane", lambda _chat, **_kw: None if lane is None else tuple(lane))
    plugin_files = [f for f in tick_gate._changed_files(lane)] if lane else []
    plugin_files = [f for f in plugin_files if tick_gate._plugin_root(Path(f)) is not None]
    return {"tick": tick_gate.check_tick("member-1", {"id": "n1"}), "files": plugin_files}


def _rust(rust: Any, roots: list[str], lane: Any, host: Any = None) -> dict[str, Any]:
    body: dict[str, Any] = {"roots": roots, "lane": lane}
    if host is not None:
        body["host"] = host
    status, ours = rust.request("/__rs/files/tick_gate", body)
    assert status == 200, ours
    return ours


def _host_lines(files: list[str]) -> list[str]:
    from backend.uefn_plugins.plugin_host.tick_checks import plugin_issues

    return plugin_issues(files)


def _check(rust: Any, roots: list[str], lane: Any, monkeypatch: Any) -> dict[str, Any]:
    theirs = _python(roots, lane, monkeypatch)
    asked = _rust(rust, roots, lane, {"issues": []})
    assert asked["sent"] == theirs["files"], f"\nrust   {asked['sent']}\npython {theirs['files']}"
    ours = _rust(rust, roots, lane, {"issues": _host_lines(asked["sent"])} if asked["sent"] else {"error": "never asked"})
    assert ours["tick"] == theirs["tick"], f"\nrust   {ours['tick']!r}\npython {theirs['tick']!r}"
    return theirs


@pytest.mark.parametrize("lane,refused", [
    (None, False),
    ([], False),
    (["notes/**"], False),           # not in a plugin: never refused
    (["plug/ui/style.css"], False),  # in a plugin, clean
    (["plug/ui/**"], True),          # hidden characters, committed and uncommitted
    (["plug/backend/**"], True),     # Python's backend import scan and a syntax error
    (["plug/plugin.json"], True),    # the manifest rules and a missing ref
    (["plug/**"], True),             # all of it, in Python's order
], ids=str)
def test_a_tick_is_decided_as_python_decides_it(repo, rust_store, monkeypatch, lane, refused) -> None:
    roots = [repo.as_posix()]
    theirs = _check(rust_store, roots, lane, monkeypatch)
    assert bool(theirs["tick"]) is refused
    if lane == ["plug/**"]:
        assert "plugin.json names ui/missing.html, but that file isn't in the plugin." in theirs["tick"]
        assert any(line.startswith("- backend/broken.py: ") for line in theirs["tick"].splitlines())
    # The real host is not running in this backend: plugin files refuse, never pass.
    real = _rust(rust_store, roots, lane)["tick"]
    if theirs["files"]:
        assert real and real.startswith("Can't tick: the plugin checks on your files could not run (")
    else:
        assert real is None


def test_a_plugin_draft_outside_git(tmp_path, rust_store, monkeypatch) -> None:
    root = Path(os.path.realpath(tmp_path / "draft"))
    lines = "".join(f"line{n}{_ZW}\n" for n in range(25))
    _write(root, {"plug/plugin.json": "{}\n", "plug/ui/many.js": lines, "plug/node_modules/x.js": f"{_ZW}\n"})
    theirs = _check(rust_store, [root.as_posix()], ["plug/ui/**"], monkeypatch)
    assert theirs["tick"].endswith(" …and 5 more.")

"""A lane's commits and uncommitted files for the Finish team card: Rust's
``files/lane_git.rs`` (through ``/__rs/files/lane_git``) lists what Python's
``tick_gate.lane_dirty_files`` and ``ducky_finish_team._commits`` list, on a temp git
repo the test makes. Only read-only git runs on it."""

from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path
from typing import Any

import pytest

_ENV = {"GIT_AUTHOR_NAME": "T", "GIT_AUTHOR_EMAIL": "t@example.invalid", "GIT_COMMITTER_NAME": "T",
        "GIT_COMMITTER_EMAIL": "t@example.invalid"}


@pytest.fixture
def repo(tmp_path: Path) -> Path:
    if shutil.which("git") is None:
        pytest.skip("git is not installed")
    root = Path(os.path.realpath(tmp_path / "proj"))
    for rel, text in {"pkg/a.txt": "one\n", "pkg/gone.txt": "bye\n", "pkg/old.txt": "x\n", "other/b.txt": "two\n"}.items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(text, encoding="utf-8")

    def git(*argv: str, when: str = "2026-01-01T00:00:00Z") -> None:
        env = {**os.environ, **_ENV, "GIT_AUTHOR_DATE": when, "GIT_COMMITTER_DATE": when}
        subprocess.run(["git", *argv], cwd=root, check=True, capture_output=True, env=env)

    git("init", "-q", "-b", "main")
    git("add", "pkg")
    git("commit", "-q", "-m", "mine, early")
    git("add", "other")
    git("commit", "-q", "-m", "not the lane", when="2026-03-01T00:00:00Z")
    (root / "pkg" / "a.txt").write_text("two\n", encoding="utf-8")
    git("commit", "-q", "-am", "mine, late", when="2026-03-02T00:00:00Z")
    # Uncommitted: modified, staged new, untracked, deleted, renamed; one outside the lane.
    (root / "pkg" / "a.txt").write_text("three\n", encoding="utf-8")
    (root / "pkg" / "staged.txt").write_text("s\n", encoding="utf-8")
    git("add", "pkg/staged.txt")
    (root / "pkg" / "deep").mkdir()
    (root / "pkg" / "deep" / "new.txt").write_text("n\n", encoding="utf-8")
    (root / "pkg" / "gone.txt").unlink()
    git("mv", "pkg/old.txt", "pkg/renamed.txt")
    (root / "other" / "c.txt").write_text("c\n", encoding="utf-8")
    return root


def _python(root: Path, lane: list[str], since: float, monkeypatch: Any) -> dict[str, Any]:
    from backend.agent.coding_agents.tick_gate import lane_dirty_files
    from backend.tools.panel.ducky_finish_team import _commits
    from backend.workspace import lanes

    monkeypatch.setattr(lanes, "project_roots", lambda: [root.as_posix()])
    return {"dirty": lane_dirty_files(lane), "commits": _commits(lane, since)}


@pytest.mark.parametrize("lane,since", [
    (["pkg/**"], 0.0),
    (["pkg/**"], 1772323200.0),  # 2026-03-01: only the late commit
    (["pkg/a.txt", "other/**"], 0.0),
    (["nothing/**"], 0.0),
    ([], 0.0),
    (["ABS/pkg/**"], 0.0),  # a full-path glob in the project
], ids=str)
def test_a_lanes_commits_and_dirty_files_match(repo, rust_store, monkeypatch, lane, since) -> None:
    lane = [g.replace("ABS", repo.as_posix()) for g in lane]
    theirs = _python(repo, lane, since, monkeypatch)
    status, ours = rust_store.request("/__rs/files/lane_git", {"roots": [repo.as_posix()], "lane": lane, "since": since})
    assert status == 200, ours
    assert ours == theirs, f"\nrust   {ours}\npython {theirs}"


def test_a_lane_outside_git_has_nothing(tmp_path, rust_store, monkeypatch) -> None:
    root = Path(os.path.realpath(tmp_path / "loose"))
    (root / "pkg").mkdir(parents=True)
    (root / "pkg" / "a.txt").write_text("x\n", encoding="utf-8")
    theirs = _python(root, ["pkg/**"], 0.0, monkeypatch)
    status, ours = rust_store.request("/__rs/files/lane_git", {"roots": [root.as_posix()], "lane": ["pkg/**"], "since": 0.0})
    assert status == 200 and ours == theirs == {"dirty": [], "commits": []}

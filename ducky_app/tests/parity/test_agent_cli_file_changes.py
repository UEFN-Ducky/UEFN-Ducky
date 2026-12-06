"""What an outside agent changed on disk: Rust (`agent/cli/file_changes.rs`) gives every tool
call of a fake tool stream the same `fileEdits` as `coding_agents/file_changes.py`, over one
temp git repo, one plain folder and one lone file, and journals the same changes.
"""

from __future__ import annotations

import copy
import subprocess
import uuid
from pathlib import Path
from typing import Any, Callable

import pytest

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture


def _git(root: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True)


def _repo(root: Path) -> Path:
    root.mkdir()
    _git(root, "init")
    _git(root, "config", "user.name", "Test")
    _git(root, "config", "user.email", "test@example.invalid")
    _git(root, "config", "core.autocrlf", "false")
    (root / "a.txt").write_bytes(b"one\r\nkeep\r\n")
    (root / ".gitignore").write_text("ignored.txt\n", encoding="utf-8")
    _git(root, "add", ".")
    _git(root, "commit", "-m", "initial")
    (root / "dirty.txt").write_text("dirty before the turn\n", encoding="utf-8")
    return root


class _Journal:
    """Python's side of the ledger: nobody wrote anything before; like the real one, a run
    belongs to the first project it wrote in and is refused in any other."""

    def __init__(self) -> None:
        self.rows: list[tuple[str, str, str]] = []
        self.owner: dict[str, str] = {}

    def index_stamp(self, path, project_root=""):
        return None

    def record(self, rec) -> dict:
        run = rec.writer.get("run_id") or ""
        if run and self.owner.setdefault(run, rec.project_root) != rec.project_root:
            raise ValueError("Changeset run belongs to another project.")
        self.rows.append((rec.op, rec.path, rec.tool))
        return {}

    def end_run(self, run_id, status, project_root=""):
        return None


def _rebase_over_foreign(repo: Path, tag: str) -> Callable[[], None]:
    """Someone else's commits on `upstream`, then the current branch rebased onto them."""
    def run() -> None:
        here = subprocess.run(["git", "-C", str(repo), "rev-parse", "--abbrev-ref", "HEAD"],
                              check=True, capture_output=True).stdout.decode().strip()
        _git(repo, "checkout", "-q", "-B", "upstream")
        for n in range(3):
            (repo / f"foreign-{tag}{n}.txt").write_text(f"theirs {n}\n", encoding="utf-8")
            _git(repo, "add", f"foreign-{tag}{n}.txt")
            _git(repo, "commit", "-q", "-m", f"foreign {tag}{n}")
        _git(repo, "checkout", "-q", here)
        _git(repo, "rebase", "-q", "upstream")
    return run


def _event(kind: str, name: str, args: dict[str, Any], call: str) -> dict[str, Any]:
    return {"type": kind, "tool": {"id": call, "name": name, "arguments": args, "status": "success"}}


def _steps(repo: Path, folder: Path, lone: Path) -> list[tuple[Callable[[], None] | None, dict[str, Any]]]:
    """(the disk change made before the event, the event)."""
    def write(path: Path, data: bytes) -> Callable[[], None]:
        return lambda: path.write_bytes(data)

    def both(*changes: Callable[[], None]) -> Callable[[], None]:
        return lambda: [change() for change in changes] and None

    shell = {"command": "echo two > a.txt", "workdir": str(repo)}
    return [
        (None, _event("tool", "Bash", shell, "1")),
        (write(repo / "a.txt", b"two\r\nkeep\r\n"), _event("tool_done", "Bash", shell, "1")),
        (write(folder / "f.txt", b"changed\n"), _event("tool_done", "Edit", {"file_path": str(folder / "f.txt")}, "2")),
        (both(write(folder / "new.md", b"hi\n"), write(repo / "a.txt", b"three\n")), _event("tool_done", "Read", {}, "3")),
        (write(repo / "c.txt", b"c\n"), _event("tool_done", "Write", {"file_path": str(repo / "c.txt")}, "4")),
        (write(folder / "notes.txt", b"n\n"), _event("tool_done", "apply_patch", {"input": "*** Begin Patch\n*** Add File: notes.txt\n+n\n*** End Patch"}, "5")),
        (write(repo / "ignored.txt", b"x\n"), _event("tool_done", "Bash", {"command": "echo x > ignored.txt", "cwd": str(repo)}, "6")),
        (lambda: (folder / "f.txt").unlink(), _event("tool_done", "shell", {"command": "del f.txt", "cwd": str(folder)}, "7")),
        # Line endings only (a build or git flipping them): no edit.
        (write(repo / "a.txt", b"three\r\n"), _event("tool_done", "Bash", {"command": "npm run build", "cwd": str(repo)}, "10")),
        # git putting a file back, then pulling in other people's commits: no edit.
        (lambda: _git(repo, "checkout", "--", "a.txt"),
         _event("tool_done", "Bash", {"command": "git checkout -- a.txt && git status", "cwd": str(repo)}, "11")),
        (_rebase_over_foreign(repo, "a"),
         _event("tool_done", "Bash", {"command": "git fetch origin && git rebase origin/main", "cwd": str(repo)}, "12")),
        # A rebase chained with a real write: only the write.
        (both(_rebase_over_foreign(repo, "b"), write(repo / "real.txt", b"hi\n")),
         _event("tool_done", "Bash", {"command": "git rebase upstream && echo hi > real.txt", "cwd": str(repo)}, "13")),
        (None, _event("tool", "Edit", {"file_path": str(lone)}, "8")),
        (write(lone, b"lone after\n"), _event("tool_done", "Edit", {"file_path": str(lone)}, "8")),
        (write(folder / "bin.png", b"\x89PNG"), _event("tool_done", "Bash", {"command": "make"}, "9")),
        (None, _event("tool_done", "ducky_plan_update_node", {"node_id": "a"}, "")),
    ]


BLOCKS = [
    {"type": "tool_call", "id": "4", "name": "Write"},
    {"type": "text", "id": "5"},
    {"type": "tool_call", "id": "2", "name": "Edit", "file_edit": {"stale": True}},
    {"type": "tool_call", "name": "ducky_plan_update_node"},
    {"type": "tool_call", "id": "missing"},
]


def test_file_changes_match_python(rust, tmp_path, monkeypatch: pytest.MonkeyPatch) -> None:  # noqa: F811
    from backend.agent.coding_agents import file_changes
    from backend.workspace.identity import RunContext

    monkeypatch.setattr(file_changes, "_ledger_roots", lambda: [])
    monkeypatch.setattr(file_changes.TurnFileChanges, "_note_team_folders", lambda self, paths: None)
    repo = _repo(tmp_path / "repo")
    folder = tmp_path / "work"
    folder.mkdir()
    (folder / "f.txt").write_bytes(b"start\n")
    (folder / "big.bin").write_bytes(b"\0" * 10)
    lone_dir = tmp_path / "lone"
    lone_dir.mkdir()
    lone = lone_dir / "x.txt"
    lone.write_bytes(b"lone before\n")

    run_id, key = f"turn-{uuid.uuid4().hex[:8]}", uuid.uuid4().hex
    journal = _Journal()
    python = file_changes.TurnFileChanges(str(folder), RunContext(run_id=run_id, conv_id="chat-1"), journal)
    status, body = rust.request("/__rs/cli/file_changes", {"op": "start", "key": key, "cwd": str(folder), "run_id": run_id,
                                                           "conv_id": "chat-1", "ledger_roots": []})
    assert status == 200 and body["ok"], body
    for n, (change, event) in enumerate(_steps(repo, folder, lone)):
        if change is not None:
            change()
        theirs = copy.deepcopy(event)
        python.process(event)
        status, body = rust.request("/__rs/cli/file_changes", {"op": "event", "key": key, "event": theirs})
        assert status == 200 and body["ok"], body
        assert body["event"] == event, f"step {n}"

    blocks = copy.deepcopy(BLOCKS)
    python.enrich_blocks(blocks)
    status, body = rust.request("/__rs/cli/file_changes", {"op": "close", "key": key, "status": "done", "blocks": BLOCKS})
    assert status == 200 and body["ok"], body
    assert body["blocks"] == blocks
    rows = sorted((row["op"], row["path"], row["tool"]) for entries in body["entries"].values() for row in entries)
    assert rows == sorted(journal.rows)
    assert {row["status"] for entries in body["entries"].values() for row in entries} == {"done"}
    assert {Path(root).resolve() for root in body["entries"]} == {Path(root).resolve() for root in python.roots}
    edits = [e["path"].rsplit("/", 1)[-1] for b in blocks if b.get("file_edits") for e in b["file_edits"]]
    assert edits == ["c.txt", "f.txt"]

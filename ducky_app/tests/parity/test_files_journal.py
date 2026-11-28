"""The change journal: the same run documents, the same revert answers and the same files
on disk from both backends. Rust runs the steps through ``/__rs/files/journal``
(``files/mod.rs``); Python through ``ProjectWriter`` with ``FileChangeJournal`` on the
production ledger key. Both write the one ducky.db, so each side's runs are dropped
before the other runs."""

from __future__ import annotations

import os
import shutil
from pathlib import Path
from typing import Any

import pytest

_FILES = {"Content/a.txt": "one\n", "Content/b.txt": "bee\n"}
_C1 = {"conv_id": "c1", "run_id": "r1"}
_C2 = {"conv_id": "c2", "run_id": "r2"}


def _w(path: str, content: str, ctx: dict[str, str] | None = _C1, **extra: Any) -> dict[str, Any]:
    return {"path": path, "content": content, "ctx": ctx, **extra}


_CASES: list[dict[str, Any]] = [
    # A run's edit and its new file are undone, then put back (redo).
    {"steps": [_w("Content/a.txt", "two\n"), _w("Content/new/c.txt", "sea\n")],
     "then": [{"what": "revert_run", "run_id": "r1"}, {"what": "revert_run", "run_id": "r1"}]},
    # Another chat wrote the file since: the revert is blocked and nothing changes.
    {"steps": [_w("Content/a.txt", "two\n"), _w("Content/a.txt", "three\n", _C2)],
     "then": [{"what": "revert_run", "run_id": "r1"}, {"what": "contents", "run_id": "r2", "seq": 1}]},
    # Changed on disk since: skipped, unless forced.
    {"steps": [_w("Content/a.txt", "two\n"), _w("Content/a.txt", "by hand\n", None)],
     "then": [{"what": "revert_entry", "run_id": "r1", "seq": 1}, {"what": "revert_entry", "run_id": "r1", "seq": 1, "force": True}]},
    # A step revert in the middle of a path's writes is blocked by the later one.
    {"steps": [_w("Content/a.txt", "two\n"), _w("Content/a.txt", "three\n")],
     "then": [{"what": "revert_entry", "run_id": "r1", "seq": 1, "step": True},
              {"what": "revert_entry", "run_id": "r1", "seq": 2, "step": True}]},
    # A rename is moved back.
    {"steps": [{"path": "Content/moved.txt", "from": "Content/b.txt", "op": "rename", "ctx": _C1}],
     "then": [{"what": "revert_run", "run_id": "r1"}]},
    # The person's own edits are one run per day; an archived run is locked.
    {"steps": [_w("Content/a.txt", "mine\n", None)],
     "then": [{"what": "archive", "run_id": "HUMAN"}, {"what": "revert_run", "run_id": "HUMAN"}]},
    # A run ends with its status; an applied row is never deleted (it anchors revert).
    {"steps": [_w("Content/a.txt", "two\n")],
     "then": [{"what": "end_run", "run_id": "r1", "status": "error"},
              {"what": "delete_entries", "run_id": "r1", "seqs": [1, 7]}]},
    # Retention drops finished runs past the count and keeps the open one.
    {"steps": [_w("Content/a.txt", "two\n"), _w("Content/b.txt", "sea\n", _C2)],
     "then": [{"what": "end_run", "run_id": "r1", "status": "done"},
              {"what": "prune", "max_age_days": 30, "keep_runs": 0}]},
]


def _fixture(root: Path) -> None:
    shutil.rmtree(root, ignore_errors=True)
    for rel, text in _FILES.items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(text, encoding="utf-8", newline="")


def _disk(root: Path) -> dict[str, str]:
    return {p.relative_to(root).as_posix(): p.read_text(encoding="utf-8") for p in sorted(root.rglob("*")) if p.is_file()}


def _norm(value: Any) -> Any:
    """Times and the random ids of compensating runs differ between any two runs."""
    if isinstance(value, dict):
        return {k: _norm(v) for k, v in value.items() if k not in ("ts", "started", "ended", "archived_at")}
    if isinstance(value, list):
        return [_norm(v) for v in value]
    if isinstance(value, str) and value.startswith("revert:"):
        return "revert:*"
    return value


def _runs(runs: list[dict[str, Any]]) -> list[Any]:
    return sorted((_norm(r) for r in runs), key=lambda r: (str(r.get("run_id")), str(r.get("conv_id"))))


def _drop_ledger(root: Path) -> None:
    from backend.store.repos import ledger as repo
    from frontend.ui_web.workspace_bootstrap import _changesets_storage

    pid = _changesets_storage(str(root)).name
    for run in repo.runs_docs(pid):
        repo.run_delete(pid, run["run_id"])
    repo.index_replace(pid, {})


@pytest.fixture
def project(tmp_path, rust_store, monkeypatch):
    from backend.bridge import client
    from backend.workspace import run_folders

    root = Path(os.path.realpath(tmp_path / "work" / "Isle"))
    monkeypatch.setattr(client, "workspace_roots", lambda: [str(root)])
    monkeypatch.setattr(client, "_recent_project_roots", lambda: [])
    monkeypatch.setattr(run_folders, "granted", lambda: [])
    yield root, rust_store


def _human(then: list[dict[str, Any]], journal: Any, root: Path) -> list[dict[str, Any]]:
    human = next((r["run_id"] for r in journal.list_runs(project_root=str(root), archived=None) if r["run_id"].startswith("human:")), "")
    return [{**ask, "run_id": human} if ask.get("run_id") == "HUMAN" else ask for ask in then]


def _python(case: dict[str, Any], root: Path, monkeypatch: Any) -> dict[str, Any]:
    from backend.bridge.client import resolve_workspace_path
    from backend.workspace import identity, runtime
    from backend.workspace.identity import RunContext
    from backend.workspace.journal import FileChangeJournal
    from backend.workspace.writer import ProjectWriter
    from frontend.ui_web.workspace_bootstrap import _changesets_storage

    journal = FileChangeJournal(_changesets_storage)
    writer = ProjectWriter(root_resolver=lambda: str(root), path_resolver=resolve_workspace_path, journal=journal)
    monkeypatch.setattr(runtime, "get_writer", lambda: writer)
    steps = []
    for step in case["steps"]:
        ctx = step.get("ctx")
        token = identity.bind(RunContext(conv_id=ctx["conv_id"], run_id=ctx["run_id"])) if ctx else None
        try:
            if step.get("op") == "rename":
                src, dst = writer.abs_path(step["from"]), writer.abs_path(step["path"])
                result = writer.path_op("rename", step["path"], source=step["from"], tool="", perform=lambda: os.rename(src, dst))
            else:
                result = writer.write_text(step["path"], step["content"], tool="")
            steps.append({"ok": True, "result": result.to_payload()})
        except Exception as exc:  # noqa: BLE001 - the refusal is the answer
            steps.append({"ok": False, "error": str(exc)})
        finally:
            if token is not None:
                identity.reset(token)
    then = []
    for ask in _human(case["then"], journal, root):
        kw = {"project_root": str(root)}
        try:
            what = ask["what"]
            if what == "revert_run":
                then.append(journal.revert_run(ask["run_id"], force=bool(ask.get("force")), **kw))
            elif what == "revert_entry":
                then.append(journal.revert_entry(ask["run_id"], ask["seq"], force=bool(ask.get("force")), step=bool(ask.get("step")), **kw))
            elif what == "archive":
                then.append(journal.set_archived(run_id=ask["run_id"], archived=True, **kw))
            elif what == "end_run":
                then.append(journal.end_run(ask["run_id"], ask["status"], **kw))
            elif what == "delete_entries":
                then.append(journal.delete_entries(ask["run_id"], ask["seqs"], **kw))
            elif what == "prune":
                from backend.workspace.journal_prune import prune

                then.append(prune(journal, max_age_days=ask["max_age_days"], keep_runs=ask["keep_runs"], **kw))
            else:
                then.append(journal.entry_contents(ask["run_id"], ask["seq"], **kw))
        except Exception as exc:  # noqa: BLE001 - the refusal is the answer
            then.append({"error": str(exc)})
    return {"steps": steps, "then": then, "runs": journal.list_runs(project_root=str(root), limit=50, archived=None)}


def _rust(case: dict[str, Any], root: Path, rust: Any) -> dict[str, Any]:
    from backend.workspace.journal import FileChangeJournal
    from frontend.ui_web.workspace_bootstrap import _changesets_storage

    status, ours = rust.request("/__rs/files/journal", {"root": str(root), "steps": case["steps"], "then": []})
    assert status == 200, ours
    journal = FileChangeJournal(_changesets_storage)
    then = _human(case["then"], journal, root)
    # The steps landed and are journaled; now the asks, on the runs Rust wrote.
    status, asked = rust.request("/__rs/files/journal", {"root": str(root), "steps": [], "then": then})
    assert status == 200, asked
    return {"steps": ours["steps"], "then": asked["then"], "runs": asked["runs"]}


@pytest.mark.parametrize("index", range(len(_CASES)))
def test_a_run_is_journaled_and_reverted_the_same(project, monkeypatch, index) -> None:
    from backend.workspace.journal import FileChangeJournal
    from frontend.ui_web.workspace_bootstrap import _changesets_storage

    root, rust = project
    case = _CASES[index]
    _fixture(root)
    _drop_ledger(root)
    theirs = _python(case, root, monkeypatch)
    their_disk = _disk(root)
    _fixture(root)
    _drop_ledger(root)
    ours = _rust(case, root, rust)
    as_python_reads_it = FileChangeJournal(_changesets_storage).list_runs(project_root=str(root), limit=50, archived=None)
    assert _disk(root) == their_disk
    assert _norm(ours["steps"]) == _norm(theirs["steps"])
    assert _norm(ours["then"]) == _norm(theirs["then"]), f"\n rust   {ours['then']}\n python {theirs['then']}"
    assert _runs(ours["runs"]) == _runs(theirs["runs"])
    assert _runs(as_python_reads_it) == _runs(theirs["runs"])

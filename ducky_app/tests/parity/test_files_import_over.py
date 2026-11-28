"""An import saved over a file that is already there (``ducky_storage_get save_to``):
Rust's ``Op::ImportOver`` leaves the same file, step answer, journal and revert as
Python's ``path_op("import", ...)`` whose ``perform`` writes the bytes over it. Rust runs
it through ``/__rs/files/journal`` (op ``import_over``); the plain ``import`` still
refuses an existing path."""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest

from .test_files_journal import _C1, _disk, _drop_ledger, _fixture, _norm, _runs, project  # noqa: F401 - project is a fixture

_THEN = [{"what": "contents", "run_id": "r1", "seq": 1}, {"what": "revert_run", "run_id": "r1"}]


def _staged(tmp: Path, name: str) -> Path:
    tmp.mkdir(parents=True, exist_ok=True)
    (tmp / name).write_bytes(b"from storage\n")
    return tmp / name


def _python(root: Path, path: str, source: Path, monkeypatch: Any) -> dict[str, Any]:
    from backend.bridge.client import resolve_workspace_path
    from backend.workspace import identity, runtime
    from backend.workspace.identity import RunContext
    from backend.workspace.journal import FileChangeJournal
    from backend.workspace.writer import ProjectWriter
    from frontend.ui_web.workspace_bootstrap import _changesets_storage

    journal = FileChangeJournal(_changesets_storage)
    writer = ProjectWriter(root_resolver=lambda: str(root), path_resolver=resolve_workspace_path, journal=journal)
    monkeypatch.setattr(runtime, "get_writer", lambda: writer)
    dest = Path(writer.abs_path(path))

    def _save() -> None:  # panel_general_storage.ducky_storage_get's perform
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(source.read_bytes())

    token = identity.bind(RunContext(conv_id=_C1["conv_id"], run_id=_C1["run_id"]))
    try:
        step = {"ok": True, "result": writer.path_op("import", path, tool="ducky_storage_get", perform=_save).to_payload()}
    except Exception as exc:  # noqa: BLE001 - the refusal is the answer
        step = {"ok": False, "error": str(exc)}
    finally:
        identity.reset(token)
    disk = _disk(root)
    kw = {"project_root": str(root)}
    then = []
    for ask in _THEN:
        try:
            if ask["what"] == "contents":
                then.append(journal.entry_contents(ask["run_id"], ask["seq"], **kw))
            else:
                then.append(journal.revert_run(ask["run_id"], **kw))
        except Exception as exc:  # noqa: BLE001
            then.append({"error": str(exc)})
    return {"steps": [step], "disk": disk, "then": then, "runs": journal.list_runs(project_root=str(root), limit=50, archived=None), "after": _disk(root)}


def _rust(root: Path, path: str, source: Path, rust: Any, op: str = "import_over") -> dict[str, Any]:
    step = {"op": op, "path": path, "from": str(source), "tool": "ducky_storage_get", "ctx": _C1}
    status, ours = rust.request("/__rs/files/journal", {"root": str(root), "steps": [step], "then": []})
    assert status == 200, ours
    disk = _disk(root)
    status, asked = rust.request("/__rs/files/journal", {"root": str(root), "steps": [], "then": _THEN})
    assert status == 200, asked
    return {"steps": ours["steps"], "disk": disk, "then": asked["then"], "runs": asked["runs"], "after": _disk(root)}


@pytest.mark.parametrize("path", ["Content/a.txt", "Content/new/fresh.txt"])
def test_saving_over_a_file_matches_python(project, tmp_path, monkeypatch, path) -> None:  # noqa: F811 - the fixture
    root, rust = project
    source = _staged(tmp_path / "stage", Path(path).name)
    _fixture(root)
    _drop_ledger(root)
    theirs = _python(root, path, source, monkeypatch)
    _fixture(root)
    _drop_ledger(root)
    ours = _rust(root, path, source, rust)
    assert ours["disk"] == theirs["disk"]
    assert ours["disk"][path] == "from storage\n"
    assert _norm(ours["steps"]) == _norm(theirs["steps"]), f"\n rust   {ours['steps']}\n python {theirs['steps']}"
    assert _norm(ours["then"]) == _norm(theirs["then"]), f"\n rust   {ours['then']}\n python {theirs['then']}"
    assert _runs(ours["runs"]) == _runs(theirs["runs"])
    assert ours["after"] == theirs["after"]


def test_a_plain_import_still_refuses_an_existing_file(project, tmp_path) -> None:  # noqa: F811 - the fixture
    root, rust = project
    _fixture(root)
    _drop_ledger(root)
    ours = _rust(root, "Content/a.txt", _staged(tmp_path / "stage", "a.txt"), rust, op="import")
    assert ours["steps"][0]["ok"] is False and "Already exists" in ours["steps"][0]["error"]
    assert ours["disk"]["Content/a.txt"] == "one\n"

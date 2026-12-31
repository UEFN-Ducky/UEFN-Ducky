"""Panel methods ported in ``panel_misc/``: the Changes drawer and the
UEFN watch (``lag/uefn_watch`` with ``AutoRevive``). The same answers, the same files on
disk and the same ledger from both backends."""

from __future__ import annotations

import os
from pathlib import Path
from typing import Any

import pytest

from .parity_harness import plain
from .test_files_journal import _disk, _drop_ledger, _fixture, _norm, _runs

_C1 = {"conv_id": "c1", "run_id": "r1"}
_C2 = {"conv_id": "c2", "run_id": "r2"}
# What each case seeds: (ctx, path, content); ctx None is the person.
_SEED = [(_C1, "Content/a.txt", "two\n"), (_C1, "Content/new/c.txt", "sea\n"), (_C2, "Content/b.txt", "bee two\n")]

_CASES: list[tuple[str, tuple[Any, ...]]] = [
    ("list_changesets", ()),
    ("list_changesets", ("c1", "", 1, False)),
    ("list_changesets", ("", "", 9999, True)),
    ("get_changeset", (" r1 ",)),
    ("get_changeset", ("nope",)),
    ("get_changeset_entry_contents", ("r1", 2)),
    ("get_changeset_entry_contents", ("r1", "1")),
    ("revert_changeset", ("r1",)),
    ("revert_changeset", ("r2", True, " manual ")),
    ("revert_changeset_entry", ("r1", 1)),
    ("revert_changeset_entry", ("r1", 1, True, True)),
    ("archive_changesets", ("c1",)),
    ("archive_changesets", ("", "", "r2", False)),
    ("delete_changeset_entries", ("r1", [1, 7])),
    ("clear_changesets", ("", "", "r2")),
    ("clear_changesets", ("", "", "", True)),
]


@pytest.fixture
def island(tmp_path, rust_store, monkeypatch):
    """An island selected on both sides; Python's panel writes through a journaling writer."""
    from backend.bridge import client
    from backend.bridge.client import resolve_workspace_path
    from backend.store.repos import settings
    from backend.workspace import run_folders
    from backend.workspace.journal import FileChangeJournal
    from backend.workspace.writer import ProjectWriter
    from frontend.ui_web.workspace_bootstrap import _changesets_storage

    root = Path(os.path.realpath(tmp_path / "work" / "Isle"))
    monkeypatch.setattr(client, "workspace_roots", lambda: [str(root)])
    monkeypatch.setattr(client, "_recent_project_roots", lambda: [])
    monkeypatch.setattr(run_folders, "granted", lambda: [])
    _fixture(root)
    (root / "Isle.uefnproject").write_text("{}", encoding="utf-8")
    settings.replace_all({"uefn_project_root": str(root)}, {})
    assert rust_store.request("/__panel_event", {"type": "project_changed"})[0] == 204
    writer = ProjectWriter(root_resolver=lambda: str(root), path_resolver=resolve_workspace_path, journal=FileChangeJournal(_changesets_storage))
    monkeypatch.setattr("backend.workspace.runtime.get_writer", lambda: writer)  # the journal's revert asks here
    return root, writer, rust_store


def _seed(root: Path, writer: Any) -> None:
    from backend.workspace import identity
    from backend.workspace.identity import RunContext

    (root / "Isle.uefnproject").unlink(missing_ok=True)
    _fixture(root)
    (root / "Isle.uefnproject").write_text("{}", encoding="utf-8")
    _drop_ledger(root)
    for ctx, path, content in _SEED:
        token = identity.bind(RunContext(**ctx))
        try:
            writer.write_text(path, content, tool="")
        finally:
            identity.reset(token)


def _ask(backend: Any, method: str, args: tuple[Any, ...]) -> Any:
    try:
        return plain(backend.call(method, *args))
    except Exception as exc:  # noqa: BLE001 - the refusal is the answer
        return {"error": str(exc)}


def _result(backend: Any, method: str, args: tuple[Any, ...]) -> Any:
    """The method's own answer: ``result`` of a served call, else the whole ``[status, reply]``."""
    answer = _ask(backend, method, args)
    if isinstance(answer, list) and len(answer) == 2 and isinstance(answer[1], dict) and answer[1].get("ok") is True and "result" in answer[1]:
        return answer[1]["result"]
    return answer


@pytest.mark.parametrize("index", range(len(_CASES)))
def test_the_changes_drawer_answers_the_same(island, python, index) -> None:
    from backend.workspace.journal import FileChangeJournal
    from frontend.ui_web.workspace_bootstrap import _changesets_storage

    root, writer, rust = island
    method, args = _CASES[index]
    ledger = lambda: FileChangeJournal(_changesets_storage).list_runs(project_root=str(root), limit=50, archived=None)  # noqa: E731
    _seed(root, writer)
    theirs, their_disk, their_runs = _ask(python, method, args), _disk(root), ledger()
    _seed(root, writer)
    ours = _ask(rust, method, args)
    assert _norm(ours) == _norm(theirs), f"{method}{args}\n rust   {ours}\n python {theirs}"
    assert _disk(root) == their_disk
    assert _runs(ledger()) == _runs(their_runs)


def test_no_project_answers_the_same(island, python) -> None:
    from backend.store.repos import settings

    _, _, rust = island
    settings.replace_all({"uefn_project_root": ""}, {})
    assert rust.request("/__panel_event", {"type": "project_changed"})[0] == 204
    for method, args in (("list_changesets", ()), ("get_changeset", ("r1",)), ("clear_changesets", ())):
        assert _ask(rust, method, args) == _ask(python, method, args), method


_DOWN = {"online": False, "epic_mcp_online": True}
# (UEFN runs, the last status, the clock, (asked the listener, status observed, restarts it))
_ROUNDS: list[tuple[bool, dict[str, Any], float, tuple[bool, dict[str, Any] | None, bool]]] = [
    (False, {}, 0.0, (True, {}, False)),
    (False, {}, 5.0, (False, None, False)),
    (True, {}, 10.0, (True, {}, False)),
    (True, _DOWN, 15.0, (False, _DOWN, False)),
    (True, _DOWN, 20.0, (True, _DOWN, False)),
    (True, _DOWN, 75.0, (True, _DOWN, True)),
    (True, _DOWN, 80.0, (False, _DOWN, False)),
    (True, _DOWN, 195.0, (True, _DOWN, True)),
    (True, {"online": 1, "epic_mcp_online": True}, 200.0, (False, {"online": 1, "epic_mcp_online": True}, False)),
    (True, {"online": True}, 225.0, (True, {"online": True}, False)),
    (True, {"online": True}, 230.0, (False, {"online": True}, False)),
    (True, _DOWN, 235.0, (False, _DOWN, False)),
    (False, _DOWN, 240.0, (True, {}, False)),
    (True, _DOWN, 245.0, (True, _DOWN, False)),
    (True, _DOWN, 305.0, (True, _DOWN, True)),
]


def test_the_uefn_watch_asks_and_restarts_on_the_right_rounds(rust) -> None:
    status, rounds = rust.request("/__rs/uefn_watch/rounds", {"rounds": [{"running": r, "status": s, "now": n} for r, s, n, _ in _ROUNDS]})
    assert status == 200, rounds
    assert [(r["asked"], r["observed"], r["revive"]) for r in rounds] == [want for *_, want in _ROUNDS]

"""The Content pane's file changes as panel methods (``files/panel.rs``) against
``panel_api_project.py``: the same calls on the open project (a temp island set as the
project setting) answer alike and leave the same files on both backends."""

from __future__ import annotations

import json
import os
import shutil
from pathlib import Path
from typing import Any

import pytest

_FILES = {"Content/a.txt": "one\n", "Content/Data/b.txt": "bee\n"}
_OUTSIDE = {"drop.txt": "dropped\n", "kit/c.txt": "sea\n"}


def _cases(outside: Path) -> list[list[tuple[str, tuple[Any, ...]]]]:
    return [
        [("create_project_folder", ("Content", "New")),
         ("create_project_folder", ("Content", "New")),
         ("create_project_file", ("Content/New", "notes", "hi\n")),
         ("create_project_file", ("Content", "../x.txt", "")),
         ("create_project_verse_file", ("Content/New", "game", ""))],
        [("copy_project_entry", ("Content/a.txt", "Content")),
         ("rename_project_entry", ("Content/a copy.txt", "z.txt")),
         ("move_project_entry", ("Content/z.txt", "Content/Data")),
         ("move_project_entry", ("Content/Data", "Content/Data")),
         ("move_project_entry", ("Content/gone.txt", "Content"))],
        [("delete_project_entry", ("Content/Data",)),
         ("restore_trashed_entry", ("$last",)),
         ("restore_trashed_entry", ("$last",)),
         ("delete_project_entry", ("Content/never.txt",)),
         ("delete_project_entry", ("",))],
        [("import_external_entries", ("Content", [str(outside / "drop.txt"), str(outside / "kit"), str(outside / "missing.txt")]))],
        [("write_project_file", ("Content/a.txt", "saved\n")),
         ("write_project_file", ("Content/New.verse", "x := 1\n")),
         ("write_project_file", (f"ext:{outside.as_posix()}/drop.txt", "ext\n")),
         ("write_project_file", ("Content/p.png", "x"))],
    ]


def _fixture(root: Path, outside: Path) -> None:
    for base, files in ((root, _FILES), (outside, _OUTSIDE)):
        shutil.rmtree(base, ignore_errors=True)
        for rel, text in files.items():
            (base / rel).parent.mkdir(parents=True, exist_ok=True)
            (base / rel).write_text(text, encoding="utf-8", newline="")
    (root / "Isle.uefnproject").write_text("{}", encoding="utf-8")


def _disk(*bases: Path) -> dict[str, str]:
    return {
        f"{i}/{p.relative_to(base).as_posix()}": p.read_text(encoding="utf-8", errors="replace")
        for i, base in enumerate(bases)
        for p in sorted(base.rglob("*"))
        if p.is_file() and ".undo-trash" not in p.parts
    }


def _norm(value: Any) -> Any:
    if isinstance(value, dict):
        return {k: ("*" if k in ("trash_token", "mtime_ns") else _norm(v)) for k, v in value.items()}
    if isinstance(value, list):
        return [_norm(v) for v in value]
    return value


@pytest.fixture
def both(tmp_path, python, rust_store, monkeypatch):
    from backend.mcp_plugins import epic_verse_files
    from backend.store.repos import settings

    root = Path(os.path.realpath(tmp_path / "work" / "Isle"))
    outside = Path(os.path.realpath(tmp_path / "outside"))
    root.mkdir(parents=True)
    settings.replace_all({"uefn_project_root": str(root)}, {})
    monkeypatch.setattr(epic_verse_files, "island_package", lambda _root: "")  # UEFN closed
    pushed: list[dict] = []
    python.api._push = pushed.append
    # The harness panel has no Verse editor object: its write_file is verse_editor.io's.
    from frontend.ui_web.verse_editor import io

    monkeypatch.setattr(python.api, "_verse_editor", io, raising=False)
    return python, rust_store, root, outside


def _run(backend: Any, calls: list[tuple[str, tuple[Any, ...]]]) -> list[Any]:
    out, last = [], ""
    for method, args in calls:
        args = tuple(last if a == "$last" else a for a in args)
        status, reply = backend.call(method, *args)
        reply = json.loads(json.dumps(reply))
        token = (reply.get("result") or {}).get("trash_token") if isinstance(reply.get("result"), dict) else None
        last = token or last
        out.append([status, reply])
    return out


@pytest.mark.parametrize("index", range(5))
def test_a_panel_file_change_answers_and_lands_the_same(both, index) -> None:
    python, rust, root, outside = both
    calls = _cases(outside)[index]
    _fixture(root, outside)
    theirs = _run(python, calls)
    their_disk = _disk(root, outside)
    _fixture(root, outside)
    ours = _run(rust, calls)
    assert _norm(ours) == _norm(theirs), f"\n rust   {ours}\n python {theirs}"
    assert _disk(root, outside) == their_disk


def test_no_project_is_refused_alike(both) -> None:
    from backend.store.repos import settings

    python, rust, _root, _outside = both
    settings.replace_all({}, {})
    for method, args in (("create_project_folder", ("Content", "x")), ("delete_project_entry", ("Content/a.txt",))):
        assert _norm(rust.call(method, *args)) == _norm(python.call(method, *args)), method

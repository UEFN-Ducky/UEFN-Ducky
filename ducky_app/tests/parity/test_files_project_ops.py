"""The Content pane's file changes: the same answers and the same files on disk from both
backends. Rust runs the calls through ``/__rs/files/ops`` (``files/project_ops.rs``);
Python through ``frontend.ui_web.project_files`` with its pipeline on the same island."""

from __future__ import annotations

import os
import shutil
from pathlib import Path
from typing import Any

import pytest

_FILES = {"Content/a.txt": "one\n", "Content/Data/b.txt": "bee\n",
          "Content/Verse/Probe/a.verse": "a\n", "Content/Verse/Probe/Sub/b.verse": "b\n"}
_OUTSIDE = {"drop.txt": "dropped\n", "kit/c.txt": "sea\n", "pic.png": "\x89PNG\r\n"}


def _c(method: str, **args: Any) -> dict[str, Any]:
    return {"method": method, "args": args}


def _cases(outside: Path) -> list[list[dict[str, Any]]]:
    ext = f"ext:{outside.as_posix()}"
    return [
        # New folders and files, with the refusals a name or a clash gets.
        [_c("create_project_folder", parent_relative="Content", name="New"),
         _c("create_project_folder", parent_relative="Content", name="New"),
         _c("create_project_file", parent_relative="Content/New", name="notes", content="hi\n"),
         _c("create_project_file", parent_relative="Content/New", name="pic.png"),
         _c("create_project_file", parent_relative="Content", name="../x.txt"),
         _c("create_project_verse_file", parent_relative="Content/New", name="game")],
        # Copies are renamed on a clash; a rename and a move; a folder never into itself.
        [_c("copy_project_entry", source_relative="Content/a.txt", dest_parent_relative="Content"),
         _c("copy_project_entry", source_relative="Content/a.txt", dest_parent_relative="Content"),
         _c("rename_project_entry", source_relative="Content/a copy.txt", new_name="z.txt"),
         _c("rename_project_entry", source_relative="Content/z.txt", new_name="a.txt"),
         _c("move_project_entry", source_relative="Content/z.txt", dest_parent_relative="Content/Data"),
         _c("move_project_entry", source_relative="Content/Data", dest_parent_relative="Content/Data"),
         _c("copy_project_entry", source_relative="Content/Data", dest_parent_relative="Content"),
         _c("move_project_entry", source_relative="Content/gone.txt", dest_parent_relative="Content")],
        # Delete to the trash, Ctrl+Z, and a second Ctrl+Z that has nothing left.
        [_c("delete_project_entry", relative_path="Content/Data"),
         _c("restore_trashed_entry", trash_token="$last"),
         _c("restore_trashed_entry", trash_token="$last"),
         _c("delete_project_entry", relative_path="")],
        # Dropped in from Explorer: files and folders copied, bad ones named.
        [_c("import_external_entries", dest_parent_relative="Content",
            source_paths=[str(outside / "drop.txt"), str(outside / "kit"), str(outside / "missing.txt"), str(outside / "drop.txt")])],
        # A dragged-in file saved in place; a picture never; outside paths are read-only.
        [_c("write_external_file", encoded=f"{ext}/drop.txt", content="edited\n"),
         _c("write_external_file", encoded=f"{ext}/pic.png", content="x"),
         _c("write_external_file", encoded="Content/a.txt", content="x"),
         _c("create_project_folder", parent_relative=f"abs:{outside.as_posix()}", name="x")],
        # The editor's save: a project file through the pipeline, an ext: file in place.
        [_c("write_project_file", relative_path="Content/a.txt", content="saved\n"),
         _c("write_project_file", relative_path="Content/New/n.verse", content="x := 1\n"),
         _c("write_project_file", relative_path=f"{ext}/drop.txt", content="ext\n"),
         _c("write_project_file", relative_path="Content/p.png", content="x"),
         _c("write_project_file", relative_path=f"abs:{outside.as_posix()}/drop.txt", content="x")],
        # Verse entries with UEFN closed: moved file by file, answered with via "disk".
        [_c("rename_project_entry", source_relative="Content/Verse/Probe", new_name="Renamed"),
         _c("move_project_entry", source_relative="Content/Verse/Renamed", dest_parent_relative="Content"),
         _c("rename_project_entry", source_relative="Content/Renamed/a.verse", new_name="a.txt"),
         _c("delete_project_entry", relative_path="Content/Renamed"),
         _c("restore_trashed_entry", trash_token="$last")],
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
def project(tmp_path, rust_store, monkeypatch):
    from backend.bridge import client
    from backend.workspace import run_folders
    from frontend.ui_web import project_files as pf

    root = Path(os.path.realpath(tmp_path / "work" / "Isle"))
    outside = Path(os.path.realpath(tmp_path / "outside"))
    monkeypatch.setattr(client, "workspace_roots", lambda: [str(root)])
    monkeypatch.setattr(client, "_recent_project_roots", lambda: [])
    monkeypatch.setattr(run_folders, "granted", lambda: [])
    monkeypatch.setattr(pf, "_project_root", lambda: root)
    monkeypatch.setattr(pf, "_is_folder_root", lambda _root: False)
    monkeypatch.setattr(pf, "_other_project_content_folders", lambda: [])
    yield root, outside, rust_store


def _python(calls: list[dict[str, Any]], root: Path, monkeypatch: Any) -> list[Any]:
    from backend.bridge.client import resolve_workspace_path
    from backend.workspace import runtime
    from backend.workspace.writer import ProjectWriter
    from frontend.ui_web import project_files as pf
    from backend.mcp_plugins import epic_verse_files
    from frontend.ui_web.verse_editor import io

    monkeypatch.setattr(epic_verse_files, "island_package", lambda _root: "")  # UEFN closed

    def write_project_file(relative_path: str, content: str) -> dict[str, object]:
        # PanelApi.write_project_file, without the panel object.
        if relative_path.strip().replace("\\", "/").lower().startswith(pf.EXT_PATH_PREFIX):
            return pf.write_external_file(relative_path, content)
        return io.write_file(relative_path, content)

    writer = ProjectWriter(root_resolver=lambda: str(root), path_resolver=resolve_workspace_path)
    monkeypatch.setattr(runtime, "get_writer", lambda: writer)
    out, last = [], ""
    for call in calls:
        args = dict(call["args"])
        if args.get("trash_token") == "$last":
            args["trash_token"] = last
        try:
            method = write_project_file if call["method"] == "write_project_file" else getattr(pf, call["method"])
            done = method(**args)
        except Exception as exc:  # noqa: BLE001 - the refusal is the answer
            done = {"error": str(exc)}
        last = done.get("trash_token", last)
        out.append(done)
    return out


@pytest.mark.parametrize("index", range(7))
def test_a_panel_file_change_answers_and_lands_the_same(project, monkeypatch, index) -> None:
    root, outside, rust = project
    calls = _cases(outside)[index]
    _fixture(root, outside)
    theirs = _python(calls, root, monkeypatch)
    their_disk = _disk(root, outside)
    _fixture(root, outside)
    status, ours = rust.request("/__rs/files/ops", {"root": str(root), "folder": False, "calls": calls})
    assert status == 200, ours
    assert _norm(ours) == _norm(theirs), f"\n rust   {ours}\n python {theirs}"
    assert _disk(root, outside) == their_disk

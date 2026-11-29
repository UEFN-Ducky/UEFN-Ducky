"""Search in Files (``search_workspace``) and replace (``replace_workspace``): the same
answer from both backends, and the same files left behind by a replace. Temp folders
only: the island, the folder project and the chats are made here."""

from __future__ import annotations

import shutil
from pathlib import Path
from typing import Any

import pytest

from backend.store.repos import chats, projects, settings

from .parity_harness import plain

_LIST = "_no_project"

_ISLAND = {
    "SearchIsle.uefnproject": "{}",
    "Content/game.verse": "using { /Verse.org/Simulation }\n\nNeedle := 1\nneedle_two := needle\n",
    "Content/Sub/deep.verse": "a := needle\r\nb := 2\rc := NEEDLE\n",
    "Content/Sub/notes.txt": "a needle in a note é " + "x" * 200 + " needle\n",
    "Content/Needle Folder/plain.md": "nothing here\n",
    "Content/Map.umap": "needle in an engine file",
    "Content/__ExternalActors__/a.txt": "needle hidden",
    "Content/picture.png": b"\x89PNG\r\n\x1a\nneedle",
    "Saved/log.txt": "needle outside Content",
}
_FOLDER = {
    "README.md": "# needle\n",
    "src/main.py": "needle = 'Needle'\n",
    "node_modules/x/index.js": "needle",
    ".git/config": "needle",
}


def _put(root: Path, files: dict[str, Any]) -> None:
    for rel, body in files.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(body.encode() if isinstance(body, str) else body)


def _files(root: Path) -> dict[str, bytes]:
    return {p.relative_to(root).as_posix(): p.read_bytes() for p in sorted(root.rglob("*")) if p.is_file() and ".undo-trash" not in p.parts}


def _forget() -> None:
    from frontend import project_kind
    from frontend.ui_web import known_projects

    known_projects.forget_cache()
    project_kind.forget_cached_kind()


@pytest.fixture
def site(tmp_path, rust_store, python):
    island, folder = tmp_path / "work" / "SearchIsle", tmp_path / "work" / "Plain"
    _put(island, _ISLAND)
    _put(folder, _FOLDER)
    projects.touch(str(island), name="SearchIsle", when=2.0, kind="uefn")
    projects.touch(str(folder), name="Plain", when=1.0, kind="folder")

    class Site:
        pass

    def open_(root: Path, hidden: bool = False) -> None:
        settings.replace_all({"uefn_project_root": str(root), "show_hidden_project_files": hidden}, {})
        _forget()
        assert rust_store.request("/__panel_event", {"type": "project_changed"})[0] == 204

    def same(method: str, *args: Any) -> Any:
        theirs, ours = python.call(method, *args), rust_store.call(method, *args)
        assert plain(ours) == plain(theirs), f"{method}{args}:\n rust   {ours}\n python {theirs}"
        return plain(theirs)

    Site.island, Site.folder, Site.open, Site.same = island, folder, staticmethod(open_), staticmethod(same)
    _forget()
    yield Site
    _forget()


def _result(answer: Any) -> Any:
    status, reply = answer
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


def test_search_finds_the_same_files(site) -> None:
    site.open(site.island)
    for args in [
        ("needle",),
        ("needle", "files", True),
        ("needle", "files", False, True),
        ("needle", "both", False, False, 3),
        ("needle folder", "files"),
        ("  ", "both"),
        ("needle", "nonsense"),
    ]:
        found = _result(site.same("search_workspace", *args))
    assert found["scope"] == "both"
    paths = [r["path"] for r in _result(site.same("search_workspace", "needle", "files"))["file_results"]]
    assert "Content/Sub/deep.verse" in paths and "Content/Map.umap" not in paths and not any("png" in p for p in paths)
    site.open(site.island, hidden=True)
    site.same("search_workspace", "needle", "files")
    site.open(site.folder)
    site.same("search_workspace", "needle", "files")


def test_search_without_a_project_is_refused_alike(site) -> None:
    settings.replace_all({"uefn_project_root": ""}, {})
    site.same("search_workspace", "needle", "files")
    site.same("search_workspace", "", "files")


def test_chat_titles_and_duckies_are_searched_alike(site) -> None:
    from frontend.ui_web.chats import store

    store._repo()
    for doc in [
        {"id": "c1", "title": "Find the needle", "folder_id": "", "created": 1.0, "updated": 2.0},
        {"id": "c2", "title": "Other", "ducky_name": "Needle Ducky", "folder_id": "", "created": 1.0, "updated": 3.0},
        {"id": "c3", "title": "Quiet", "ducky_personality": "a needle lover", "folder_id": "", "created": 1.0, "updated": 4.0},
    ]:
        chats.conv_save(_LIST, doc, messages=None)
    site.open(site.island)
    for args in [("needle", "chats"), ("needle", "both"), ("NEEDLE", "chats", True), ("needle lover", "chats")]:
        site.same("search_workspace", *args)


def _replace_on_both(site, root: Path, *args: Any) -> None:
    """Python replaces in ``root``, Rust in a fresh copy of it; the files must match."""
    start = _files(root)
    before = root.with_name(root.name + "-before")
    shutil.copytree(root, before)
    site.open(root)
    theirs = site.python.call("replace_workspace", *args)
    python_files = _files(root)
    shutil.rmtree(root)
    shutil.copytree(before, root)
    assert _files(root) == start
    site.open(root)
    ours = site.rust.call("replace_workspace", *args)
    assert plain(ours) == plain(theirs), f"replace_workspace{args}: rust {ours} != python {theirs}"
    assert _files(root) == python_files


@pytest.fixture
def both(site, python, rust_store):
    site.python, site.rust = python, rust_store
    return site


def test_replace_leaves_the_same_files(both) -> None:
    _replace_on_both(both, both.folder, "needle", "pin")
    _replace_on_both(both, both.island, "needle", r"[\g<0>]\t", False, True)
    island = _files(both.island)
    assert island["Content/Sub/notes.txt"] == _ISLAND["Content/Sub/notes.txt"].encode()  # only .verse on an island
    _ = _result(both.same("replace_workspace", "", "x"))

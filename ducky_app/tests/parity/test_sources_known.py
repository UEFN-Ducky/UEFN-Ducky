"""The Projects window from both backends (``sources/known.rs`` against
``known_projects.py`` + ``PanelApi.list_known_projects``), on temp islands and folders in
one shared ducky.db. The cases are ``test_known_projects.py``'s. Skips until the backend
answers ``list_known_projects``."""

from __future__ import annotations

import json
import os
from pathlib import Path

import pytest

from frontend.ui_web import known_projects

from .parity_harness import PythonBackend


def _island(parent: Path, name: str, key_art: bool = True) -> Path:
    root = parent / name
    (root / "Content").mkdir(parents=True)
    data = {"title": name, "plugins": [{"name": name, "bIsRoot": True}]}
    if key_art:
        (root / "Resources").mkdir()
        (root / "Resources" / "Icon128.png").write_bytes(b"\x89PNG")
        data["keyArt"] = "Resources/Icon128.png"
    (root / f"{name}.uefnproject").write_text(json.dumps(data), encoding="utf-8")
    return root.resolve()


@pytest.fixture
def port(monkeypatch) -> None:
    """Both backends build the key-art URL on one port (set before the Rust one starts).
    Python's is pinned too: it reads ``settings.PANEL_LISTENER_PORT``, which another file's
    test may have left elsewhere."""
    from frontend import settings

    monkeypatch.setenv("UEFN_DUCKY_PANEL_PORT", "4321")
    monkeypatch.setattr(settings, "PANEL_LISTENER_PORT", 4321)


@pytest.fixture
def docs(port, rust_store, tmp_path: Path) -> Path:
    d = tmp_path / "Documents"  # rust_store's UEFN_DUCKY_DOCUMENTS_DIR
    (d / "Fortnite Projects").mkdir(parents=True)
    return d


_PYTHON: dict[str, PythonBackend] = {}


def _both(rust_store) -> dict:
    known_projects.forget_cache()
    # one Python per test: its second call replays the second recorded answer
    python = _PYTHON.setdefault(os.environ.get("PYTEST_CURRENT_TEST", ""), PythonBackend())
    theirs = python.call("list_known_projects", False)
    status, ours = rust_store.call("list_known_projects", False)
    if status == 404 or (isinstance(ours, dict) and "unknown method" in str(ours.get("error", ""))):
        pytest.skip("Ducky-Backend does not answer list_known_projects yet")
    assert (status, ours) == theirs
    assert theirs[1]["ok"] is True, theirs
    return theirs[1]["result"]


def _select(path: Path) -> None:
    from frontend.settings import PanelSettings

    s = PanelSettings.load()
    s.uefn_project_root = str(path)
    s.save()


def test_islands_in_fortnite_projects_and_beside_saved_ones_are_listed_alike(docs: Path, tmp_path: Path, rust_store) -> None:
    from frontend.ui_web.recent_projects import add_recent_project

    fortnite = docs / "Fortnite Projects"
    a, b = _island(fortnite, "CardGame"), _island(fortnite, "Tycoony", key_art=False)
    (fortnite / "NotAnIsland").mkdir()
    elsewhere = tmp_path / "Elsewhere"
    saved = _island(elsewhere, "Saved")
    _island(elsewhere, "Sibling")
    repo = tmp_path / "repo"
    repo.mkdir()
    (repo / "project.godot").write_text("", encoding="utf-8")
    add_recent_project(str(saved), kind="uefn")
    add_recent_project(str(repo), kind="folder")

    listing = _both(rust_store)
    by_path = {r["path"]: r for r in listing["projects"]}
    assert by_path[str(a)]["source"] == "uefn" and by_path[str(a)]["thumbnail_url"].endswith(by_path[str(a)]["slug"])
    assert not by_path[str(b)]["has_thumbnail"] and by_path[str(saved)]["last_opened"] > 0

    (a / "Content" / "Python").mkdir()
    (a / "Content" / "Python" / "init_unreal.py").write_text("", encoding="utf-8")
    _select(b)
    listing = _both(rust_store)
    assert next(r for r in listing["projects"] if r["path"] == str(a))["listener_ready"] is True
    assert next(r for r in listing["projects"] if r["path"] == str(b))["active"] is True


def test_a_selected_folder_nobody_opened_comes_first(docs: Path, tmp_path: Path, rust_store) -> None:
    _island(docs / "Fortnite Projects", "One")
    lone = tmp_path / "Lone"
    lone.mkdir()
    _select(lone)
    assert _both(rust_store)["projects"][0]["path"] == str(lone.resolve())


def test_a_removed_island_stays_out_of_the_list(docs: Path, rust_store) -> None:
    from frontend.ui_web.recent_projects import remove_recent_project

    gone = _island(docs / "Fortnite Projects", "Gone")
    kept = _island(docs / "Fortnite Projects", "Kept")
    remove_recent_project(str(gone))
    assert [r["path"] for r in _both(rust_store)["projects"]] == [str(kept)]


def test_key_art_outside_the_island_is_no_thumbnail(docs: Path, tmp_path: Path, rust_store) -> None:
    status, reply = rust_store.request("/__rs/sources/thumbnail_path", {"root": ""})
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/sources yet")
    inside = _island(docs / "Fortnite Projects", "Art")
    outside = _island(docs / "Fortnite Projects", "Escape", key_art=False)
    (tmp_path / "secret.png").write_bytes(b"\x89PNG")
    data = json.loads((outside / "Escape.uefnproject").read_text(encoding="utf-8"))
    data["keyArt"] = "../../../secret.png"
    (outside / "Escape.uefnproject").write_text(json.dumps(data), encoding="utf-8")
    for root in (inside, outside, docs / "missing"):
        status, reply = rust_store.request("/__rs/sources/thumbnail_path", {"root": str(root)})
        assert (status, reply) == (200, {"ok": True, "result": known_projects.thumbnail_path(str(root))}), root

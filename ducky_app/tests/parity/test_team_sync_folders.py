"""Team folders, core's side, from both backends (``team_sync/folders.rs``,
``uefn_plugins/team_folders.py``): manifest declarations and their errors, names, project
ids, and deleting a folder on a temp tree. Skips until the backend serves
``/__rs/team_sync/folders/...``."""

from __future__ import annotations

import dataclasses
import os
import stat
import sys

import pytest

from backend.uefn_plugins import team_folders

ROOT = "{LOCALAPPDATA}/UEFN-Ducky/kit/scenes"


def _rust(rust_store, function: str, **body):
    status, reply = rust_store.request(f"/__rs/team_sync/folders/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/team_sync/folders yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


def _folder(f: team_folders.Folder) -> dict:
    row = {k: list(v) if isinstance(v, tuple) else v for k, v in dataclasses.asdict(f).items()}
    return {**row, "project": f.project}


MANIFESTS = [
    {},
    {"team_folders": "x"},
    {"team_folders": []},
    {"team_folders": [{"id": "scenes", "root": ROOT, "unit": "*"}]},
    {"team_folders": [{"id": "scenes", "root": "{PROJECT}/Saved/kit", "unit": "file", "lock": "none", "last": ["*/a.json"],
                       "ignore": ["**/*.tmp"], "after_pull": "reload", "on_locked": "quarantine", "merge": []}]},
    {"team_folders": [{"id": "A", "root": "{LOCALAPPDATA}/UEFN-Ducky/chats", "unit": 3, "lock": "x", "zz": 1, "aa": 2}]},
    {"team_folders": [7, {"root": "C:/x"}, {"id": "", "root": "{PROJECT}/", "unit": None}]},
    {"team_folders": [{"id": "a", "root": "{LOCALAPPDATA}/Other/x", "unit": "."},
                      {"id": "b", "root": "{PROJECT}/a/../b", "unit": "."},
                      {"id": "c", "root": "{PROJECT}/a:b", "unit": "."},
                      {"id": "d", "root": "{PROJECT}/end. ", "unit": "."},
                      {"id": "e", "root": "{PROJECT}/" + "x" * 200, "unit": "."}]},
    {"team_folders": [{"id": "a", "root": ROOT, "unit": "*", "last": "x"},
                      {"id": "b", "root": ROOT + "2", "unit": "*", "ignore": [1]},
                      {"id": "c", "root": ROOT + "3", "unit": "*", "merge": ["/abs"]},
                      {"id": "d", "root": ROOT + "4", "unit": "*", "last": ["a\\b"]},
                      {"id": "e", "root": ROOT + "5", "unit": "*", "last": ["a/../b"]},
                      {"id": "f", "root": ROOT + "6", "unit": "*", "last": ["x"] * 65}]},
    {"team_folders": [{"id": "a", "root": ROOT, "unit": "*"}, {"id": "a", "root": ROOT + "x", "unit": "*"},
                      {"id": "b", "root": ROOT + "/inner", "unit": "*"}, {"id": "c", "root": ROOT.upper() + "/", "unit": "*"}]},
    {"team_folders": [{"id": f"f{i}", "root": f"{{PROJECT}}/f{i}", "unit": "*"} for i in range(10)]},
    {"team_folders": [{"id": "a", "root": ROOT, "unit": "*"}], "data_sharing": False},
    {"team_folders": [{"id": "ok\n", "root": ROOT, "unit": "*"}]},
]


@pytest.mark.parametrize("manifest", MANIFESTS)
def test_declarations_read_the_same(rust_store, manifest) -> None:
    assert _rust(rust_store, "declaration_errors", manifest=manifest) == team_folders.declaration_errors(manifest)
    assert _rust(rust_store, "declarations", manifest=manifest) == [_folder(f) for f in team_folders.declarations(manifest)]


@pytest.mark.parametrize("name", ["Scenes", "STRASSE", "Straße", "e\u0301", "ǅ", ""])
def test_names_compare_the_same(rust_store, name) -> None:
    assert _rust(rust_store, "norm_name", name=name) == team_folders.norm_name(name)


@pytest.mark.parametrize("mount,folder", [("My Island", "x"), ("", "Smash.Fort"), ("...", "___"), ("Ünïcode Ísland", "y"), ("", "a" * 80)])
def test_project_ids_match(rust_store, tmp_path, monkeypatch, mount, folder) -> None:
    from frontend import project_kind

    monkeypatch.setattr(project_kind, "island_mount_name", lambda _root: mount)
    root = str(tmp_path / folder)
    assert _rust(rust_store, "project_id_from", mount=mount, project_root=root) == team_folders.project_id_for(root)


def _tree(base) -> tuple:
    """A folder with a read-only file, a nested folder and (on Windows) a junction out of it."""
    outside = base / "outside"
    outside.mkdir(parents=True)
    (outside / "keep.txt").write_text("keep")
    tree = base / "tree"
    (tree / "sub").mkdir(parents=True)
    (tree / "sub" / "a.txt").write_text("a")
    ro = tree / "ro.txt"
    ro.write_text("ro")
    os.chmod(ro, stat.S_IREAD)
    if sys.platform == "win32":
        import _winapi

        _winapi.CreateJunction(str(outside), str(tree / "link"))
    return tree, outside


def test_remove_tree_deletes_alike_and_never_follows_a_junction(rust_store, tmp_path) -> None:
    py_tree, py_outside = _tree(tmp_path / "py")
    rs_tree, rs_outside = _tree(tmp_path / "rs")
    assert _rust(rust_store, "remove_tree", path=str(rs_tree)) is team_folders.remove_tree(py_tree) is True
    assert not py_tree.exists() and not rs_tree.exists()
    assert (py_outside / "keep.txt").read_text() == (rs_outside / "keep.txt").read_text() == "keep"
    missing = tmp_path / "missing"
    assert _rust(rust_store, "remove_tree", path=str(missing)) is team_folders.remove_tree(missing) is True


def test_a_single_file_goes_too(rust_store, tmp_path) -> None:
    py_file, rs_file = tmp_path / "py.txt", tmp_path / "rs.txt"
    for f in (py_file, rs_file):
        f.write_text("x")
        os.chmod(f, stat.S_IREAD)
    assert _rust(rust_store, "remove_tree", path=str(rs_file)) is team_folders.remove_tree(py_file) is True
    assert not py_file.exists() and not rs_file.exists()


def test_the_texts_match(rust_store) -> None:
    got = _rust(rust_store, "constants")
    assert got["PULLING"] == team_folders.PULLING and got["TEST_RUNNING"] == team_folders.TEST_RUNNING
    assert set(got["CORE_DIRS"]) == set(team_folders.CORE_DIRS)

"""The panel's "show it to me" calls and small state calls in Rust (`port_more/shell.rs`):
the same call opens the same thing and answers the same.

Nothing really opens: Rust records the program it would start (`/__rs/os/opened`), and
Python's `os.startfile`, `subprocess.run` and `webbrowser.open` record the same lines here.
"""

from __future__ import annotations

import sys
import threading
from typing import Any

import pytest

from .parity_harness import check_same, plain

pytestmark = pytest.mark.skipif(sys.platform != "win32", reason="the openers are Windows' (explorer, rundll32, ms-settings)")


@pytest.fixture(autouse=True)
def _site(monkeypatch):
    """The download page's site, set before the Rust backend starts (it inherits it)."""
    monkeypatch.setenv("DUCKYOS_BASE_URL", "https://example.test/")


@pytest.fixture
def opened(monkeypatch) -> list[list[str]]:
    """What Python would have started, as the program lines Rust records."""
    import os
    import subprocess
    import webbrowser

    seen: list[list[str]] = []
    monkeypatch.setattr(os, "startfile", lambda target, *a, **k: seen.append(["explorer", str(target)]), raising=False)
    monkeypatch.setattr(subprocess, "run", lambda argv, *a, **k: seen.append([str(part) for part in argv]))
    monkeypatch.setattr(webbrowser, "open", lambda url, *a, **k: seen.append(["rundll32", "url.dll,FileProtocolHandler", url]))
    return seen


def _rust_opened(rust) -> list[list[str]]:
    status, reply = rust.request("/__rs/os/opened", {})
    assert status == 200, reply
    return reply


def _same_opening(python, rust, opened, method: str, *args: Any) -> None:
    opened.clear()
    answer = plain(python.call(method, *args))
    was = python.after(method, lambda: list(opened))
    _rust_opened(rust)  # forget earlier ones (a replayed Python answer ran it on Rust too)
    assert answer == plain(rust.call(method, *args)), method
    assert _rust_opened(rust) == was, method


def _island(tmp_path):
    from frontend.settings import PanelSettings

    root = tmp_path / "Isle"
    (root / "Content" / "Meshes").mkdir(parents=True)
    (root / "Isle.uefnproject").write_text("{}", encoding="utf-8")
    (root / "Content" / "Meshes" / "Rock.uasset").write_bytes(b"x")
    settings = PanelSettings.load()
    settings.uefn_project_root = str(root)
    settings.save()
    return root


def test_data_folders_open_alike(rust_store, python, opened) -> None:
    from backend.store import db

    # Python's opener wrote mcp.json before showing it; with mcp.json there both select the file.
    mcp = db.app_root() / "mcp.json"
    if not mcp.exists():
        mcp.write_text("{}", encoding="utf-8")
    for method, args in (
        ("open_appdata", ()),
        ("open_skill_pack_folder", ("verse",)),
        ("open_uefn_plugins_folder", ()),
        ("open_mcp_plugins_folder", ()),
    ):
        _same_opening(python, rust_store, opened, method, *args)
    # Python's opener is gone: Rust shows the duckies folder in app data
    _rust_opened(rust_store)
    assert plain(rust_store.call("open_custom_duckies_folder")) == [200, {"ok": True, "result": None}]
    assert _rust_opened(rust_store) == [["explorer", str(db.app_root() / "duckies")]]


def test_a_project_path_is_shown_in_its_folder(rust_store, python, opened, tmp_path) -> None:
    _island(tmp_path)
    for rel in ("Content/Meshes/Rock.uasset", "Content/Meshes"):
        _same_opening(python, rust_store, opened, "open_project_path_in_explorer", rel)


def test_a_project_file_opens_with_its_program(rust_store, python, opened, tmp_path) -> None:
    _island(tmp_path)
    _same_opening(python, rust_store, opened, "open_project_file", "Content/Meshes/Rock.uasset")
    # A folder, a missing file and a path out of the project are refused alike.
    for rel in ("Content/Meshes", "Content/Nope.uasset", "../elsewhere.txt"):
        _same_opening(python, rust_store, opened, "open_project_file", rel)


def test_the_download_page(rust_store, python, opened) -> None:
    _same_opening(python, rust_store, opened, "open_download_page")


def test_open_asset_in_uefn_with_uefn_closed(uefn_closed, rust_store, python, monkeypatch) -> None:
    import backend.bridge as bridge

    def offline(*_a: Any, **_k: Any) -> Any:
        raise ConnectionError("UEFN is closed")

    monkeypatch.setattr(bridge, "post_command_to_listener", offline)
    for rel in ("Content/Meshes/Rock.uasset", "Content/Maps/Main.umap", "Content/Folder/"):
        (status, theirs), (rust_status, ours) = plain(python.call("open_asset_in_uefn", rel)), plain(rust_store.call("open_asset_in_uefn", rel))
        assert status == rust_status == 200
        # The offline sentence is each bridge's own.
        for reply in (theirs, ours):
            reply["result"].pop("error", None)
        assert ours == theirs, rel


def test_project_info(rust_store, python, tmp_path) -> None:
    check_same(python, rust_store, "get_project_info")
    _island(tmp_path)
    check_same(python, rust_store, "get_project_info")


def test_the_import_drop_target(rust_store, python) -> None:
    python.api._import_drop_lock = threading.Lock()
    python.api._import_drop_target = ""
    for target in (" Content/Meshes ", "", "Content"):
        check_same(python, rust_store, "set_import_drop_target", target)
        check_same(python, rust_store, "read_import_drop_target")


def test_starter_llm_onboard_pending(rust_store, python) -> None:
    from frontend.settings import PanelSettings

    def unseeded() -> None:
        settings = PanelSettings.load()
        settings.starter_llm_gateways_seeded = False
        settings.save()

    for walked in (False, True):
        settings = PanelSettings.load()
        settings.walkthrough_completed = walked
        settings.save()
        unseeded()
        theirs = plain(python.call("starter_llm_onboard_pending"))
        unseeded()
        assert plain(rust_store.call("starter_llm_onboard_pending")) == theirs, walked
        # Seeded now (or still fresh): the next answer matches too.
        check_same(python, rust_store, "starter_llm_onboard_pending")

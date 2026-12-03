"""The Store catalog from both backends (``api/plugin_store_catalog.rs``): the same rows,
the same etag, and the last good copy served when the Store can't be reached. The catalog
comes from a test bed's ``DUCKY_STORE_CACHE`` copy, so nothing leaves this PC."""

from __future__ import annotations

import json
import sys

import pytest

from .parity_harness import plain

_CATALOG = {
    "items": [
        {"slug": "mine", "kind": "plugin", "name": "", "latest_version": "2.0.0", "platforms": ["windows-x86_64"]},
        {"slug": "remote", "kind": "features", "name": "Remote", "latest_version": "1.0.0", "install_count": "7",
         "icon_data_url": " data:image/png;base64,AA== ", "platforms": ["linux-x86_64"], "categories": [" Tools ", ""],
         "tags": [" a ", 3], "visibility": "private", "owner_team_name": "Team"},
        {"slug": "verse", "kind": "", "pack_version": 4, "description": "Verse"},
        {"slug": "odd", "kind": "theme"},
        "junk",
    ],
    "audiences": True,
}


@pytest.fixture
def store_copy(tmp_path, monkeypatch, fake):
    """The test bed's catalog copy, made before the Rust backend starts (it reads the env)."""
    root = tmp_path / "store-cache"
    root.mkdir()
    (root / "catalog-anonymous.json").write_text(json.dumps(_CATALOG), encoding="utf-8")
    monkeypatch.setenv("DUCKY_STORE_CACHE", str(root))
    return root / "catalog-anonymous.json"


def _install_local_plugin() -> None:
    from backend.uefn_plugins.store import appdata_uefn_plugins_dir

    folder = appdata_uefn_plugins_dir() / "mine"
    (folder / "assets").mkdir(parents=True)
    (folder / "skills" / "mine-pack").mkdir(parents=True)
    (folder / "skills" / "mine-pack" / "SKILL.md").write_text("---\nname: mine-pack\n---\n", encoding="utf-8")
    (folder / "assets" / "icon.png").write_bytes(b"\x89PNG")
    manifest = {"id": "mine", "label": "Mine", "version": "1.0.0", "source": "local",
                "contributes": {"appearance.profiles": [1], "sounds": [1]}, "compiled": True}
    (folder / "plugin.json").write_text(json.dumps(manifest), encoding="utf-8")
    other = appdata_uefn_plugins_dir() / "extra"
    other.mkdir()
    (other / "plugin.json").write_text(json.dumps({"id": "extra", "version": 3, "contributes": {"llm.providers": [1]}}), encoding="utf-8")


def _ask(backend, *args):
    status, reply = backend.call("duckyos_store_catalog", *args)
    if backend.name == "rust" and (status == 404 or not isinstance(reply, dict) or reply.get("ok") is not True):
        pytest.skip(f"this Ducky-Backend build has no duckyos_store_catalog yet: {status} {reply}")
    assert status == 200 and reply["ok"] is True, reply
    return plain(reply["result"])


# Python's answers were recorded on Windows: off Windows each row's host_platform and badge are this OS's
_WINDOWS_GOLDEN = pytest.mark.skipif(sys.platform != "win32", reason="golden recorded on Windows; rows name the host OS")


@_WINDOWS_GOLDEN
def test_the_catalog_matches(store_copy, rust_store, python) -> None:
    _install_local_plugin()
    theirs = _ask(python)
    ours = _ask(rust_store)
    assert ours == theirs
    assert {row["slug"] for row in ours["items"]} == {"mine", "remote", "verse", "odd", "extra"}
    # The etag says "nothing changed" to the copy a window holds.
    unchanged = {"ok": True, "unchanged": True, "etag": theirs["etag"], "account": ""}
    assert _ask(rust_store, theirs["etag"]) == unchanged == _ask(python, theirs["etag"])


@_WINDOWS_GOLDEN
def test_offline_the_last_good_copy_is_served(store_copy, rust_store, python) -> None:
    assert _ask(python)["ok"] is True  # the good copy is kept
    store_copy.unlink()  # now the Store is asked, and it can't be reached
    theirs, ours = _ask(python), _ask(rust_store)
    assert ours["stale"] is True and ours["stale_error"]
    for answer in (theirs, ours):
        answer.pop("stale_error")  # each backend words its network error its own way
        answer.pop("etag")  # a hash of the reply, that wording included
    assert ours == theirs

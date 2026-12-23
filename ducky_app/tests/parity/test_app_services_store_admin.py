"""App services' Database tab (``app_services/store_admin.rs``) against
``frontend/store_admin.py``: the overview, the masked table preview and the actions."""

from __future__ import annotations

import re
from pathlib import Path

import pytest

from .parity_harness import check_same

# Sizes move between the two reads; each backend links its own SQLite.
_MOVING = ("sqlite_version", "size_bytes", "wal_bytes")


def _unstarted(rust_store) -> None:
    """Rust's first open of the store runs the checks and stamps them in meta (the full one,
    and the quick one a start within a day then skips), as a Python start does; the Python
    store under test never started. Its first read also imports older files and marks each
    import in meta, which both then see."""
    from backend.store import db

    rust_store.call("store_overview")  # Rust's first open and first read happen now
    conn = db.connect()
    with db.write_txn(conn):
        conn.execute("DELETE FROM meta WHERE key IN (?, 'last_integrity')", (db.FULL_CHECK_KEY,))


def _seed_settings() -> None:
    from frontend.settings import PanelSettings

    settings = PanelSettings.load()
    settings.default_model = "x" * 450
    settings.save()


def test_overview_is_the_same(rust_store, python, tmp_path):
    from backend.store import db

    legacy = db.app_root() / "legacy" / "chats"
    legacy.mkdir(parents=True, exist_ok=True)
    (legacy / "a.json").write_text("{}", encoding="utf-8")
    _unstarted(rust_store)
    check_same(python, rust_store, "store_overview", ignore=_MOVING)


@pytest.mark.parametrize("args", [
    ("settings",), ("settings", 2, 1), ("settings", 0, -5), ("settings", 9999), ("meta",), ("secrets",),
    ("plugin_kv",), ("nope",), ("",),
])
def test_table_preview_is_the_same(rust_store, python, args):
    _seed_settings()
    _unstarted(rust_store)
    check_same(python, rust_store, "store_table_preview", *args)


@pytest.mark.parametrize("args", [
    ("nope",), ("check",), ("clear_table", "messages"), ("clear_table", "watch_index"), ("clear_table", "nope"),
    ("delete_snapshot", "nope.db"), ("delete_snapshot", "../ducky.db"), ("restore", "nope.db"), ("cancel_restore",),
    ("sweep_blobs",), ("optimize",), ("export_table", "nope"),
])
def test_actions_answer_the_same(rust_store, python, args):
    check_same(python, rust_store, "store_action", *args)


def test_retire_legacy_is_the_same(rust_store, python):
    from backend.store import db

    check_same(python, rust_store, "store_action", "retire_legacy")
    for backend in (python, rust_store):
        legacy = db.app_root() / "legacy" / "memory"
        legacy.mkdir(parents=True, exist_ok=True)
        (legacy / "n.md").write_text("note", encoding="utf-8")
        status, reply = backend.call("store_action", "retire_legacy")
        assert reply["result"] == {"ok": True, "removed": 1, "bytes": 4}, backend
        assert not (db.app_root() / "legacy").exists()


def test_export_writes_the_same_lines(rust_store, python):
    _seed_settings()
    _, theirs = python.call("store_action", "export_table", "settings")
    _, ours = rust_store.call("store_action", "export_table", "settings")
    first, second = theirs["result"], ours["result"]
    assert first["ok"] and second["ok"] and first["rows"] == second["rows"]
    # each row's "updated" clock is when _seed_settings ran: not part of the comparison
    read = lambda answer: re.sub(r'"updated": [\d.]+', '"updated": 0', Path(answer["path"]).read_text(encoding="utf-8"))  # noqa: E731
    assert read(second) == python.after("store_action", lambda: read(first))


def test_snapshot_then_restore_then_cancel(rust_store):
    from backend.store import db

    _, made = rust_store.call("store_action", "snapshot")
    name = made["result"]["snapshot"]
    assert made["result"]["ok"] and (db.snapshot_dir() / name).is_file()
    _, staged = rust_store.call("store_action", "restore", name)
    assert staged["result"] == {"ok": True, "staged": name, "restart_required": True}
    assert (db.app_root() / "ducky.db.restore-pending").is_file()
    _, cancelled = rust_store.call("store_action", "cancel_restore")
    assert cancelled["result"] == {"ok": True} and not (db.app_root() / "ducky.db.restore-pending").exists()
    _, gone = rust_store.call("store_action", "delete_snapshot", name)
    assert gone["result"] == {"ok": True} and not (db.snapshot_dir() / name).exists()

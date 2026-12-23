"""For tests: this test's ducky.db as an older app left it."""

from __future__ import annotations

import sqlite3
from pathlib import Path

from backend.store import db


def open_at_schema(monkeypatch, version: int) -> sqlite3.Connection:
    """A fresh ducky.db migrated up to ``version`` only. A thread an earlier test left running may
    have opened the file before this one did, at today's schema: that file is thrown away."""
    files = [(n, p) for n, p in db.migration_files() if n <= version]
    monkeypatch.setattr(db, "migration_files", lambda: files)
    db.reset_for_tests()
    for part in ("", "-wal", "-shm"):
        Path(f"{db.db_path()}{part}").unlink(missing_ok=True)
    conn = db.connect()
    assert db.user_version(conn) == version
    return conn

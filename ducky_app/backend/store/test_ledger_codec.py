"""Blobs are stored zlib-compressed (plain rows still read), and a big field repeated in
every run entry is one blob behind a ``{"$blob": hash}`` stub."""

from __future__ import annotations

import pytest

from backend.store import db
from backend.store.repos import ledger as ledger_repo


@pytest.fixture(autouse=True)
def _db_backend(monkeypatch) -> None:
    monkeypatch.setenv("DUCKY_STORE_BACKEND", "db")


def test_ledger_blob_codec_reads_plain_and_zlib() -> None:
    conn = db.connect()
    with db.write_txn(conn):
        conn.execute("INSERT INTO blobs(hash, text, size, created) VALUES ('old', 'plain text', 10, 0)")
    assert ledger_repo.blob_get("old") == "plain text"
    text = "zipped " * 1000
    digest = ledger_repo.blob_put(text)
    assert ledger_repo.blob_get(digest) == text
    stored, codec, size = conn.execute("SELECT text, codec, size FROM blobs WHERE hash=?", (digest,)).fetchone()
    assert codec == ledger_repo.CODEC_ZLIB and isinstance(stored, bytes) and size == len(stored) < 1000


def test_ledger_repeated_big_field_is_one_blob_and_survives_the_sweep() -> None:
    script = "print('hi')\n" * 20_000
    entries = [
        {"seq": s, "path": f"uefn://epic/execute_tool_script/x-{s}", "outcome": "ok", "editor": {"params": {"script": script}}}
        for s in range(1, 6)
    ]
    ledger_repo.run_put("isle", {"run_id": "r", "status": "done", "started": 1.0, "entries": entries})
    conn = db.connect()
    assert conn.execute("SELECT count(*) FROM blobs").fetchone()[0] == 1
    assert conn.execute("SELECT max(length(doc)) FROM run_entries").fetchone()[0] < 1024
    ledger_repo.sweep_blobs()
    run = ledger_repo.run_get("isle", "r")
    assert [e["editor"]["params"]["script"] for e in run["entries"]] == [script] * 5
    ledger_repo.run_delete("isle", "r")
    ledger_repo.sweep_blobs()
    assert conn.execute("SELECT count(*) FROM blobs").fetchone()[0] == 0

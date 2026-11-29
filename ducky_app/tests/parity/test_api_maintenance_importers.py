"""Boot importers: the Python side gives the reports and file moves the Rust unit tests
in `store/importers.rs` assert (importers run at boot, with no panel method to call
across, so both sides check one fixed expectation).

Temp folders only; nothing touches this PC's app data or islands.
"""

from __future__ import annotations

import os

from backend.store.importers import boot, phase6
from backend.store.importers.phase4 import _jsonl_rows

NL = "\r\n" if os.name == "nt" else "\n"


def test_caches_park_or_go_and_logs_read_as_rows(tmp_path):
    (tmp_path / "perf" / "empty").mkdir(parents=True)
    assert phase6.retire_perf_files(tmp_path) == {"moved": False, "removed_empty": True}
    assert not (tmp_path / "perf").exists()
    assert phase6.retire_json_backups(tmp_path) == {"moved": False}
    (tmp_path / "backups" / "a").mkdir(parents=True)
    (tmp_path / "backups" / "a" / "x.json").write_text("{}")
    assert phase6.retire_json_backups(tmp_path) == {"moved": True}
    assert (tmp_path / "legacy" / "backups" / "backups" / "a" / "x.json").is_file()
    log = tmp_path / "ui_crashes.jsonl"
    log.write_text('{"ts": 1, "error": "x"}\n\nnot json\n[1]\n  {"a": 2}  \n', encoding="utf-8")
    assert _jsonl_rows(log) == [{"ts": 1, "error": "x"}, {"a": 2}]


def test_content_dot_ducky_moves_out_and_is_ignored(tmp_path):
    island = tmp_path
    (island / "Content" / ".ducky" / "plans").mkdir(parents=True)
    (island / ".ducky" / "plans").mkdir(parents=True)
    (island / "Content" / ".ducky" / "plans" / "a.md").write_text("a")
    (island / "Content" / ".ducky" / "plans" / "b.md").write_text("b")
    (island / ".ducky" / "plans" / "a.md").write_text("kept")
    (island / ".urcignore").write_bytes(b"Saved/")
    (island / ".loreignore").write_bytes(b"**/.ducky\n")
    assert boot.lift_content_dot_ducky(str(island / "Content")) == 2
    assert (island / ".ducky" / "plans" / "a.md").read_text() == "kept"
    assert (island / ".ducky" / "from-content" / "plans" / "a.md").read_text() == "a"
    assert (island / ".ducky" / "plans" / "b.md").is_file() and not (island / "Content" / ".ducky").exists()
    want = f"Saved/{NL}{NL}# UEFN Ducky: per-person notes, never submitted{NL}.ducky{NL}"
    assert (island / ".urcignore").read_bytes() == want.encode()
    assert (island / ".loreignore").read_bytes() == b"**/.ducky\n"
    assert boot.ignore_dot_ducky(str(island)) is False

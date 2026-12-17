"""The listener's source stamp sees a redeploy that keeps mtimes, and matches its twins."""

from __future__ import annotations

import importlib.util
import os
from pathlib import Path

_HERE = Path(__file__).resolve().parent


def _load(path: Path, name: str):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


stamp = _load(_HERE / "source_stamp.py", "listener_source_stamp_test")
VECTOR = (["sub/b.py\t5\t2000", "a.py\t3\t1000"], "2:b099abbdb6f6c537")  # bridge/deploy.rs asserts it too


def test_the_shared_vector():
    rows, want = VECTOR
    assert stamp.stamp_from_rows(rows) == want


def test_paths_are_relative_and_forward_slashed(tmp_path):
    pkg = tmp_path / "listener"
    (pkg / "sub").mkdir(parents=True)
    (pkg / "sub" / "__pycache__").mkdir()
    (pkg / "a.py").write_text("x", encoding="utf-8")
    (pkg / "sub" / "b.py").write_text("yy", encoding="utf-8")
    (pkg / "sub" / "__pycache__" / "c.py").write_text("skipped", encoding="utf-8")
    ms = lambda p: p.stat().st_mtime_ns // 1_000_000  # noqa: E731
    rows = [f"a.py\t1\t{ms(pkg / 'a.py')}", f"sub/b.py\t2\t{ms(pkg / 'sub' / 'b.py')}"]
    assert stamp.compute_stamp(pkg) == stamp.stamp_from_rows(rows)


def test_a_redeploy_that_keeps_mtimes_still_changes_the_stamp(tmp_path):
    f = tmp_path / "a.py"
    f.write_text("x = 1\n", encoding="utf-8")
    os.utime(f, (1_700_000_000, 1_700_000_000))
    before = stamp.compute_stamp(tmp_path)
    f.write_text("x = 10\n", encoding="utf-8")
    os.utime(f, (1_700_000_000, 1_700_000_000))
    assert stamp.compute_stamp(tmp_path) != before

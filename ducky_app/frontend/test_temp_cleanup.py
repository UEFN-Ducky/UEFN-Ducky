"""Deleting folders is destructive if the judgement is wrong, so these tests pin both halves:
what gets reclaimed, and everything that must be left alone."""

from __future__ import annotations

import os
import time
from pathlib import Path

import pytest

from frontend import temp_cleanup


def _scratch(root: Path, name: str, *, age_s: float = 7200 + 60, mb: int = 1) -> Path:
    d = root / name
    (d / "Default").mkdir(parents=True)
    (d / "Default" / "blob").write_bytes(b"x" * (mb * 1024))
    old = time.time() - age_s
    os.utime(d, (old, old))
    return d


def test_sweeps_only_the_named_prefix(tmp_path: Path) -> None:
    mine = _scratch(tmp_path, "ducky-e2e-viewer-aaa")
    other = _scratch(tmp_path, "ducky-tests-appdata-bbb")
    unrelated = _scratch(tmp_path, "someone-elses-work")
    removed, _ = temp_cleanup.sweep_stale_temp_dirs("ducky-e2e-viewer-", temp_dir=tmp_path, budget_s=5)
    assert removed == 1
    assert not mine.exists()
    assert other.exists() and unrelated.exists(), "other prefixes must be untouched"


def test_recent_scratch_is_left_for_a_run_that_may_still_be_using_it(tmp_path: Path) -> None:
    fresh = _scratch(tmp_path, "ducky-e2e-viewer-live", age_s=10)
    removed, _ = temp_cleanup.sweep_stale_temp_dirs("ducky-e2e-viewer-", temp_dir=tmp_path, budget_s=5)
    assert removed == 0
    assert fresh.exists()


def test_scratch_sweep_reports_bytes_and_honours_the_kill_switch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _scratch(tmp_path, "ducky-e2e-viewer-ccc", mb=4)
    monkeypatch.setenv(temp_cleanup.DISABLE_ENV, "1")
    assert temp_cleanup.sweep_stale_temp_dirs("ducky-e2e-viewer-", temp_dir=tmp_path, budget_s=5) == (0, 0)
    monkeypatch.delenv(temp_cleanup.DISABLE_ENV)
    removed, freed = temp_cleanup.sweep_stale_temp_dirs("ducky-e2e-viewer-", temp_dir=tmp_path, budget_s=5)
    assert removed == 1 and freed >= 4 * 1024


def test_scratch_sweep_needs_a_prefix(tmp_path: Path) -> None:
    keep = _scratch(tmp_path, "ducky-e2e-viewer-ddd")
    assert temp_cleanup.sweep_stale_temp_dirs("", temp_dir=tmp_path, budget_s=5) == (0, 0)
    assert keep.exists(), "an empty prefix must never mean 'everything'"


def test_remove_tree_with_retry_gets_there_eventually(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    d = _scratch(tmp_path, "ducky-e2e-viewer-retry", age_s=1)
    calls = {"n": 0}
    real_rmtree = temp_cleanup.shutil.rmtree

    def flaky(path, **kwargs):  # noqa: ANN001
        calls["n"] += 1
        if calls["n"] < 3:
            return  # the browser still holds a handle
        real_rmtree(path, **kwargs)

    monkeypatch.setattr(temp_cleanup.shutil, "rmtree", flaky)
    monkeypatch.setattr(temp_cleanup.time, "sleep", lambda _s: None)
    assert temp_cleanup.remove_tree_with_retry(d, attempts=5) is True
    assert calls["n"] == 3
    assert not d.exists()


def test_remove_tree_with_retry_gives_up_without_raising(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    d = _scratch(tmp_path, "ducky-e2e-viewer-stuck", age_s=1)
    monkeypatch.setattr(temp_cleanup.shutil, "rmtree", lambda *a, **k: None)
    monkeypatch.setattr(temp_cleanup.time, "sleep", lambda _s: None)
    assert temp_cleanup.remove_tree_with_retry(d, attempts=3) is False
    assert d.exists()


def test_remove_tree_with_retry_on_a_missing_path(tmp_path: Path) -> None:
    assert temp_cleanup.remove_tree_with_retry(tmp_path / "never-existed") is True

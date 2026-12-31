"""The release's pytest shares: together they are the whole suite, and no test runs twice."""
from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def _load():
    spec = importlib.util.spec_from_file_location("pytest_shard_test", ROOT / "release" / "pytest_shard.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_the_repos_test_files_split_about_evenly() -> None:
    files = [p.relative_to(ROOT).as_posix() for top in ("ducky_app", "tests", "release") for p in (ROOT / top).rglob("test_*.py")
             if "node_modules" not in p.parts]
    shards = [_load().shard_of(f, 2) for f in files]
    assert len(files) > 1000 and set(shards) == {1, 2}
    assert abs(shards.count(1) - shards.count(2)) < len(files) * 0.1


def test_two_shares_are_the_whole_suite_and_share_nothing(tmp_path) -> None:
    """The real plugin in a real pytest, on a small suite with a conftest and a subfolder."""
    (tmp_path / "pytest.ini").write_text("[pytest]\n", encoding="utf-8")
    (tmp_path / "conftest.py").write_text("", encoding="utf-8")
    (tmp_path / "sub").mkdir()
    for i in range(12):
        (tmp_path / ("sub" if i % 2 else ".") / f"test_{i}.py").write_text("def test_a(): pass\ndef test_b(): pass\n", encoding="utf-8")

    def collected(shard: str) -> set[str]:
        env = {**os.environ, "DUCKY_TEST_SHARD": shard, "PYTHONPATH": str(ROOT)}
        plugin = ["-p", "release.pytest_shard"] if shard else []
        done = subprocess.run([sys.executable, "-m", "pytest", "--collect-only", "-q", "-p", "no:cacheprovider", *plugin],
                              cwd=tmp_path, env=env, capture_output=True, text=True)
        assert done.returncode == 0, done.stdout + done.stderr
        return {line for line in done.stdout.splitlines() if "::" in line}

    whole, one, two = collected(""), collected("1/2"), collected("2/2")
    assert len(whole) == 24 and one and two
    assert one | two == whole and not one & two

"""A test run without Ducky-Backend stops at the first test that needs it (ducky_app/conftest.py)."""
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

# What backend.store.db raises, provoked for real: a new ducky.db and no backend to make it.
OPEN = """
import sqlite3, sys, time
from pathlib import Path
import pytest
sys.path.insert(0, {app!r})
from backend.store import db

def migrate(monkeypatch):
    monkeypatch.setattr(db, "_source_migrator", lambda: None)  # a cargo build of this checkout doesn't count
    monkeypatch.setattr(db, "_rust_migrate", lambda conn, command, head: head)
    db.migrate(sqlite3.connect(":memory:"))

def ran(name):
    Path(__file__).with_name(name).touch()
"""


def run(folder: Path, tests: str, *args: str, backend: str = "") -> subprocess.CompletedProcess:
    here = Path(__file__).parent
    shutil.copy(here / "conftest.py", folder / "conftest.py")
    (folder / "pytest.ini").write_text("[pytest]\n", encoding="utf-8")
    (folder / "test_it.py").write_text(OPEN.format(app=str(here)) + tests, encoding="utf-8")
    env = {k: v for k, v in os.environ.items() if not k.startswith(("PYTEST_", "DUCKY_BACKEND_EXE"))}
    return subprocess.run([sys.executable, "-m", "pytest", "-p", "no:cacheprovider", *args, str(folder)], cwd=folder,
                          env={**env, "DUCKY_BACKEND_EXE": backend}, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=120)


NEEDS = """
def test_first(monkeypatch):
    try:
        migrate(monkeypatch)
    except Exception as exc:
        raise ValueError("access refused") from exc

def test_second():
    ran("second")
"""


def test_the_run_ends_there_with_one_sentence(tmp_path):
    done = run(tmp_path, NEEDS)
    assert done.returncode == 1, done.stdout
    assert done.stdout.count("Stopped: these tests need Ducky-Backend") == 1 and "Set DUCKY_BACKEND_EXE" in done.stdout
    assert not (tmp_path / "second").exists()


def test_a_fixture_that_needs_it_ends_the_run_too(tmp_path):
    done = run(tmp_path, """
@pytest.fixture
def store(monkeypatch):
    migrate(monkeypatch)

def test_first(store): pass
def test_second(): ran("second")
""")
    assert "Stopped: these tests need Ducky-Backend" in done.stdout and not (tmp_path / "second").exists()


def test_with_a_backend_set_nothing_changes(tmp_path):
    done = run(tmp_path, NEEDS, backend=sys.executable)
    assert done.returncode == 0 and "2 passed" in done.stdout, done.stdout


def test_other_failures_and_a_provoked_error_let_the_run_go_on(tmp_path):
    done = run(tmp_path, """
def test_provoked(monkeypatch):
    with pytest.raises(db.StoreError, match="only Ducky-Backend upgrades it"):
        migrate(monkeypatch)

def test_red():
    with pytest.raises(ValueError, match="only Ducky-Backend upgrades it"):
        raise ValueError("another error")

def test_last(): ran("last")
""")
    assert "Stopped:" not in done.stdout and "1 failed, 2 passed" in done.stdout, done.stdout
    assert (tmp_path / "last").exists()


def test_the_workers_of_a_parallel_run_end_too(tmp_path):
    pytest.importorskip("xdist")
    done = run(tmp_path, """
def test_first(monkeypatch):
    migrate(monkeypatch)

@pytest.mark.parametrize("n", range(40))
def test_later(n):
    time.sleep(1)
    ran(f"later{n}")
""", "-n", "2")
    assert done.returncode == 1 and "Stopped: these tests need Ducky-Backend" in done.stdout, done.stdout
    assert len(list(tmp_path.glob("later*"))) < 20  # 40 seconds of tests were left

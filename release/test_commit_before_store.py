"""The release commit still reaches main when someone pushed to main while the release built."""

from __future__ import annotations

import importlib.util
import shutil
import subprocess
from pathlib import Path

import pytest

RELEASE = Path(__file__).resolve().parent
pytestmark = pytest.mark.skipif(not shutil.which("git"), reason="needs git")


def _load():
    spec = importlib.util.spec_from_file_location("commit_before_store_test", RELEASE / "commit_before_store.py")
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


def _git(cwd: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
        cwd=cwd, check=True, capture_output=True, text=True,
    ).stdout.strip()


def _setup(tmp_path: Path) -> tuple[Path, Path, Path]:
    origin = tmp_path / "origin.git"
    _git(tmp_path, "init", "-q", "--bare", "-b", "main", str(origin))
    dev = tmp_path / "dev"
    _git(tmp_path, "clone", "-q", str(origin), str(dev))
    (dev / "app.txt").write_text("v1\n")
    _git(dev, "add", "app.txt")
    _git(dev, "commit", "-q", "-m", "first")
    _git(dev, "push", "-q", "origin", "HEAD:main")
    rel = tmp_path / "rel"
    _git(tmp_path, "clone", "-q", str(origin), str(rel))
    _git(rel, "checkout", "-q", "--detach")
    _git(rel, "config", "user.name", "t")
    _git(rel, "config", "user.email", "t@example.invalid")
    return origin, dev, rel


def test_a_push_to_main_during_the_build_is_rebased_onto(tmp_path: Path) -> None:
    origin, dev, rel = _setup(tmp_path)
    (rel / "version.txt").write_text("1.2.470\n")  # the build's version bump
    (dev / "fix.txt").write_text("fix\n")  # a fix pushed while the release built
    _git(dev, "add", "fix.txt")
    _git(dev, "commit", "-q", "-m", "fix during build")
    _git(dev, "push", "-q", "origin", "HEAD:main")

    _load().commit_and_push_before_publish(rel, "Release desktop 1.2.470.")

    log = _git(origin, "log", "--format=%s", "main")
    assert log.splitlines() == ["Release desktop 1.2.470.", "fix during build", "first"]


def test_a_conflicting_change_on_main_still_stops_the_release(tmp_path: Path) -> None:
    origin, dev, rel = _setup(tmp_path)
    (rel / "app.txt").write_text("release\n")
    (dev / "app.txt").write_text("other\n")
    _git(dev, "commit", "-q", "-am", "conflict")
    _git(dev, "push", "-q", "origin", "HEAD:main")

    with pytest.raises(SystemExit, match="does not rebase"):
        _load().commit_and_push_before_publish(rel, "Release desktop 1.2.470.")
    assert _git(origin, "log", "-1", "--format=%s", "main") == "conflict"
    assert not (rel / ".git" / "rebase-merge").exists()


def _bump(rel: Path, version: str) -> None:
    init = rel / "ducky_app" / "frontend" / "__init__.py"
    init.parent.mkdir(parents=True, exist_ok=True)
    init.write_text(f'__version__ = "{version}"\n')


def test_the_pushed_release_commit_is_tagged_and_the_tag_pushed(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.delenv("DUCKY_RELEASE_PLATFORM", raising=False)
    origin, dev, rel = _setup(tmp_path)
    _bump(rel, "1.2.553")
    (dev / "fix.txt").write_text("fix\n")  # main moves: the tag must name the rebased commit
    _git(dev, "add", "fix.txt")
    _git(dev, "commit", "-q", "-m", "fix during build")
    _git(dev, "push", "-q", "origin", "HEAD:main")

    _load().commit_and_push_before_publish(rel, "Release desktop 1.2.553.")

    assert _git(origin, "rev-parse", "v1.2.553-windows^{commit}") == _git(origin, "rev-parse", "main")


def test_a_tag_error_is_printed_and_the_release_still_ends_well(tmp_path: Path, monkeypatch, capsys) -> None:
    monkeypatch.delenv("DUCKY_RELEASE_PLATFORM", raising=False)
    origin, dev, rel = _setup(tmp_path)
    _git(dev, "tag", "v1.2.553-windows")  # origin already has this tag on another commit
    _git(dev, "push", "-q", "origin", "refs/tags/v1.2.553-windows")
    _git(rel, "fetch", "-q", "origin", "--tags")
    old = _git(origin, "rev-parse", "v1.2.553-windows^{commit}")
    _bump(rel, "1.2.553")

    _load().commit_and_push_before_publish(rel, "Release desktop 1.2.553.")  # no raise

    assert _git(origin, "log", "-1", "--format=%s", "main") == "Release desktop 1.2.553."
    assert _git(origin, "rev-parse", "v1.2.553-windows^{commit}") == old
    out = capsys.readouterr().out
    assert "release tag v1.2.553-windows not moved" in out
    assert "the release itself is fine" in out


def test_a_rejected_tag_push_is_printed_and_never_raises(tmp_path: Path, capsys) -> None:
    origin, dev, rel = _setup(tmp_path)
    _git(dev, "tag", "v1.2.553-windows")
    _git(dev, "push", "-q", "origin", "refs/tags/v1.2.553-windows")  # rel has not fetched it

    _bump(rel, "1.2.553")
    _git(rel, "add", "-A")
    _git(rel, "commit", "-q", "-m", "Release desktop 1.2.553.")
    assert _load().tag_release(rel, "v1.2.553-windows") is False
    assert "made here but not pushed" in capsys.readouterr().out


def test_no_tag_without_an_app_version_or_when_turned_off(tmp_path: Path) -> None:
    origin, _dev, rel = _setup(tmp_path)
    (rel / "plugin.txt").write_text("plugin\n")  # a plugin clone: no ducky_app version
    _load().commit_and_push_before_publish(rel, "Release plugin 1.0.0.")
    _bump(rel, "1.2.553")
    _load().commit_and_push_before_publish(rel, "Release desktop 1.2.553.", tag="")
    assert _git(origin, "tag") == ""


def test_the_tag_name_follows_the_platform(tmp_path: Path, monkeypatch) -> None:
    mod = _load()
    assert mod.release_tag(tmp_path) == ""
    _bump(tmp_path, "1.2.553")
    monkeypatch.delenv("DUCKY_RELEASE_PLATFORM", raising=False)
    assert mod.release_tag(tmp_path) == "v1.2.553-windows"
    assert mod.release_tag(tmp_path, "linux") == "v1.2.553-linux"
    monkeypatch.setenv("DUCKY_RELEASE_PLATFORM", "macos")
    assert mod.release_tag(tmp_path) == "v1.2.553-macos"


def test_an_older_release_is_tagged_at_the_commit_that_was_built(tmp_path: Path) -> None:
    origin, _dev, rel = _setup(tmp_path)
    built = _git(rel, "rev-parse", "HEAD")
    (rel / "later.txt").write_text("later\n")
    _git(rel, "add", "later.txt")
    _git(rel, "commit", "-q", "-m", "later")
    assert _load().tag_release(rel, "v1.2.549-windows", built) is True
    assert _git(origin, "rev-parse", "v1.2.549-windows^{commit}") == built
    assert _load().tag_release(rel, "v1.2.549-windows", built) is True  # running it again is fine

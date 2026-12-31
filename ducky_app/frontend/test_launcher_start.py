"""A plain start opens the window: this program finds ``Ducky-Launcher`` beside it.

1.2.534 to 1.2.556 looked for ``Ducky-Launcher.exe`` on Linux too, so the menu entry and
``uefn-ducky`` ended at once and no window came, from every package."""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

import pytest

from frontend import launcher
from frontend.frozen_process import LAUNCHER_EXE


@pytest.fixture
def folder(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    monkeypatch.setattr(launcher, "app_dir", lambda exe=None: tmp_path)
    monkeypatch.setattr(sys, "argv", ["uefn-ducky", "uefn-ducky://store/x"])
    return tmp_path


def test_off_windows_it_becomes_the_launcher(folder: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    (folder / LAUNCHER_EXE).write_bytes(b"x")
    ran: list[tuple[str, list[str], dict[str, str]]] = []

    def execve(path: str, argv: list[str], env: dict[str, str]) -> None:
        ran.append((path, argv, env))
        raise SystemExit(0)  # the real one never comes back

    monkeypatch.setattr(sys, "platform", "linux")
    monkeypatch.setattr(os, "execve", execve)
    monkeypatch.setattr(subprocess, "Popen", lambda *a, **k: pytest.fail("an AppImage would unmount under it"))
    monkeypatch.setenv("LD_LIBRARY_PATH", "/tmp/.mount_x/usr/bin/_internal")
    monkeypatch.setenv("LD_LIBRARY_PATH_ORIG", "/opt/mine")
    with pytest.raises(SystemExit):
        launcher._start_launcher()
    path, argv, env = ran[0]
    assert path == str(folder / LAUNCHER_EXE) and argv == [path, "uefn-ducky://store/x"]
    assert env["LD_LIBRARY_PATH"] == "/opt/mine" and "LD_LIBRARY_PATH_ORIG" not in env


def test_the_bundles_libraries_are_not_the_launchers() -> None:
    assert launcher.system_library_env({"LD_LIBRARY_PATH": "/bundle", "HOME": "/h"}) == {"HOME": "/h"}


def test_on_windows_it_starts_the_launcher_and_ends(folder: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    (folder / LAUNCHER_EXE).write_bytes(b"MZ")
    started: list[list[str]] = []
    monkeypatch.setattr(sys, "platform", "win32")
    monkeypatch.setattr(subprocess, "Popen", lambda cmd, **_: started.append(cmd))
    assert launcher._start_launcher() == 0
    assert started == [[str(folder / LAUNCHER_EXE), "uefn-ducky://store/x"]]


def test_without_the_launcher_it_says_which_file_is_missing(folder: Path, capsys: pytest.CaptureFixture[str]) -> None:
    assert launcher._start_launcher() == 2
    assert f"{LAUNCHER_EXE} is missing beside it" in capsys.readouterr().err

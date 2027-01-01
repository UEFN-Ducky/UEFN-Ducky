"""Old stub -> new version, with and without Ducky-Launcher.exe.

The version switch works the same whether a version folder carries the native launcher
or not, and the old argv still parses. No EXE runs: starts are recorded.
"""

from __future__ import annotations

import sys
from pathlib import Path
from typing import Any

import pytest

from frontend import app_versions as av

OLD = "1.2.470"
NEW = "1.2.471"
STUB = "1.2.469"  # the installed EXE that hands off


def _tree(version: str, *, with_launcher: bool) -> Path:
    folder = av.version_dir(version)
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "UEFN-Ducky.exe").write_bytes(b"MZ")
    (folder / "UEFN-Ducky-Bridge.exe").write_bytes(b"MZ")
    if with_launcher:
        (folder / av.NATIVE_LAUNCHER_EXE).write_bytes(b"MZ")
    (folder / av.READY_MARKER).write_text("{}", encoding="utf-8")
    return folder


@pytest.fixture(params=[False, True], ids=["no-launcher", "launcher"])
def trees(request, monkeypatch, tmp_path) -> dict[str, Any]:
    with_launcher = request.param
    install = tmp_path / "Programs" / "UEFN Ducky"
    install.mkdir(parents=True)
    (install / "UEFN-Ducky.exe").write_bytes(b"MZ")
    if with_launcher:
        (install / av.NATIVE_LAUNCHER_EXE).write_bytes(b"MZ")
    monkeypatch.setattr(sys, "frozen", True, raising=False)
    monkeypatch.delenv(av.NO_HOP_ENV, raising=False)
    monkeypatch.delenv(av.LAUNCHER_ENV, raising=False)
    # A Ducky started hidden passes this to every shell it opens: a test that wants it sets it.
    monkeypatch.delenv(av.START_HIDDEN_ENV, raising=False)
    monkeypatch.setattr(sys, "executable", str(install / "UEFN-Ducky.exe"))
    return {
        "launcher": with_launcher,
        "install": install,
        OLD: _tree(OLD, with_launcher=with_launcher),
        NEW: _tree(NEW, with_launcher=with_launcher),
    }


class _Left(Exception):
    pass


@pytest.fixture
def starts(monkeypatch) -> list[tuple[Path, list[str]]]:
    """Record detached starts and make os._exit raise instead of leaving."""
    got: list[tuple[Path, list[str]]] = []
    monkeypatch.setattr(av, "start_detached", lambda exe, args, **k: got.append((exe, list(args))) or True)

    def _exit(code):
        raise _Left(code)

    monkeypatch.setattr(av.os, "_exit", _exit)
    return got


def _hand_off(argv: list[str], current: str = STUB, *, bridge: bool = False) -> None:
    sys.argv = ["UEFN-Ducky.exe", *argv]
    try:
        av.hand_off(current, bridge=bridge)
    except _Left:
        pass


def test_newest_usable_and_a_counted_start(trees) -> None:
    assert av.newest_usable(STUB) == (NEW, trees[NEW])
    assert av.newest_usable(OLD) == (NEW, trees[NEW])
    assert av.newest_usable(NEW) is None
    assert av.record_start(NEW) is True
    assert av.read_boot()[NEW]["starts"] == 1


@pytest.mark.parametrize(
    "argv",
    [[], ["--background"], ["uefn-ducky://store/x"], ["--after-update", "4242"], ["C:/proj/My Island.uefnproject"]],
)
def test_old_stub_hands_old_argv_to_the_new_version_unchanged(trees, starts, monkeypatch, argv) -> None:
    monkeypatch.setattr(sys, "argv", list(sys.argv))
    _hand_off(argv)
    assert av.version_dir(NEW) == av.stable_dir()
    assert starts == [(av.version_dir(NEW) / "UEFN-Ducky.exe", argv)]
    assert av.read_boot()[NEW]["starts"] == 1


def test_the_hand_off_never_starts_the_launcher(trees, starts, monkeypatch) -> None:
    monkeypatch.setattr(sys, "argv", list(sys.argv))
    # Even a process whose LAUNCHER_ENV names Ducky-Launcher.exe hands off to UEFN-Ducky.exe.
    monkeypatch.setenv(av.LAUNCHER_ENV, str(trees["install"] / av.NATIVE_LAUNCHER_EXE))
    _hand_off([])
    assert [exe.name for exe, _ in starts] == ["UEFN-Ducky.exe"]
    assert av.hand_off_env()[av.LAUNCHER_ENV] == str(trees["install"] / "UEFN-Ducky.exe")


def test_a_backend_hands_off_attached_so_the_launcher_keeps_its_pipes(trees, starts, monkeypatch) -> None:
    monkeypatch.setattr(sys, "argv", list(sys.argv))
    ran: list[tuple[Path, list[str]]] = []
    monkeypatch.setattr(av, "run_attached", lambda exe, args: ran.append((exe, list(args))) or 0)
    with pytest.raises(SystemExit) as exc:
        _hand_off([av.BACKEND_ARG, "--background"])
    assert exc.value.code == 0
    assert ran == [(av.version_dir(NEW) / "UEFN-Ducky.exe", [av.BACKEND_ARG, "--background"])]
    assert starts == []
    assert av.read_boot()[NEW]["starts"] == 1  # a backend start counts like a panel start


def test_bridges_hand_off_as_before(trees, monkeypatch) -> None:
    monkeypatch.setattr(sys, "argv", ["UEFN-Ducky-Bridge.exe", "bridge", "--port", "4200"])
    monkeypatch.setattr(sys, "executable", str(trees["install"] / "UEFN-Ducky-Bridge.exe"))
    ran: list[tuple[Path, list[str]]] = []
    monkeypatch.setattr(av, "run_attached", lambda exe, args: ran.append((exe, list(args))) or 3)
    with pytest.raises(SystemExit):
        av.hand_off(STUB, bridge=True)
    assert ran == [(trees[NEW] / "UEFN-Ducky-Bridge.exe", ["bridge", "--port", "4200"])]


@pytest.mark.parametrize("argv", [[], ["--background"], ["uefn-ducky://store/x"]])
def test_a_hidden_start_stays_hidden_through_the_hand_off(trees, starts, monkeypatch, argv) -> None:
    """launcher.py takes --background out of argv and sets START_HIDDEN_ENV before the
    hand-off: the newer version must get --background back (once), or a sign-in start
    opens a window."""
    monkeypatch.setattr(sys, "argv", list(sys.argv))
    monkeypatch.setenv(av.START_HIDDEN_ENV, "1")
    _hand_off(argv)
    want = argv if av.BACKGROUND_ARG in argv else [*argv, av.BACKGROUND_ARG]
    assert starts == [(av.version_dir(NEW) / "UEFN-Ducky.exe", want)]

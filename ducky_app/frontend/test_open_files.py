"""CLI open-paths + Open-with registration (no UI)."""

from __future__ import annotations

import sys
import types
from pathlib import Path

import pytest

from frontend.open_files import (
    cli_open_paths,
    enqueue_open_paths,
    register_windows_open_with,
    register_windows_url_protocol,
    take_pending_open_paths,
    try_handoff_to_running,
)


def test_handoff_defaults_are_short() -> None:
    """Stale panel.pid must not burn ~20s of connect timeouts on cold start."""
    import inspect

    sig = inspect.signature(try_handoff_to_running)
    assert sig.parameters["retries"].default <= 4
    assert float(sig.parameters["timeout_s"].default) <= 0.5
    assert float(sig.parameters["delay_s"].default) <= 0.25


def test_cli_open_paths_picks_existing_files(tmp_path: Path) -> None:
    f = tmp_path / "notes.verse"
    f.write_text("x", encoding="utf-8")
    missing = tmp_path / "gone.txt"
    folder = tmp_path / "dir"
    folder.mkdir()
    argv = ["UEFN-Ducky.exe", str(f), str(missing), str(folder), "--port", "9", "-x"]
    assert cli_open_paths(argv) == [str(f.resolve())]


def test_cli_open_paths_ignores_bridge() -> None:
    assert cli_open_paths(["exe", "bridge", "C:\\somewhere\\file.txt"]) == []


def test_pending_queue_dedupes(tmp_path: Path) -> None:
    a = str(tmp_path / "a.txt")
    take_pending_open_paths()  # clear
    enqueue_open_paths([a, a, ""])
    assert take_pending_open_paths() == [a]
    assert take_pending_open_paths() == []


class _Key:
    def __init__(self, path: str) -> None:
        self.path = path

    def __enter__(self) -> "_Key":
        return self

    def __exit__(self, *exc: object) -> None:
        return None


class _FakeWinreg(types.ModuleType):
    HKEY_CURRENT_USER = "HKCU"
    REG_SZ = 1

    def __init__(self) -> None:
        super().__init__("winreg")
        self.values: dict[tuple[str, str], str] = {}

    def CreateKeyEx(self, root, path, *args):  # noqa: N802 - winreg's names
        return _Key(path)

    def SetValueEx(self, key, name, _reserved, _kind, value):  # noqa: N802
        self.values[(key.path, name)] = value


APP_KEY = r"Software\Classes\Applications\UEFN-Ducky.exe"
PROTO_KEY = r"Software\Classes\uefn-ducky"


@pytest.fixture
def install(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    reg = _FakeWinreg()
    monkeypatch.setitem(sys.modules, "winreg", reg)
    monkeypatch.setattr(sys, "platform", "win32")
    stub = tmp_path / "UEFN-Ducky.exe"
    stub.write_bytes(b"MZ")
    return reg, stub.resolve(), stub.resolve().parent / "Ducky-Launcher.exe"


def _mode(monkeypatch: pytest.MonkeyPatch, mode: str) -> None:
    from frontend.settings import PanelSettings

    monkeypatch.setattr(PanelSettings, "load", classmethod(lambda cls, **_: PanelSettings(native_launcher=mode)))


def _register(reg: _FakeWinreg, stub: Path) -> tuple[str, str]:
    reg.values.clear()
    register_windows_open_with(stub)
    register_windows_url_protocol(stub)
    # Names never change: the ProgID is UEFN-Ducky.exe's, the protocol key is uefn-ducky.
    assert reg.values[(APP_KEY, "FriendlyAppName")] == "UEFN Ducky"
    assert (r"Software\Classes\*\OpenWithList\UEFN-Ducky.exe", "") in reg.values
    assert reg.values[(PROTO_KEY, "URL Protocol")] == ""
    assert reg.values[(rf"{APP_KEY}\DefaultIcon", "")] == str(stub)
    assert not any("Ducky-Launcher" in path for path, _ in reg.values)
    return reg.values[(rf"{APP_KEY}\shell\open\command", "")], reg.values[(rf"{PROTO_KEY}\shell\open\command", "")]


@pytest.mark.parametrize("mode", ["on", "auto", "off"])
def test_commands_start_the_launcher_whenever_present(install, monkeypatch, mode) -> None:
    """No setting turns the launcher off: Open with and uefn-ducky:// always get the fast window."""
    reg, stub, launcher = install
    launcher.write_bytes(b"MZ")
    _mode(monkeypatch, mode)
    assert _register(reg, stub) == (f'"{launcher}" "%1"', f'"{launcher}" "%1"')


def test_commands_stay_on_the_stub_only_without_a_launcher(install, monkeypatch) -> None:
    reg, stub, _launcher = install
    _mode(monkeypatch, "on")
    assert _register(reg, stub) == (f'"{stub}" "%1"', f'"{stub}" "%1"')


def test_self_heal_moves_old_commands_to_the_launcher(install, monkeypatch) -> None:
    reg, stub, launcher = install
    _mode(monkeypatch, "off")
    assert _register(reg, stub)[0] == f'"{stub}" "%1"'  # old install: no launcher yet
    launcher.write_bytes(b"MZ")  # an update ships it
    assert _register(reg, stub) == (f'"{launcher}" "%1"',) * 2
    launcher.unlink()
    assert _register(reg, stub) == (f'"{stub}" "%1"',) * 2


def test_only_the_installed_copy_registers_and_names_the_install(tmp_path: Path, monkeypatch) -> None:
    """Open with and uefn-ducky:// are the whole PC's: a copy outside the registered install
    writes nothing; the install's own copy (its host\\ Python too) names the install's EXE."""
    from frontend import app_versions, install_info

    reg = _FakeWinreg()
    monkeypatch.setitem(sys.modules, "winreg", reg)
    monkeypatch.setattr(sys, "platform", "win32")
    root = tmp_path / "Programs" / "UEFN Ducky"
    root.mkdir(parents=True)
    stub = root / "UEFN-Ducky.exe"
    stub.write_bytes(b"MZ")
    monkeypatch.setattr(install_info, "installed_location", lambda: str(root))
    monkeypatch.setattr(app_versions, "apart_from_the_install", lambda: False)
    for copy in (tmp_path / "sandboxes" / "c1" / "work" / "app-1.2.533" / "UEFN-Ducky.exe",
                 tmp_path / "repo" / "dist" / "UEFN-Ducky-1.2.544" / "host" / "UEFN-Ducky.exe"):
        monkeypatch.setattr(sys, "executable", str(copy))
        register_windows_open_with()
        register_windows_url_protocol()
        assert reg.values == {}, copy
    monkeypatch.setattr(sys, "executable", str(root / "host" / "UEFN-Ducky.exe"))
    register_windows_open_with()
    register_windows_url_protocol()
    want = f'"{stub.resolve()}" "%1"'
    assert reg.values[(rf"{APP_KEY}\shell\open\command", "")] == want
    assert reg.values[(rf"{PROTO_KEY}\shell\open\command", "")] == want


@pytest.fixture()
def handoff(monkeypatch):
    from frontend import open_files
    from frontend.ui_web import shutdown

    monkeypatch.setattr(shutdown, "_exit_started", False)
    monkeypatch.setitem(sys.modules, "webview", types.SimpleNamespace(windows=[]))
    monkeypatch.delenv("UEFN_DUCKY_NATIVE_CHILD", raising=False)
    return open_files, shutdown


def test_launcher_hosted_backend_takes_the_handoff_without_a_pywebview_window(handoff, monkeypatch):
    open_files, shutdown = handoff
    monkeypatch.setenv("UEFN_DUCKY_NATIVE_CHILD", "1")
    assert open_files.panel_can_take_handoff() is True
    monkeypatch.setattr(shutdown, "_exit_started", True)  # closing: the fast close stays fast
    assert open_files.panel_can_take_handoff() is False


def test_python_window_still_needs_a_window(handoff, monkeypatch):
    open_files, shutdown = handoff
    assert open_files.panel_can_take_handoff() is False
    monkeypatch.setitem(sys.modules, "webview", types.SimpleNamespace(windows=[object()]))
    assert open_files.panel_can_take_handoff() is True
    monkeypatch.setattr(shutdown, "_exit_started", True)
    assert open_files.panel_can_take_handoff() is False

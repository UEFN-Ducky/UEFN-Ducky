"""An update that ships Ducky-Launcher.exe keeps every entry point.

Every launch starts the launcher: the ``native_launcher`` setting is no longer read.

Pins what every older version and every Windows entry point relies on: the EXE names, the
Run key, Open with and ``uefn-ducky://`` (names unchanged; the command starts the launcher
when it is present and the setting isn't off), the uninstall key, the panel port, the
panel.pid hand-off, and that every ``native_launcher`` value starts the launcher.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import types
from pathlib import Path

import pytest

from frontend import autostart, open_files, settings
from frontend.app_paths import exe_name_matches, process_name_matches, resolve_app_data_dir
from frontend.frozen_process import is_uefn_ducky_executable, panel_pid_path

LAUNCHER = "Ducky-Launcher.exe"


# --- fixtures ---------------------------------------------------------------------------


class _FakeKey:
    def __init__(self, reg: "_FakeWinreg", path: str) -> None:
        self.reg, self.path = reg, path

    def __enter__(self) -> "_FakeKey":
        return self

    def __exit__(self, *exc: object) -> None:
        return None


class _FakeWinreg(types.ModuleType):
    """Just enough winreg to see every value a register call would write."""

    HKEY_CURRENT_USER = "HKCU"
    HKEY_LOCAL_MACHINE = "HKLM"
    REG_SZ = 1
    KEY_SET_VALUE = 2
    KEY_READ = 4
    KEY_WOW64_64KEY = 8
    KEY_WOW64_32KEY = 16

    def __init__(self) -> None:
        super().__init__("winreg")
        self.values: dict[tuple[str, str], str] = {}

    def CreateKeyEx(self, root, path, *args):  # noqa: N802 — winreg's names
        return _FakeKey(self, path)

    def OpenKey(self, root, path, *args):  # noqa: N802
        if not any(p == path for p, _ in self.values):
            raise OSError("missing")
        return _FakeKey(self, path)

    def SetValueEx(self, key, name, _reserved, _kind, value):  # noqa: N802
        self.values[(key.path, name)] = value

    def QueryValueEx(self, key, name):  # noqa: N802
        try:
            return self.values[(key.path, name)], 1
        except KeyError:
            raise OSError("missing") from None

    def DeleteValue(self, key, name):  # noqa: N802
        self.values.pop((key.path, name), None)


@pytest.fixture
def fake_winreg(monkeypatch: pytest.MonkeyPatch) -> _FakeWinreg:
    reg = _FakeWinreg()
    monkeypatch.setitem(sys.modules, "winreg", reg)
    monkeypatch.setattr(sys, "platform", "win32")
    return reg


@pytest.fixture
def install_dir(tmp_path: Path) -> Path:
    """An install folder after an update: UEFN-Ducky.exe with Ducky-Launcher.exe beside it."""
    folder = tmp_path / "Programs" / "UEFN Ducky"
    folder.mkdir(parents=True)
    (folder / "UEFN-Ducky.exe").write_bytes(b"MZ")
    (folder / LAUNCHER).write_bytes(b"MZ")
    return folder


def _mode(monkeypatch: pytest.MonkeyPatch, mode: str) -> None:
    monkeypatch.setattr(
        settings.PanelSettings, "load", classmethod(lambda cls, **_: settings.PanelSettings(native_launcher=mode))
    )


@pytest.fixture
def files_backend(monkeypatch: pytest.MonkeyPatch) -> Path:
    monkeypatch.setenv("DUCKY_STORE_BACKEND", "files")
    path = resolve_app_data_dir() / "panel_settings.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    return path


# --- 1. EXE names -----------------------------------------------------------------------


def test_exe_names_are_pinned() -> None:
    for name in ("UEFN-Ducky.exe", "UEFN-Ducky-1.2.470.exe", "UEFN-Ducky-Bridge.exe"):
        assert exe_name_matches(name) and is_uefn_ducky_executable(name)
    # Old versions sweep UEFN-Ducky*: the launcher's name must never match them.
    assert not exe_name_matches(LAUNCHER)
    assert not is_uefn_ducky_executable(Path("C:/x") / LAUNCHER)
    assert not process_name_matches("Ducky-Launcher")
    assert not exe_name_matches("UEFN-Ducky-Setup-1.2.470.exe")


# --- 2. Run 'UEFN Ducky' ----------------------------------------------------------------


def test_run_key_and_command_are_pinned(install_dir: Path) -> None:
    assert autostart.RUN_KEY == r"Software\Microsoft\Windows\CurrentVersion\Run"
    assert autostart.VALUE_NAME == "UEFN Ducky"
    exe = install_dir / "UEFN-Ducky.exe"
    assert autostart.command_for(exe) == f'"{exe}" --background'


def _installed(monkeypatch: pytest.MonkeyPatch, install_dir: Path, running: Path) -> None:
    """install_dir is the install the registry names, and this process is ``running``."""
    import frontend.app_versions as app_versions
    import frontend.install_info as install_info

    monkeypatch.setattr(sys, "platform", "win32")
    monkeypatch.setattr(sys, "executable", str(running))
    monkeypatch.setattr(app_versions, "apart_from_the_install", lambda: False)
    monkeypatch.setattr(install_info, "installed_location", lambda: str(install_dir))


@pytest.mark.parametrize("mode", ["on", "auto", "off"])
def test_run_key_starts_the_stub_under_the_same_name(
    monkeypatch: pytest.MonkeyPatch, fake_winreg: _FakeWinreg, install_dir: Path, mode: str
) -> None:
    """Every setting value: sign-in starts UEFN-Ducky.exe, which repairs a broken launcher."""
    _installed(monkeypatch, install_dir, install_dir / "UEFN-Ducky.exe")
    _mode(monkeypatch, mode)
    assert autostart.apply(True) is True
    assert fake_winreg.values == {
        (autostart.RUN_KEY, "UEFN Ducky"): f'"{(install_dir / "UEFN-Ducky.exe").resolve()}" --background'
    }


def test_run_key_is_left_alone_by_a_copy_outside_the_install(
    monkeypatch: pytest.MonkeyPatch, fake_winreg: _FakeWinreg, install_dir: Path, tmp_path: Path
) -> None:
    # A test or sandbox copy shares the person's HKCU: it never names itself there.
    fake_winreg.values.clear()
    _installed(monkeypatch, install_dir, tmp_path / "sandboxes" / "c1" / "work" / "app-1.2.533" / "UEFN-Ducky.exe")
    assert autostart.managed_exe() is None
    assert autostart.apply(True) is False
    assert fake_winreg.values == {}


# --- 3. Open with and uefn-ducky:// -----------------------------------------------------


@pytest.mark.parametrize(("mode", "target"), [("off", LAUNCHER), ("on", LAUNCHER), ("auto", LAUNCHER)])
def test_open_with_keeps_uefn_ducky_exe_names(
    monkeypatch: pytest.MonkeyPatch, fake_winreg: _FakeWinreg, install_dir: Path, mode: str, target: str
) -> None:
    _mode(monkeypatch, mode)
    exe = (install_dir / "UEFN-Ducky.exe").resolve()
    open_files.register_windows_open_with(exe)
    app_key = r"Software\Classes\Applications\UEFN-Ducky.exe"
    assert fake_winreg.values[(rf"{app_key}\shell\open\command", "")] == f'"{exe.parent / target}" "%1"'
    assert fake_winreg.values[(rf"{app_key}\DefaultIcon", "")] == str(exe)
    assert fake_winreg.values[(app_key, "FriendlyAppName")] == "UEFN Ducky"
    assert fake_winreg.values[(rf"{app_key}\SupportedTypes", ".*")] == ""
    assert (r"Software\Classes\*\OpenWithList\UEFN-Ducky.exe", "") in fake_winreg.values


@pytest.mark.parametrize(("mode", "target"), [("off", LAUNCHER), ("on", LAUNCHER), ("auto", LAUNCHER)])
def test_url_protocol_keeps_the_uefn_ducky_key(
    monkeypatch: pytest.MonkeyPatch, fake_winreg: _FakeWinreg, install_dir: Path, mode: str, target: str
) -> None:
    _mode(monkeypatch, mode)
    exe = (install_dir / "UEFN-Ducky.exe").resolve()
    assert open_files.DEEP_LINK_PREFIX == "uefn-ducky://"
    open_files.register_windows_url_protocol(exe)
    key = r"Software\Classes\uefn-ducky"
    assert fake_winreg.values[(key, "")] == "URL:UEFN Ducky"
    assert fake_winreg.values[(key, "URL Protocol")] == ""
    assert fake_winreg.values[(rf"{key}\shell\open\command", "")] == f'"{exe.parent / target}" "%1"'


def test_launcher_exe_is_never_registered(fake_winreg: _FakeWinreg, install_dir: Path) -> None:
    open_files.register_windows_open_with(install_dir / LAUNCHER)
    open_files.register_windows_url_protocol(install_dir / LAUNCHER)
    assert fake_winreg.values == {}


def test_deep_links_and_paths_still_parse_from_the_same_argv(tmp_path: Path) -> None:
    f = tmp_path / "a.txt"
    f.write_text("x", encoding="utf-8")
    argv = ["UEFN-Ducky.exe", "uefn-ducky://store/install?id=x", str(f)]
    assert open_files.cli_deep_links(argv) == ["uefn-ducky://store/install?id=x"]
    assert [Path(p).resolve() for p in open_files.cli_open_paths(argv)] == [f.resolve()]


# --- 4. Uninstall keys ------------------------------------------------------------------


def test_uninstall_key_is_pinned() -> None:
    from frontend.install_info import INNO_APP_ID, UNINSTALL_KEY

    assert INNO_APP_ID == "{EAD694ED-E221-40B0-909B-AFFD7F683C9E}"
    assert UNINSTALL_KEY == (
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{EAD694ED-E221-40B0-909B-AFFD7F683C9E}_is1"
    )


# --- 5. pick_panel_port -----------------------------------------------------------------


@pytest.mark.parametrize("mode", ["off", "on", "auto", None])
def test_pick_panel_port_ignores_the_setting(
    monkeypatch: pytest.MonkeyPatch, files_backend: Path, mode: str | None
) -> None:
    if mode is not None:
        files_backend.write_text(json.dumps({"native_launcher": mode}), encoding="utf-8")
    monkeypatch.setenv("UEFN_DUCKY_PANEL_PORT", "")
    monkeypatch.delenv("UEFN_DUCKY_PANEL_PORT")
    monkeypatch.setattr(settings, "PANEL_LISTENER_PORT", settings.DEFAULT_PANEL_LISTENER_PORT)
    monkeypatch.setattr(settings, "_port_reserved", lambda port: False)
    assert settings.DEFAULT_PANEL_LISTENER_PORT == 4200
    assert settings.PANEL_PORT_FILE == "panel_port.json"
    assert settings.pick_panel_port() == 4200
    assert not (resolve_app_data_dir() / settings.PANEL_PORT_FILE).exists()
    assert "UEFN_DUCKY_PANEL_PORT" not in os.environ


# --- 6. panel.pid hand-off --------------------------------------------------------------


def test_panel_pid_path_and_handoff_read() -> None:
    path = panel_pid_path(for_write=True)
    assert path == resolve_app_data_dir() / "panel.pid"
    assert open_files.read_living_panel_pid() is None
    path.write_text(str(os.getpid()), encoding="utf-8")
    assert open_files.read_living_panel_pid() == os.getpid()
    path.write_text("not a pid", encoding="utf-8")
    assert open_files.read_living_panel_pid() is None
    # Nothing launcher-specific sits next to it: a hand-off still finds the same file.
    assert not (resolve_app_data_dir() / "launcher").exists()


# --- 7. the old setting still loads -----------------------------------------------------


def test_the_default_is_auto() -> None:
    assert settings.PanelSettings().native_launcher == "auto"


@pytest.mark.parametrize("raw", [None, "missing"])
def test_absent_key_in_the_file_loads_as_auto(files_backend: Path, raw: object) -> None:
    data: dict[str, object] = {"web_access": "on"}
    if raw is None:
        data["native_launcher"] = None  # a null is dropped by the loader: same as missing
    files_backend.write_text(json.dumps(data), encoding="utf-8")
    assert settings.PanelSettings.load().native_launcher == "auto"


def test_absent_key_in_the_db_loads_as_auto(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("DUCKY_STORE_BACKEND", raising=False)
    monkeypatch.delenv("DUCKY_STORE_BACKEND_SETTINGS", raising=False)
    assert settings.PanelSettings.load().native_launcher == "auto"


def test_saved_off_survives_a_reload(files_backend: Path) -> None:
    s = settings.PanelSettings.load()
    s.native_launcher = "off"
    s.save()
    assert settings.PanelSettings.load().native_launcher == "off"

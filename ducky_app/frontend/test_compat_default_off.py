"""An update that ships Ducky-Launcher.exe keeps every entry point.

Every launch starts the launcher: the ``native_launcher`` setting is no longer read.

Pins what every older version relies on: the EXE names, the uninstall key, the panel port,
panel.pid, and that every ``native_launcher`` value still loads. The Run key, Open with and
``uefn-ducky://`` are pinned in ``native_launcher/crates/autostart``.
"""

from __future__ import annotations

import json
import os
from pathlib import Path

import pytest

from frontend import settings
from frontend.app_paths import exe_name_matches, process_name_matches, resolve_app_data_dir
from frontend.frozen_process import LAUNCHER_EXE, panel_pid_path


@pytest.fixture
def files_backend(monkeypatch: pytest.MonkeyPatch) -> Path:
    monkeypatch.setenv("DUCKY_STORE_BACKEND", "files")
    path = resolve_app_data_dir() / "panel_settings.json"
    path.parent.mkdir(parents=True, exist_ok=True)
    return path


# --- 1. EXE names -----------------------------------------------------------------------


def test_exe_names_are_pinned() -> None:
    for name in ("UEFN-Ducky.exe", "UEFN-Ducky-1.2.470.exe", "UEFN-Ducky-Bridge.exe"):
        assert exe_name_matches(name)
    # Old versions sweep UEFN-Ducky*: the launcher's name must never match them.
    assert LAUNCHER_EXE == "Ducky-Launcher.exe"
    assert not exe_name_matches(LAUNCHER_EXE)
    assert not process_name_matches("Ducky-Launcher")
    assert not exe_name_matches("UEFN-Ducky-Setup-1.2.470.exe")


# --- 2. Uninstall key -------------------------------------------------------------------


def test_uninstall_key_is_pinned() -> None:
    from frontend.install_info import INNO_APP_ID, UNINSTALL_KEY

    assert INNO_APP_ID == "{EAD694ED-E221-40B0-909B-AFFD7F683C9E}"
    assert UNINSTALL_KEY == (
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{EAD694ED-E221-40B0-909B-AFFD7F683C9E}_is1"
    )


# --- 3. pick_panel_port -----------------------------------------------------------------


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


# --- 4. panel.pid -----------------------------------------------------------------------


def test_panel_pid_path_is_pinned() -> None:
    assert panel_pid_path(for_write=True) == resolve_app_data_dir() / "panel.pid"


# --- 5. the old setting still loads -----------------------------------------------------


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

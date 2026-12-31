"""Which ports a process outside the app tries to reach the running app on."""

from __future__ import annotations

import json
from pathlib import Path

from frontend import settings


def test_app_listener_ports_try_the_saved_and_default_port_unpinned_only(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setattr(settings, "default_app_data_dir", lambda: tmp_path)
    monkeypatch.delenv(settings._PORT_PIN_ENV, raising=False)
    (tmp_path / settings.PANEL_PORT_FILE).write_text(json.dumps({"port": 4300}), encoding="utf-8")
    monkeypatch.setattr(settings, "PANEL_LISTENER_PORT", 4300)
    assert settings.app_listener_ports() == [4300, 4200]
    monkeypatch.setenv(settings._PORT_PIN_ENV, "4300")
    assert settings.app_listener_ports() == [4300]  # a test session never reaches the running app

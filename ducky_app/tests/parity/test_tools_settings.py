"""Settings tools on both backends: the same schema, read and write replies.

The Rust backend embeds the settings schema (``settings_schema.json`` next to its
``tools/panel/settings_schema.rs``); a ``PanelSettings`` or ``FIELD_META`` change fails
here until it is regenerated, from ducky_app/: python -m tests.parity.test_tools_settings
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from .test_tools_core import project  # noqa: F401 - project is a fixture

CONTRACT = Path(__file__).resolve().parents[3] / "native_launcher/crates/backend/src/tools/panel/settings_schema.json"


@pytest.fixture(autouse=True)
def _same_port(monkeypatch):
    """Python read ``PANEL_LISTENER_PORT`` at import (a Ducky terminal's own port, say):
    the Rust backend, started after this, inherits that port so ``port`` reads the same."""
    from frontend import settings as app_settings

    monkeypatch.setenv("UEFN_DUCKY_PANEL_PORT", str(app_settings.PANEL_LISTENER_PORT))


def schema() -> dict[str, Any]:
    """The schema as embedded: ``port``'s default is the running panel's, filled in at run time."""
    from frontend.settings_schema import settings_schema

    out = settings_schema()
    out["fields"]["port"]["default"] = None
    return out


def test_the_schema_matches_the_contract() -> None:
    assert json.loads(CONTRACT.read_text(encoding="utf-8")) == schema(), (
        "The settings schema changed. Regenerate: python -m tests.parity.test_tools_settings"
    )


def _both(rust: Any, root: Any, name: str, args: dict[str, Any]) -> Any:
    from .test_tools_core import first_text, python_call, rust_call

    theirs = python_call(name, args)
    ours = rust_call(rust, root, name, args)
    assert ours == theirs, f"{name}({args}):\nrust   {ours}\npython {theirs}"
    return json.loads(first_text(theirs))


def test_schema(project, rust_store) -> None:
    out = _both(rust_store, project, "ducky_settings_schema", {})
    assert out["fields"]["web_access"]["enum"] == ["off", "ask", "on"]


@pytest.mark.parametrize("args", [{}, {"keys": ["web_access", "tts_volume", "nope"]}, {"keys": []}])
def test_get(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_settings_get", args)


@pytest.mark.parametrize("patch", [
    {}, {"nope": 1, "web_access": "on"}, {"port": 1},
    {"web_access": "sometimes"}, {"memory_keep_last_messages": "x"}, {"tts_volume": "loud"},
    {"uefn_memory_growth_limit_gb": 100}, {"agent_provider": "Not A Gateway"},
    {"tts_volume": 3, "voice_process_talk": "-1", "mic_device_id": "  mic  "},
    {"audio_muted": "yes", "memory_keep_last_messages": " 12 ", "voice_stt_provider": "openai"},
    {"agent_model": 5, "default_coding_agent": "  "},
])
def test_set_dry_run(project, rust_store, patch) -> None:
    _both(rust_store, project, "ducky_settings_set", {"patch": patch, "dry_run": True})


def test_set_saves_and_both_read_it(project, rust_store) -> None:
    from frontend.settings import PanelSettings

    from .test_tools_core import first_text, rust_call

    out = rust_call(rust_store, project, "ducky_settings_set", {"patch": {"web_access": "off", "tts_volume": 0.5}})
    assert json.loads(first_text(out))["after"] == {"web_access": "off", "tts_volume": 0.5}
    loaded = PanelSettings.load()
    assert (loaded.web_access, loaded.tts_volume) == ("off", 0.5)
    _both(rust_store, project, "ducky_settings_get", {"keys": ["web_access", "tts_volume"]})


def test_writes_off_is_the_same_refusal(project, rust_store) -> None:
    from frontend.settings import PanelSettings

    settings = PanelSettings.load()
    settings.allow_settings_write = False
    settings.save()
    _both(rust_store, project, "ducky_settings_set", {"patch": {"web_access": "on"}})


if __name__ == "__main__":
    CONTRACT.write_text(json.dumps(schema(), indent=1, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"{CONTRACT.name}: {len(schema()['fields'])} fields")

"""Settings and chat-setup panel methods ported to Rust (``src/panel_chats``):
``save_agent_settings``, ``set_conversation_thinking_effort``, ``set_visible_chats`` and
``chat_tool_view``, each run on both backends from the same ducky.db rows; the answer and
the rows it left must match. No plugin host runs on either side."""

from __future__ import annotations

import json
import re
from typing import Any

import pytest

from backend.store.repos import chats, settings

from .test_panel_chats_send import _flush


@pytest.fixture
def both(python, rust_store, monkeypatch):
    from backend.uefn_plugins.plugin_host import boot, tool_registry, ui_registry

    monkeypatch.setattr(boot, "plugins_ready", lambda: False)
    monkeypatch.setattr(boot, "ensure_plugins_loaded_async", lambda **_: None)
    monkeypatch.setattr(tool_registry, "ensure_plugins_loaded", lambda *a, **k: None)
    monkeypatch.setattr(boot, "ensure_plugins_loaded", lambda *a, **k: True)
    monkeypatch.setattr(ui_registry, "get_contributions", lambda: {"agent_tools": {}, "llm_coding_agents": [], "llm_providers": []})
    monkeypatch.setattr(ui_registry, "get_ui_contributions", lambda: {"ui_panels": []})
    python.api._push_panel = lambda event: None
    return python, rust_store


def _fields(keys: tuple[str, ...]) -> dict[str, Any]:
    from frontend.settings import PanelSettings

    s = PanelSettings.load()
    return {k: getattr(s, k, None) for k in keys}


def same(both, method: str, *args: Any, keys: tuple[str, ...] = (), setup=None) -> Any:
    """Both backends from the same rows: equal answers and equal ``keys`` settings after.
    A local URL is compared without its port: each backend serves on its own."""
    python, rust = both
    seen = []
    # Rust first: a replayed Python call runs on Rust too, and Rust skips a save its own copy
    # already holds. Python's settings after are its recorded ones once it has no ``method``.
    for backend in (rust, python):
        settings.replace_all({}, {})
        if setup:
            setup()
        status, reply = backend.call(method, *args)
        fields = python.after(method, lambda: _fields(keys)) if backend is python else _fields(keys)
        answer = re.sub(r"(http://(?:127\.0\.0\.1|localhost)):\d+", r"\1:<port>", json.dumps({"answer": [status, reply], "settings": fields}, default=str))
        seen.append(json.loads(answer))
    ours, theirs = seen
    assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"
    return theirs["answer"][1]


AGENT_PATCH = {
    "allow_agent_clicks": True,
    "allow_see_uefn": 0,
    "voice_default_speed": "9",
    "tts_volume": None,
    "voice_process_talk": -2,
    "memory_keep_last_messages": "x",
    "memory_compress_tokens": 5,
    "memory_index_max_chars": 3.9e9,
    "web_access": " ON ",
    "follow_code_enabled": "false",
    "follow_code_speed": "warp",
    "mic_permission": "nope",
    "voice_stt_provider": "WHISPER",
    "voice_spoken_style": "speak_along",
    "agent_api_keys": ["OpenAI", " ", "openai", "anthropic"],
    "walkthrough_completed": {"a": 1, "b": 0},
    "team_send_delay_s": 999,
    "default_image_provider": "  maker  ",
    "chat_title_model": "  m  ",
    "first_open_tours": False,
}


def test_save_agent_settings_clamps_and_cleans_each_field(both) -> None:
    out = same(both, "save_agent_settings", AGENT_PATCH, keys=tuple(AGENT_PATCH) + ("team_poll_s",))
    assert out["result"] == "Saved — keys encrypted in credentials.dat"


@pytest.mark.parametrize("patch", [
    {"default_model": "nobody:model-1", "agent_model": "kept"},
    {"agent_provider": "openai", "agent_model": "gpt-x"},
    {"default_coding_agent": ""},
    {"start_with_windows": True, "terminals_enabled": False},
], ids=["unknown-default-model", "provider-and-model", "blank-agent", "start-with-windows"])
def test_save_agent_settings_models_and_start(both, patch) -> None:
    same(both, "save_agent_settings", patch, keys=tuple(patch) + ("agent_model", "agent_provider", "default_coding_agent"))


@pytest.mark.parametrize("patch", [
    {"ai_ignore_patterns": ["a\\b", "a/b", "# note", " "], "ai_ignore_strict": True},
    {"ai_ignore_strict": False},
    {"ai_ignore_patterns": ["../up"]},
    {"ai_ignore_patterns": "not-a-list"},
    {"ai_ignore_strict": "yes"},
    {"ai_ignore_strict": True, "terminals_enabled": True},
], ids=["saved", "strict-off", "parent", "not-a-list", "not-a-bool", "mixed"])
def test_save_agent_settings_ai_file_protection(both, patch) -> None:
    same(both, "save_agent_settings", patch, keys=("ai_ignore_patterns", "ai_ignore_strict", "terminals_enabled"))


def _thinking(conv_id: str) -> Any:
    _flush(conv_id)
    return (chats.conv_get(conv_id, with_messages=False) or {}).get("thinking_effort")


@pytest.mark.parametrize("effort", [" High ", "none", None, ""], ids=["high", "none", "null", "blank"])
def test_set_conversation_thinking_effort(both, effort) -> None:
    seen = []
    for n, backend in enumerate(both):
        # A chat id per run: Python keeps the chats it saved in memory and skips a save
        # that changes nothing there, even into a fresh ducky.db.
        cid = f"c-think-{effort!r}-{n}"
        chats.conv_save("_no_project", {"id": cid, "title": "t", "created": 1.0, "updated": 1.0}, messages=[])
        seen.append([backend.call("set_conversation_thinking_effort", cid, effort), _thinking(cid)])
        seen.append(backend.call("set_conversation_thinking_effort", "missing-chat", effort))
    theirs, ours = seen[:2], seen[2:]
    assert json.loads(json.dumps(ours)) == json.loads(json.dumps(theirs))
    assert theirs[0][1] == ("high" if effort == " High " else "off")

def test_set_visible_chats(both) -> None:
    same(both, "set_visible_chats", ["c1", "", "c2"], "window-2")
    same(both, "set_visible_chats", None, "")


def test_chat_tool_view(both, tmp_path) -> None:
    picture = tmp_path / "shot one.png"
    picture.write_bytes(b"\x89PNG\r\n\x1a\n")
    (tmp_path / "notes.txt").write_text("x", encoding="utf-8")
    paths = [str(picture).replace("\\", "/"), str(picture), "relative.png", str(tmp_path / "notes.txt"), str(tmp_path / "gone.png"), None]
    out = same(both, "chat_tool_view", ["mcp__uefn__workspace_read_file", "", "workspace_read_file"], paths)
    media = out["result"]["media"]
    assert len(media) == 1 and media[0]["kind"] == "image" and media[0]["url"]

"""Store plugins import these app modules directly; deleting one breaks those plugins."""

from __future__ import annotations


def test_thinking_splits_think_tags():
    from backend.agent.providers.thinking import ThinkSplitter, reasoning_from_delta

    s = ThinkSplitter()
    parts = s.feed("<think>a</think>b") + s.flush()
    joined: dict[str, str] = {}
    for kind, text in parts:
        joined[kind] = joined.get(kind, "") + text
    assert joined == {"think": "a", "text": "b"}
    assert callable(reasoning_from_delta)


def test_pick_encoder_returns_name(monkeypatch):
    from backend.agent.video import encoder

    monkeypatch.setattr(encoder, "_probe", lambda: "libopenh264")
    encoder.reset_cache()
    try:
        assert isinstance(encoder.pick_encoder(), str)
    finally:
        encoder.reset_cache()


def test_agent_modes_names():
    from frontend.ui_web.agent_modes import is_agent_running, push_ui_event, run_message

    assert all(map(callable, (is_agent_running, push_ui_event, run_message)))


def test_host_names():
    from backend.uefn_plugins import host

    for name in ("get_contributions", "media_generators", "get_tts_synthesizer", "get_tts_voices_lister",
                 "is_plugin_enabled", "reload_single_plugin", "get_coding_agent_registration",
                 "resolve_gateway_credential", "provider_visible", "_notify_uefn_plugins_changed",
                 "_automation_template_row", "_LOCK", "_CONTRIBUTIONS"):
        assert getattr(host, name) is not None, name


def test_update_network_names():
    from frontend.update_network import download_resumable, retry_delay

    assert callable(download_resumable) and retry_delay(0) >= 0


def test_project_chats_names():
    from frontend.ui_web.project_chats import load_conversation_meta, project_slug

    assert callable(load_conversation_meta)
    slug = project_slug("C:/x/My Island")
    assert isinstance(slug, str) and slug

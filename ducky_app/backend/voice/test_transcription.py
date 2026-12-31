"""transcribe_audio: Settings → Voice's engine first, the other as fallback, offline setup only when asked."""

from __future__ import annotations

from backend.voice import transcription as t


def _engines(monkeypatch, *, openai_first: bool, offline: dict, openai: dict):
    seen: list[str] = []

    def off(b64, setup):
        seen.append("setup" if setup else "offline")
        return offline if not setup else {"ok": True, "text": "after setup"}

    monkeypatch.setattr(t, "_openai_first", lambda: openai_first)
    monkeypatch.setattr(t, "_offline_transcribe", off)
    monkeypatch.setattr(t, "_openai_transcribe", lambda b64, mime, model: seen.append("openai") or openai)
    return seen


def test_a_plugins_wav_asks_for_ready_not_for_an_answer(monkeypatch):
    from backend.uefn_plugins.plugin_host import rust

    monkeypatch.setattr(rust, "call", lambda method, args, timeout: {"ready": False} if method == "voice_whisper_installed" else {"ok": True})
    assert t._offline_transcribe("AA", False)["code"] == "not_installed"


def test_wav_tries_offline_first_and_openai_after(monkeypatch):
    seen = _engines(monkeypatch, openai_first=False, offline={"ok": False, "error": "x"}, openai={"ok": True, "text": "hi"})
    assert t.transcribe_audio("AA", "audio/wav")["text"] == "hi"
    assert seen == ["offline", "openai"]


def test_openai_setting_goes_first(monkeypatch):
    seen = _engines(monkeypatch, openai_first=True, offline={"ok": True, "text": "local"}, openai={"ok": False, "error": "401"})
    assert t.transcribe_audio("AA", "audio/wav")["text"] == "local"
    assert seen == ["openai", "offline"]


def test_non_wav_is_openai_only(monkeypatch):
    seen = _engines(monkeypatch, openai_first=False, offline={"ok": True}, openai={"ok": False, "error": "no key"})
    assert t.transcribe_audio("AA", "audio/mpeg", setup_offline=True) == {"ok": False, "error": "no key"}
    assert seen == ["openai"]


def test_setup_runs_only_when_offline_is_missing_and_allowed(monkeypatch):
    missing = {"ok": False, "code": "not_installed", "error": "not set up"}
    seen = _engines(monkeypatch, openai_first=False, offline=missing, openai={"ok": False, "error": "expired"})
    out = t.transcribe_audio("AA", "audio/wav")
    assert out == {"ok": False, "error": "not set up · expired"} and seen == ["offline", "openai"]
    seen.clear()
    assert t.transcribe_audio("AA", "audio/wav", setup_offline=True)["text"] == "after setup"
    assert seen == ["offline", "openai", "setup"]
    seen.clear()
    broken = {"ok": False, "error": "server died"}
    seen = _engines(monkeypatch, openai_first=False, offline=broken, openai={"ok": False, "error": "expired"})
    assert not t.transcribe_audio("AA", "audio/wav", setup_offline=True)["ok"]
    assert seen == ["offline", "openai"]

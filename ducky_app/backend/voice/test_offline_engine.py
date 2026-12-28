"""Which engine dictates offline: the same cases as Rust's ``voice/offline.rs`` tests."""

from __future__ import annotations

import sys

import pytest

from backend.voice import local_parakeet, local_whisper
from backend.voice import offline_engine as oe
from backend.voice import transcription


def _pc(whisper: bool, parakeet: bool, *system: str, runs: bool = True) -> oe.Here:
    return oe.Here(whisper, parakeet, runs, list(system))


@pytest.mark.parametrize(("pc", "lang", "engine"), [
    (_pc(True, True, "en-US"), "ja", "whisper"),
    (_pc(True, True, "en-US"), "fr", "parakeet"),
    (_pc(True, True, "en-US"), "spanish", "whisper"),  # a name Whisper detected stays with Whisper
    (_pc(True, True, "fr-FR"), "", "parakeet"),
    (_pc(True, True, "ja-JP"), "", "whisper"),
    (_pc(True, True, "en-US", "ja-JP"), "", "whisper"),
    (_pc(True, True), "", "whisper"),
    (_pc(True, False, "fr-FR"), "", "whisper"),
    (_pc(True, False, "fr-FR"), "fr", "whisper"),
    (_pc(False, True, "fr-FR"), "de", "parakeet"),
    (_pc(False, True, "fr-FR"), "ja", ""),
    (_pc(True, True, "fr-FR", runs=False), "fr", "whisper"),
    (_pc(False, True, "fr-FR", runs=False), "fr", ""),
])
def test_the_engine_for_a_phrase(pc: oe.Here, lang: str, engine: str) -> None:
    assert pc.chosen(lang) == engine
    assert pc.status(lang)["ready"] is bool(engine)


def test_the_status_offers_the_engine_that_fits(monkeypatch) -> None:
    monkeypatch.setattr(sys, "platform", "win32")
    assert _pc(True, False, "fr-FR").status("") == {
        "ready": True, "engine": "whisper", "offer": "parakeet", "installed": ["whisper"], "available": ["whisper", "parakeet"]}
    assert _pc(False, False, "fr-FR").status("ja")["offer"] == "whisper"
    assert _pc(True, True, "fr-FR").status("")["offer"] == ""


def test_a_phrase_and_an_install_reach_the_chosen_engine(monkeypatch) -> None:
    monkeypatch.setattr(oe, "here", lambda: _pc(True, True, "fr-FR"))
    monkeypatch.setattr(oe, "_runs_parakeet", lambda: True)
    for name, module in (("whisper", local_whisper), ("parakeet", local_parakeet)):
        monkeypatch.setattr(module, "transcribe", lambda *args, name=name: (name, *args))
        monkeypatch.setattr(module, "install", lambda name=name: name)
    assert oe.transcribe("AA", "ja", "before") == ("whisper", "AA", "ja", "before")
    assert oe.transcribe("AA", "fr")[0] == "parakeet"
    assert (oe.install(), oe.install("whisper"), oe.install("nope")["ok"]) == ("parakeet", "whisper", False)


def test_a_plugins_wav_asks_for_ready_not_for_an_answer(monkeypatch) -> None:
    from backend.uefn_plugins.plugin_host import rust

    monkeypatch.setattr(rust, "call", lambda method, args, timeout: {"ready": False} if method == "voice_whisper_installed" else {"ok": True})
    assert transcription._offline_transcribe("AA", False)["code"] == "not_installed"

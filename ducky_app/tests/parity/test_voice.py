"""Voice: picking a voice, reading `say` and espeak's voice lists, the dictation audio check,
dictation's error words and the read-aloud job table give the same answers from both
backends. Nothing speaks, listens or opens a window."""

from __future__ import annotations

import base64
import io
import wave
from typing import Any

from .parity_harness import plain

_VOICES = [
    {"id": "en-gb", "label": "English (Great Britain)", "lang": "en-gb"},
    {"id": "Eddy (English (UK))", "label": "Eddy (English (UK))", "lang": "en-GB"},
]


def _probe(rust_store: Any, what: str, **body: Any) -> Any:
    status, answer = rust_store.request(f"/__rs/voice/{what}", body)
    assert status == 200, answer
    return answer


def test_a_voice_is_picked_the_same(rust_store) -> None:
    from backend.voice.linux_tts import _pick

    for wanted in ("EN-GB", "English (Great Britain) - English (United Kingdom)", "eddy (english (uk))", "Ducky nonexistent voice", ""):
        assert _probe(rust_store, "pick", voices=_VOICES, wanted=wanted) == _pick(_VOICES, wanted), wanted


def test_say_and_espeak_listings_read_the_same(rust_store, monkeypatch) -> None:
    import subprocess

    from backend.voice import linux_tts, mac_tts

    say = "Eddy (English (UK))  en_GB    # Hello! My name is Eddy.\nAlbert              en_US    # Hello!\nnot a voice line\n"
    espeak = ("Pty Language       Age/Gender VoiceName          File                 Other Languages\n"
              " 5  af              --/M      Afrikaans          gmw/af\n 5  en-gb           --/M      English_(Great_Britain) gmw/en\n")
    listing = {"say": say, "espeak-ng": espeak}
    # The listing a real engine would print; nothing is run.
    monkeypatch.setattr(subprocess, "run", lambda argv, **_: subprocess.CompletedProcess(argv, 0, stdout=listing[argv[0]], stderr=""))
    assert _probe(rust_store, "say_voices", listing=say) == mac_tts._SaySynth().voices()
    assert _probe(rust_store, "espeak_voices", listing=espeak) == linux_tts._voices("espeak-ng")


def _wav(channels: int, width: int, rate: int) -> str:
    out = io.BytesIO()
    with wave.open(out, "wb") as wav:
        wav.setnchannels(channels)
        wav.setsampwidth(width)
        wav.setframerate(rate)
        wav.writeframes(b"\0" * width * channels * 160)
    return base64.b64encode(out.getvalue()).decode("ascii")


def test_only_mono_16_khz_pcm_is_taken_for_dictation(rust_store) -> None:
    assert _probe(rust_store, "check_wav", b64=_wav(1, 2, 16000)) == {"ok": True}
    for b64 in (_wav(2, 2, 16000), _wav(1, 2, 44100), _wav(1, 1, 16000)):
        assert _probe(rust_store, "check_wav", b64=b64) == {"ok": False, "error": "Expected mono 16 kHz PCM audio."}
    assert _probe(rust_store, "check_wav", b64=base64.b64encode(b"not audio").decode())["ok"] is False


def test_dictation_errors_and_settings_pages_are_pythons(rust_store) -> None:
    from backend.voice import windows_speech

    for code, raw in (("mic_privacy", "x"), ("speech_privacy", None), ("no_mic", ""), ("failed", "The text associated with this error code could not be found.\r\n  Boom "),
                      ("failed", None), ("network", "Windows speech couldn't reach the speech service.")):
        assert _probe(rust_store, "friendly_error", code=code, raw=raw) == windows_speech._friendly_error(code, raw), code
    for page in ("speech_privacy", "mic_privacy", "sound_input", "voice_download", "ms-settings:anything", ""):
        assert _probe(rust_store, "settings_uri", page=page) == windows_speech._SETTINGS_PAGES.get(page), page


def test_the_panel_methods_answer_the_same(rust_store, python) -> None:
    seen = []
    for backend in (python, rust_store):
        replies = []
        for method, args in (("voice_win_tts_poll", ("no-such-job",)), ("voice_win_tts_poll", ("",)), ("voice_win_tts_start", ("   ",)),
                             ("voice_open_windows_settings", ("ms-settings:anything",)), ("voice_whisper_installed", ()),
                             ("voice_lane_settings", ())):
            status, reply = plain(backend.call(method, *args))
            assert status == 200 and reply["ok"] is True, f"{backend.name} {method}{args}: {reply}"
            replies.append(reply["result"])
        seen.append(replies)
    theirs, ours = seen
    assert ours == theirs, f"\n rust   {ours}\n python {theirs}"

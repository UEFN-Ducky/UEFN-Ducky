"""Voice: picking a voice, reading `say` and espeak's voice lists, the dictation audio check,
dictation's error words and the read-aloud job table give the same answers from both
backends. Nothing speaks, listens or opens a window."""

from __future__ import annotations

import base64
import io
import sys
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
    great_britain, eddy = _VOICES
    for wanted, voice in (("EN-GB", great_britain), ("English (Great Britain) - English (United Kingdom)", great_britain),
                          ("eddy (english (uk))", eddy), ("Ducky nonexistent voice", None), ("", None)):
        assert _probe(rust_store, "pick", voices=_VOICES, wanted=wanted) == voice, wanted


def test_say_and_espeak_listings_are_read(rust_store) -> None:
    say = "Eddy (English (UK))  en_GB    # Hello! My name is Eddy.\nAlbert              en_US    # Hello!\nnot a voice line\n"
    espeak = ("Pty Language       Age/Gender VoiceName          File                 Other Languages\n"
              " 5  af              --/M      Afrikaans          gmw/af\n 5  en-gb           --/M      English_(Great_Britain) gmw/en\n")
    assert _probe(rust_store, "say_voices", listing=say) == [
        {"id": "Eddy (English (UK))", "label": "Eddy (English (UK))", "lang": "en-GB"}, {"id": "Albert", "label": "Albert", "lang": "en-US"}]
    assert _probe(rust_store, "espeak_voices", listing=espeak) == [
        {"id": "af", "label": "Afrikaans", "lang": "af"}, {"id": "en-gb", "label": "English (Great Britain)", "lang": "en-gb"}]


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


def test_dictation_errors_and_settings_pages(rust_store) -> None:
    unreachable = "Windows speech couldn't reach the speech service."
    for code, raw, said in (
        ("mic_privacy", "x", "Windows blocked the microphone. Allow microphone access for desktop apps in Windows Settings."),
        ("speech_privacy", None, "Windows speech is off. Turn on Online speech recognition in Windows Settings."),
        ("no_mic", "", "No microphone found. Plug one in or pick it in Windows sound settings."),
        ("failed", "The text associated with this error code could not be found.\r\n  Boom ", "Boom"),
        ("failed", None, "Windows speech failed."),
        ("network", unreachable, unreachable),
    ):
        assert _probe(rust_store, "friendly_error", code=code, raw=raw) == said, code
    for page, uri in (("speech_privacy", "ms-settings:privacy-speech"), ("mic_privacy", "ms-settings:privacy-microphone"),
                      ("sound_input", "ms-settings:sound"), ("voice_download", "ms-settings:speech"), ("ms-settings:anything", None), ("", None)):
        assert _probe(rust_store, "settings_uri", page=page) == uri, page


def test_the_panel_methods_answer_the_same(rust_store, python) -> None:
    seen = []
    for backend in (python, rust_store):
        replies = []
        for method, args in (("voice_win_tts_poll", ("no-such-job",)), ("voice_win_tts_poll", ("",)), ("voice_win_tts_start", ("   ",)),
                             ("voice_whisper_installed", ()),
                             ("voice_lane_settings", ()), ("save_voice_lane_settings", ({"voice_reply_length": "Detailed", "theme": "x"},)),
                             ("save_voice_lane_settings", ({"voice_live_model": " gpt-x "},)), ("save_voice_lane_settings", ({},)),
                             ("voice_lane_settings", ())):
            status, reply = plain(backend.call(method, *args))
            assert status == 200 and reply["ok"] is True, f"{backend.name} {method}{args}: {reply}"
            replies.append(reply["result"])
        seen.append(replies)
        # Both backends keep one settings file: the next one starts from the defaults too.
        assert plain(python.call("save_voice_lane_settings", {"voice_reply_length": "short", "voice_live_model": ""}))[0] == 200
    theirs, ours = seen
    # Which engines run is this PC's system, processor and language (voice/offline.rs tests the
    # choice): those two come from here, the rest of the saved answer holds on every PC.
    here = {key: ours[3][key] for key in ("available", "offer")}
    theirs[3].update(here)
    if sys.platform == "win32":
        assert "whisper" in here["available"] and here["offer"] in here["available"], here
    else:
        assert here["offer"] == "" and "whisper" not in here["available"], here
        refused = {"ok": False, "error": "Offline dictation installation requires Windows."}
        assert plain(rust_store.call("voice_whisper_install", "whisper")) == [200, {"ok": True, "result": refused}]
    assert ours == theirs, f"\n rust   {ours}\n python {theirs}"
    # The desktop's own Settings page (REMOTE_DENY): Python's harness reaches it, Rust's HTTP never does.
    assert tuple(plain(python.call("voice_open_windows_settings", "ms-settings:anything"))) == (200, {"ok": True, "result": {"ok": False, "error": "unknown settings page"}})
    assert tuple(plain(rust_store.call("voice_open_windows_settings", "ms-settings:anything"))) == (403, {"ok": False, "error": "method not allowed"})


def test_the_live_lane_prompts_and_replies_are_pythons(rust_store) -> None:
    from backend.voice import lane

    recent = [("user", f"message  {i}\n with  spaces") for i in range(8)] + [("assistant", "   ")]
    for length in ("short", "NORMAL", "detailed", "odd", ""):
        for summary, status, running in (("", "", False), ("  the chat so far " * 200, " building ", True)):
            ours = _probe(rust_store, "lane_prompt", text=" hi there ", reply_length=length, summary=summary, recent=recent,
                          work_status=status, agent_running=running)
            assert ours == list(lane.build_lane_prompt(" hi there ", reply_length=length, summary=summary, recent=recent,
                                                         work_status=status, agent_running=running)), length
    for raw in ('"HANDOFF: On it. Starting now."', "handoff:fixing", "Sure. One. Two! Three? Four. Five.", "  ", "Done"):
        for length in ("short", "normal", "detailed"):
            assert _probe(rust_store, "lane_reply", raw=raw, reply_length=length) == list(lane.parse_lane_reply(raw, length)), raw


def test_the_spoken_summary_prompt_is_pythons(rust_store) -> None:
    from backend.voice.summary import build_spoken_summary_prompt

    for text in ("", "   ", "Done, the build passed.", "def x(): pass", "a" * 200, "b" * 201, "x ```py\nprint(1)\n```", "c" * 13000):
        expected = build_spoken_summary_prompt(text)
        assert _probe(rust_store, "spoken_summary_prompt", text=text) == (list(expected) if expected else None), text[:20]


def test_the_lane_turn_and_spoken_summary_answer_the_same(rust_store, python) -> None:
    """No key and no gateway in the test's app data: nothing reaches a provider. A failed
    completion hands the turn to the agent (never an empty success); its error text is the
    provider's, so only its presence is compared."""
    seen = []
    for backend in (python, rust_store):
        replies = []
        for method, args in (("voice_summarize_reply", ("", "")), ("voice_summarize_reply", ("  Done, the build passed.  ", "")),
                             ("voice_lane_turn", ("", "   ")), ("voice_lane_turn", ("parity-voice-none", "fix the build", "building", True)),
                             ("voice_transcribe_audio", (base64.b64encode(b"x").decode(), "audio/webm"))):
            status, reply = plain(backend.call(method, *args))
            assert status == 200 and reply["ok"] is True, f"{backend.name} {method}{args}: {reply}"
            result = dict(reply["result"])
            if method == "voice_lane_turn" and result.get("action") == "agent":
                assert result.get("ok") is False and result.pop("error"), f"{backend.name}: {result}"
            replies.append(result)
        seen.append(replies)
    theirs, ours = seen
    assert ours == theirs, f"\n rust   {ours}\n python {theirs}"


def test_recent_chat_rows_are_read_as_python_does(rust_store) -> None:
    rows = [{"role": "user", "text": " hi "}, {"role": "tool", "text": "x"}, {"role": "assistant", "text": "", "content": "yo"},
            {"role": "assistant", "text": "  "}, {"role": "system", "content": "s"}, {"text": "no role"}, {"role": "user", "content": 5}]
    # Python's backend.voice.panel_mixin._recent_rows(rows), before R7.3 deleted it
    assert _probe(rust_store, "recent_rows", rows=rows) == [["user", "hi"], ["assistant", "yo"], ["user", "5"]]


def test_ducky_set_muted_answers_and_stores_the_same(rust_store, monkeypatch) -> None:
    """Rust's tool on its own panel method and test app data; Python's tool on a panel that
    answers as the panel method does (its parity is test_api_chats' muted case)."""
    from types import SimpleNamespace

    from backend.store.repos import chats
    from backend.tools.panel import ducky_panel

    from .test_tools_core import python_call

    chats.conv_save("_no_project", {"id": "parity-mute", "title": "Mute me", "folder_id": "", "created": 1.0, "updated": 2.0}, messages=None)
    asked: list[tuple[str, bool]] = []

    def set_muted(conv_id: str, muted: bool) -> dict[str, Any]:
        asked.append((conv_id, muted))
        if conv_id != "parity-mute":
            return {"ok": False, "error": "Conversation not found"}
        return {"ok": True, "id": conv_id, "muted": muted, "is_group": False}

    monkeypatch.setattr(ducky_panel, "_panel_api", lambda: SimpleNamespace(set_muted=set_muted))
    for args in ({"conv_id": " parity-mute "}, {"conv_id": "parity-mute", "muted": False}, {"conv_id": "parity-mute", "muted": True, "pretty": True},
                 {"conv_id": "parity-no-such-chat", "muted": True}):
        status, ours = rust_store.request("/__rs/voice/tool/ducky_set_muted", {"args": args, "identity": {}})
        assert status == 200, ours
        assert ours == python_call("ducky_set_muted", args), args
        if args["conv_id"].strip() == "parity-mute":
            stored = next(doc for doc in chats.conv_list("_no_project") if doc["id"] == "parity-mute")
            assert bool(stored.get("muted")) is args.get("muted", True), args
    assert asked[0] == ("parity-mute", True)


def test_openai_upload_bodies_are_pythons(rust_store) -> None:
    from backend.voice import transcription

    body = transcription._multipart_body(fields={"model": "gpt-4o-mini-transcribe"}, file_field="file", filename="dictation.wav",
                                         file_bytes=b"RIFFdata", file_mime="audio/wav", boundary="----duckyvoiceabc")
    ours = _probe(rust_store, "multipart", model="gpt-4o-mini-transcribe", filename="dictation.wav", mime="audio/wav", file="RIFFdata",
                  boundary="----duckyvoiceabc")
    assert ours == body.decode()
    for mime in ("audio/webm", "audio/webm;codecs=opus", "audio/ogg;codecs=opus", "audio/mp4", "audio/mpeg", "audio/wav", "audio/x-wav",
                 "audio/pcm", " AUDIO/OGG ", ""):
        assert _probe(rust_store, "ext_for_mime", mime=mime) == transcription._ext_for_mime(mime), mime

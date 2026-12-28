"""Which engine dictates offline: the Python twin of Rust's ``voice/offline.rs``.

Parakeet Ultra for its 25 languages when it is installed, Whisper for every other language
and for whoever has only Whisper.
"""
from __future__ import annotations

import platform
import re
import sys
from dataclasses import dataclass, field
from typing import Any

from backend.voice import local_parakeet, local_whisper

PARAKEET_LANGUAGES = frozenset("bg cs da de el en es et fi fr hr hu it lt lv mt nl pl pt ro ru sk sl sv uk".split())
WHISPER, PARAKEET = "whisper", "parakeet"


@dataclass
class Here:
    """What this PC has. ``system``: the languages Windows is set to (its display language
    and its region's)."""

    whisper: bool = False
    parakeet: bool = False
    runs_parakeet: bool = False
    system: list[str] = field(default_factory=list)

    def fitting(self, lang: str) -> str:
        """The engine that fits ``lang`` best, installed or not. Auto-detect goes by the
        system's languages: Parakeet Ultra gives no error for a language it doesn't know."""
        lang = lang.strip()
        if lang.lower() in ("", "auto"):
            speaks = bool(self.system) and all(map(_known, self.system))
        else:
            speaks = _known(lang)
        return PARAKEET if self.runs_parakeet and speaks else WHISPER

    def chosen(self, lang: str) -> str:
        """The installed engine that takes a phrase in ``lang``, "" for none."""
        if self.parakeet and self.fitting(lang) == PARAKEET:
            return PARAKEET
        return WHISPER if self.whisper else ""

    def status(self, lang: str) -> dict[str, Any]:
        engine, fitting = self.chosen(lang), self.fitting(lang)
        windows = sys.platform == "win32"

        def names(whisper: bool, parakeet: bool) -> list[str]:
            return [name for there, name in ((whisper, WHISPER), (parakeet, PARAKEET)) if there]

        return {
            "ready": bool(engine),
            "engine": engine,
            "offer": fitting if windows and engine != fitting else "",
            "installed": names(self.whisper, self.parakeet and self.runs_parakeet),
            "available": names(windows, self.runs_parakeet),
        }


def _known(lang: str) -> bool:
    return re.split("[-_]", lang.strip().lower())[0] in PARAKEET_LANGUAGES


def _runs_parakeet() -> bool:
    # ponytail: Windows tells Python only about AVX2; Rust asks for FMA, F16C and BMI too, and
    # a GNU build of it has no Parakeet Ultra at all.
    if sys.platform != "win32" or platform.machine().lower() not in ("amd64", "x86_64"):
        return False
    import ctypes

    return bool(ctypes.windll.kernel32.IsProcessorFeaturePresent(40))  # PF_AVX2_INSTRUCTIONS_AVAILABLE


def _system_languages() -> list[str]:
    if sys.platform != "win32":
        return []
    import ctypes

    kernel32 = ctypes.windll.kernel32
    region, display = (ctypes.create_unicode_buffer(85) for _ in range(2))
    kernel32.GetUserDefaultLocaleName(region, 85)
    kernel32.LCIDToLocaleName(kernel32.GetUserDefaultUILanguage() & 0xFFFF, display, 85, 0)
    return [name.value for name in (region, display) if name.value]


def here() -> Here:
    return Here(local_whisper.installed(), local_parakeet.installed(), _runs_parakeet(), _system_languages())


def status(lang: str = "") -> dict[str, Any]:
    return here().status(lang)


def install(engine: str = "") -> dict[str, Any]:
    engine = engine.strip() or here().fitting("")
    if engine == PARAKEET:
        if sys.platform == "win32" and not _runs_parakeet():
            return {"ok": False, "error": "Parakeet Ultra can't run on this PC. Whisper can."}
        return local_parakeet.install()
    if engine == WHISPER:
        return local_whisper.install()
    return {"ok": False, "error": "Unknown dictation engine."}


def transcribe(encoded: str, lang: str = "", prompt: str = "") -> dict[str, Any]:
    # Whisper says itself when it isn't installed.
    engine = local_parakeet if here().chosen(lang) == PARAKEET else local_whisper
    return engine.transcribe(encoded, lang, prompt)

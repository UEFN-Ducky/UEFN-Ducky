"""Offline Parakeet Ultra dictation: the Python twin of Rust's ``voice/whisper.rs``.

The desktop app is served by Rust (in-process ``transcribe.cpp`` running Parakeet Ultra
Q4_K_M GGUF). This twin keeps the same model path, checks and messages so the parity tests
can seed an install and compare answers.
"""
from __future__ import annotations

import base64
import binascii
import hashlib
import io
import shutil
import sys
import tempfile
import threading
import urllib.request
import wave
from pathlib import Path

from frontend.app_paths import resolve_app_data_dir

_MODEL_DIR = "ultra-q4km"
_MODEL = "parakeet-ultra-Q4_K_M.gguf"
_MODEL_URL = (
    "https://huggingface.co/handy-computer/parakeet-ultra-gguf/resolve/"
    f"a1539be1b849ea7463b88343e5277b373d0c4ea9/{_MODEL}"
)
_MODEL_SHA = "c69b7a5f9071a7afd8a1818ef7ae542c386c4b01ed0cac380c19a99947646bf9"
_MODEL_BYTES = 486_280_096
_INSTALL_LOCK = threading.Lock()


def _folder() -> Path:
    return resolve_app_data_dir() / "tools" / "parakeet" / _MODEL_DIR


def _legacy_whisper_folder() -> Path:
    return resolve_app_data_dir() / "tools" / "whisper"


def installed() -> bool:
    root = _folder()
    try:
        return (root / _MODEL).stat().st_size == _MODEL_BYTES
    except FileNotFoundError:
        return False


def _download(url: str, target: Path, size: int, checksum: str) -> None:
    digest = hashlib.sha256()
    total = 0
    with urllib.request.urlopen(url, timeout=45) as response, target.open("wb") as out:
        while chunk := response.read(256 * 1024):
            total += len(chunk)
            if total > size:
                raise ValueError("Unexpected download size.")
            digest.update(chunk)
            out.write(chunk)
    if total != size or digest.hexdigest() != checksum:
        raise ValueError("Download verification failed. Click Dictate to retry.")


def install() -> dict:
    if sys.platform != "win32":
        return {"ok": False, "error": "Offline dictation installation requires Windows."}
    with _INSTALL_LOCK:
        root = _folder()
        try:
            if installed():
                return {"ok": True}
            root.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(dir=root.parent) as tmp:
                stage = Path(tmp)
                _download(_MODEL_URL, stage / _MODEL, _MODEL_BYTES, _MODEL_SHA)
                # Publish the verified model atomically.
                (stage / _MODEL).replace(root / _MODEL)
            shutil.rmtree(_legacy_whisper_folder(), ignore_errors=True)
            return {"ok": True}
        except (OSError, ValueError, EOFError) as exc:
            return {"ok": False, "error": f"Offline dictation installation failed: {exc}"}


def transcribe(encoded: str, lang: str = "", prompt: str = "") -> dict:
    """Same checks and answers as Rust up to the engine call; the engine itself is Rust's."""
    if not installed():
        return {"ok": False, "error": "Click Dictate to install offline dictation."}
    try:
        if len(encoded) > 2_000_000:
            raise ValueError("Dictation segment is too long.")
        audio = base64.b64decode(encoded, validate=True)
        with wave.open(io.BytesIO(audio)) as wav:
            if (wav.getnchannels(), wav.getsampwidth(), wav.getframerate()) != (1, 2, 16000):
                raise ValueError("Expected mono 16 kHz PCM audio.")
    except (ValueError, binascii.Error, EOFError, wave.Error) as exc:
        return {"ok": False, "error": f"Local dictation failed: {exc}"}
    return {"ok": False, "error": "Local dictation failed: offline dictation runs in the desktop app."}

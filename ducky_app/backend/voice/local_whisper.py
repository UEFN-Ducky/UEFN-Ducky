"""Offline Whisper dictation: the Python twin of Rust's ``voice/whisper.rs``.

The desktop app is served by Rust (a warm ``whisper-server.exe``). This twin keeps the same
files, checks and messages so the parity tests can seed an install and compare answers.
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
import zipfile
from pathlib import Path

from frontend.app_paths import resolve_app_data_dir

_VERSION = "1.9.2"
_MODEL = "ggml-large-v3-turbo-q5_0.bin"
_MODEL_URL = f"https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/{_MODEL}"
_MODEL_SHA = "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2"
_MODEL_BYTES = 574_041_195
_OLD_MODEL = "ggml-small-q8_0.bin"
_VAD = "ggml-silero-v5.1.2.bin"
_VAD_URL = f"https://huggingface.co/ggml-org/whisper-vad/resolve/9ffd54a1e1ee413ddf265af9913beaf518d1639b/{_VAD}"
_VAD_SHA = "29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf"
_VAD_BYTES = 885_098
_SERVER = "whisper-server.exe"
_RUNTIME_URL = f"https://github.com/ggml-org/whisper.cpp/releases/download/v{_VERSION}/whisper-bin-x64.zip"
_RUNTIME_SHA = "49dcc16de826f20bd53d44f947a1ae49dfa81f86cad67a64d80820cb192d674a"
_RUNTIME_BYTES = 8_194_445
_REQUIRED = (_SERVER, _VAD, "whisper.dll", "ggml.dll", "ggml-base.dll", "ggml-cpu-x64.dll")
_INSTALL_LOCK = threading.Lock()


def _folder() -> Path:
    return resolve_app_data_dir() / "tools" / "whisper" / _VERSION


def installed() -> bool:
    root = _folder()
    try:
        return (root / _MODEL).stat().st_size == _MODEL_BYTES and all((root / name).is_file() for name in _REQUIRED)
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
                archive = stage / "runtime.zip"
                _download(_RUNTIME_URL, archive, _RUNTIME_BYTES, _RUNTIME_SHA)
                _download(_VAD_URL, stage / _VAD, _VAD_BYTES, _VAD_SHA)
                _download(_MODEL_URL, stage / _MODEL, _MODEL_BYTES, _MODEL_SHA)
                with zipfile.ZipFile(archive) as package:
                    names = [Path(entry).name for entry in package.namelist()
                             if entry.startswith("Release/ggml-cpu-") and entry.endswith(".dll")]
                    for name in dict.fromkeys([*(n for n in _REQUIRED if n != _VAD), *names]):
                        with package.open(f"Release/{name}") as src, (stage / name).open("wb") as dst:
                            shutil.copyfileobj(src, dst)
                # Publish complete files only. The model is the final readiness marker.
                for path in [*(stage.glob("*.dll")), stage / _SERVER, stage / _VAD, stage / _MODEL]:
                    path.replace(root / path.name)
            (root / _OLD_MODEL).unlink(missing_ok=True)
            return {"ok": True}
        except (OSError, ValueError, EOFError, KeyError, zipfile.BadZipFile) as exc:
            return {"ok": False, "error": f"Whisper installation failed: {exc}"}


def transcribe(encoded: str, lang: str = "", prompt: str = "") -> dict:
    """Same checks and answers as Rust up to the server call; the server itself is Rust's."""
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

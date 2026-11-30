"""Settings → Videos, video uploads and the ffmpeg install (``panel_api_video``) from both
backends: the same answers, settings rows and staged files. The download goes to a fake
site on 127.0.0.1 (Rust) or a patched ``_urlopen`` (Python); no real ffmpeg is fetched."""

from __future__ import annotations

import base64
import time
import urllib.error
from pathlib import Path
from typing import Any

import pytest

from .conftest import FakeSite
from .test_panel_misc import _result as _ask

_KEYS = ("video_max_mb", "video_frames_per_video", "max_images_per_message")
_MP4 = base64.b64encode(b"\x00\x00\x00\x18ftypmp42" + bytes(64)).decode()


@pytest.fixture
def web(monkeypatch):
    """The fake site the Rust download is sent to, set before the backend starts."""
    site = FakeSite()
    site.says("missing", status=404)
    monkeypatch.setenv("DUCKY_TESTS_WEB_ORIGIN", site.url)
    monkeypatch.delenv("DUCKY_FFMPEG_DIR", raising=False)
    yield site
    site.close()


@pytest.fixture
def both(web, rust_store, python, monkeypatch):
    from backend.agent.video import ffmpeg_install

    def fresh() -> None:
        monkeypatch.setattr(ffmpeg_install, "_state", {"state": "missing", "progress": 0.0, "error": ""})
        monkeypatch.setattr(ffmpeg_install, "_thread", None)

    def not_found(*_: Any, **__: Any) -> Any:
        raise urllib.error.HTTPError(ffmpeg_install.FFMPEG_URL, 404, "Not Found", None, None)  # type: ignore[arg-type]

    monkeypatch.setattr(ffmpeg_install, "_urlopen", not_found)
    fresh()
    return python, rust_store, fresh


def _settings(values: dict[str, Any]) -> None:
    from backend.store.repos import settings

    settings.replace_all(values, {})


def _kept() -> dict[str, Any]:
    from backend.store.repos import settings

    fields = settings.load_fields()
    return {key: fields.get(key) for key in _KEYS}


@pytest.mark.parametrize("rows", [{}, {"video_max_mb": 500, "video_frames_per_video": "7", "max_images_per_message": 0}, {"video_max_mb": "x", "video_frames_per_video": -3}])
@pytest.mark.parametrize("args", [(), ("", "claude-x"), ("no-such-chat", "gpt-x", "claude_code")])
def test_the_video_settings_read_the_same(both, rows, args) -> None:
    python, rust, _ = both
    _settings(rows)
    assert _ask(rust, "get_video_settings", args) == _ask(python, "get_video_settings", args)


@pytest.mark.parametrize("patch", [None, {}, {"video_max_mb": 5, "video_frames_per_video": "12", "max_images_per_message": 0}, '{"video_max_mb": 150}', "[1]", 7])
def test_a_video_settings_patch_saves_the_same(both, patch) -> None:
    python, rust, _ = both
    _settings({"video_frames_per_video": 3})
    theirs, their_rows = _ask(python, "set_video_settings", (patch,)), _kept()
    _settings({"video_frames_per_video": 3})
    ours = _ask(rust, "set_video_settings", (patch,))
    if "error" in theirs:  # json.loads and serde word a parse error differently
        assert "error" in ours, ours
    else:
        assert ours == theirs
    assert _kept() == their_rows


@pytest.mark.parametrize("upload", [("clip.mp4", "video/mp4", _MP4), ("clip.MOV", "", "data:video/quicktime;base64," + _MP4), ("notes.txt", "text/plain", _MP4), ("clip.mp4", "video/mp4", "@@@")])
def test_an_upload_is_staged_the_same(both, upload) -> None:
    from frontend.app_paths import resolve_app_data_dir

    python, rust, _ = both
    theirs, ours = _ask(python, "stage_video_attachment", ("c1", *upload)), _ask(rust, "stage_video_attachment", ("c1", *upload))
    staging = Path(resolve_app_data_dir()) / "video_staging"
    for answer in (theirs, ours):
        if answer.get("ok"):
            assert (staging / answer.pop("staged_id")).is_file()
    assert ours == theirs


def _install_dir() -> Path:
    from backend.agent.video import ffmpeg_install

    return ffmpeg_install.install_dir()


def _fake_install() -> None:
    from backend.agent.video import ffmpeg_install

    d = _install_dir()
    d.mkdir(parents=True, exist_ok=True)
    for name in ("ffmpeg.exe", "ffprobe.exe"):
        (d / name).write_bytes(b"MZ")
    (d / ".installed").write_text(ffmpeg_install.FFMPEG_VERSION, encoding="utf-8")


def test_the_ffmpeg_status_and_remove_answer_the_same(both) -> None:
    python, rust, fresh = both
    assert _ask(rust, "get_ffmpeg_status", ()) == _ask(python, "get_ffmpeg_status", ())
    _fake_install()
    ready = _ask(python, "get_ffmpeg_status", ())
    assert ready["state"] == "ready"
    assert _ask(rust, "get_ffmpeg_status", ()) == ready
    assert _ask(rust, "install_ffmpeg", ()) == _ask(python, "install_ffmpeg", ())
    theirs = _ask(python, "remove_ffmpeg", ())
    assert not _install_dir().exists()
    _fake_install()
    fresh()
    assert _ask(rust, "remove_ffmpeg", ()) == theirs
    assert not _install_dir().exists()


def _settled(backend: Any) -> dict[str, Any]:
    deadline = time.monotonic() + 20
    status = _ask(backend, "get_ffmpeg_status", ())
    while status.get("state") == "installing" and time.monotonic() < deadline:
        time.sleep(0.1)
        status = _ask(backend, "get_ffmpeg_status", ())
    return status


def test_a_failed_download_reads_the_same(both, web) -> None:
    python, rust, _ = both
    theirs = _ask(python, "install_ffmpeg", ())
    ours = _ask(rust, "install_ffmpeg", ())
    # A 404 can end the install before the first answer is read, on either side.
    assert {ours["state"], theirs["state"]} <= {"installing", "error"}
    theirs, ours = _settled(python), _settled(rust)
    assert ours == theirs
    assert theirs["state"] == "error" and "no longer available" in theirs["error"]
    assert any("FFmpeg-Builds" in call["path"] for call in web.calls)

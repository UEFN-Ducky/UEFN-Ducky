"""A chat's files and the served media (``files/media.rs``, through ``/__rs/files/media``):
attachment names, saved rows, hydrated attachments and the checks behind the
``/chat-attachments/``, ``/tool-captures/``, ``/project-media/`` and ``/model-files/`` routes
answer as ``conversation_attachments.py`` does, or as Python did. Both backends share the
temp app data folder."""

from __future__ import annotations

import base64
import os
import sys
from pathlib import Path
from typing import Any

import pytest

PNG = b"\x89PNG\r\n\x1a\nfake"


def _rs(rust: Any, what: str, **body: Any) -> Any:
    status, out = rust.request("/__rs/files/media", {"what": what, **body})
    assert status == 200, out
    return out


def _err(call: Any) -> dict:
    try:
        return {"path": str(call())}
    except (ValueError, OSError) as exc:
        return {"error": str(exc)}


@pytest.fixture
def owned(monkeypatch):
    from frontend import settings
    from frontend.ui_web import conversation_attachments as ca

    monkeypatch.setattr(ca, "_signed_in_account_may_open", lambda _cid: True)
    # Python's port is set once per process and an earlier test can move it; Rust's backend uses the default pair.
    monkeypatch.setattr(settings, "PANEL_LISTENER_PORT", 4200)
    return ca


def test_safe_names(rust_store, owned) -> None:
    for name in ["a.png", "Café crème.png", "../../x y.txt", "...", "", "über/日本.md", "a" * 200 + ".png", "_.hidden_"]:
        assert _rs(rust_store, "safe", name=name) == owned._safe_attachment_filename(name), name


def _atts(video: Path) -> list[dict]:
    return [
        {"kind": "image", "name": "Shot 1.png", "mime": "", "data_base64": base64.b64encode(PNG).decode()},
        {"kind": "image", "name": "broken.png", "mime": "image/png", "data_base64": "not base64!"},
        {"kind": "file", "name": "notes.md", "mime": "", "text": "hello\nwörld\n"},
        {"kind": "video", "name": "clip", "mime": "video/webm", "file_path": str(video), "size_bytes": 3, "transcript": "hi"},
        {"kind": "video", "name": "take.MOV", "mime": "video/quicktime", "file_path": str(video), "size_bytes": 3},
        {"kind": "audio", "name": "x.mp3"},
    ]


def test_persist_and_hydrate_match(rust_store, owned, tmp_path) -> None:
    from backend.agent.message_attachment import MessageAttachment
    from frontend.ui_web.chats.store import get_conversations_dir

    video = tmp_path / "src.mp4"
    video.write_bytes(b"vid")
    convs = get_conversations_dir(create=True)
    ours = _rs(rust_store, "persist", conv_id="rs1", ts=1700000000.123, attachments=_atts(video))
    theirs = owned.persist_message_attachments("py1", 1700000000.123, [MessageAttachment(**a) for a in _atts(video)], convs)
    assert ours == {"rows": list(theirs), "failed": theirs.failed, "line": "Could not attach: broken.png"}
    assert ours["failed"] == ["broken.png"]
    for conv in ("rs1", "py1"):
        assert sorted(p.name for p in (convs / conv / "attachments").iterdir()) == sorted(Path(r["path"]).name for r in ours["rows"])

    frames_dir = convs / "rs1" / "attachments"
    (frames_dir / "f1.png").write_bytes(PNG)
    rows = ours["rows"] + [
        {"kind": "video", "name": "v", "path": ours["rows"][2]["path"], "frames": [{"path": "attachments/f1.png", "t": 1}, {"t": 2}, "x"]},
        {"kind": "image", "name": "gone.png", "path": "attachments/gone.png"},
        {"kind": "image", "name": ".env", "path": ours["rows"][0]["path"]},
        {"kind": "file", "name": "n", "path": ""},
        {"generated": "missing.png"},
        "not a dict",
    ]
    for raw in rows:
        for display in (False, True):
            got = _rs(rust_store, "hydrate", raw=raw, conv_id="rs1", display=display)
            want = owned.hydrate_attachment_dict(raw, "rs1", convs, display=display) if isinstance(raw, dict) else raw
            assert got == want, (raw, display)
    hidden = _rs(rust_store, "hydrate", raw=ours["rows"][0], conv_id="rs1", display=True, may_open=False)
    assert hidden == {"kind": "ignored", "name": "Shot 1.png"}


def test_chat_attachment_route(rust_store, owned) -> None:
    from frontend.ui_web.chats.store import get_conversations_dir

    folder = get_conversations_dir(create=True) / "c1" / "attachments"
    folder.mkdir(parents=True)
    (folder / "pic.png").write_bytes(PNG)
    (folder / "notes.txt").write_text("x")
    for conv, name in [("c1", "pic.png"), ("c1", "notes.txt"), ("c1", "nope.png"), ("../c1", "pic.png"), ("c1", "../c1/pic.png"), ("", "pic.png"), ("c 1", "pic.png")]:
        ours = _rs(rust_store, "resolve_chat", conv_id=conv, name=name)
        assert ours == _err(lambda: owned.resolve_chat_attachment_path(conv, name)), (conv, name)
    assert _rs(rust_store, "resolve_chat", conv_id="c1", name="pic.png", may_open=False) == {"error": "Invalid attachment"}


def test_save_chat_file(rust_store, owned) -> None:
    from backend.workspace.ai_ignore import DENIED
    from frontend.ui_web.chats.store import get_conversations_dir

    ours = _rs(rust_store, "save_file", conv_id="c2", name="Ünï code.txt", raw_b64=base64.b64encode(b"abc").decode())
    path = Path(ours.pop("path"))
    assert ours == {"ok": True, "name": "Ünï code.txt", "size_bytes": 3}
    assert path.parent == get_conversations_dir() / "c2" / "attachments" and path.name.endswith("_Uni_code.txt")
    assert path.read_bytes() == b"abc"
    for conv, name, error in [("bad id!", "a.txt", "No chat to save the file in."), ("c2", ".env", DENIED)]:
        assert _rs(rust_store, "save_file", conv_id=conv, name=name, raw_b64="") == {"ok": False, "error": error}


def test_tool_capture_route(rust_store) -> None:
    from frontend.ui_web import tool_captures as tc

    folder = tc.tool_captures_dir(for_write=True)
    (folder / "shot_1.png").write_bytes(PNG)
    (folder / "x.gif").write_bytes(b"g")
    stored = {"path": os.path.realpath(folder / "shot_1.png")}
    answers = {"shot_1.png": stored, "x.gif": {"error": "Invalid capture name"}, "missing.jpg": {"error": "Not a file"},
               "": {"error": "Invalid capture name"}}
    if sys.platform == "win32":
        answers["SHOT_1.PNG"] = stored  # Windows ignores case
    for name, answer in answers.items():
        assert _rs(rust_store, "resolve_capture", name=name) == answer, name
    for name in ("sub/shot_1.png", "..\\shot_1.png"):  # a folder is never followed
        assert _rs(rust_store, "resolve_capture", name=name) in (stored, {"error": "Invalid capture name"}), name


def test_project_media_routes(rust_store, tmp_path) -> None:
    root = Path(os.path.realpath(tmp_path / "proj"))
    (root / "art" / "tex").mkdir(parents=True)
    for rel in ["art/pic one.png", "art/model.fbx", "art/tex/t.png", "art/readme.txt", "art/song.mp3"]:
        (root / rel).write_bytes(b"x")

    def at(rel: str) -> dict:
        return {"path": str(root / rel)}

    for token, answer in {
        "art%2Fpic%20one.png": at("art/pic one.png"), "art/model.fbx": at("art/model.fbx"), "art/song.mp3": at("art/song.mp3"),
        "art/readme.txt": {"error": "Not a media file"}, "art/none.png": {"error": "Not a file"},
        "": {"error": "Empty media token"}, "%20": {"error": "Empty media token"},
        "..%2F..%2Fx.png": {"error": "Path escapes project root: ../../x.png"},
    }.items():
        assert _rs(rust_store, "project_media", root=str(root), token=token) == answer, token
    invalid = {"error": "Invalid model file path"}
    for d, n, answer in [
        ("art", "model.fbx", at("art/model.fbx")), ("art%2Ftex", "t.png", at("art/tex/t.png")),
        ("art%2F", "tex%2Ft.png", invalid), ("art", "..", invalid), ("", "x", invalid),
        ("art", "tex", {"error": "Not a file"}), ("art", "missing.png", {"error": "Not a file"}),
    ]:
        assert _rs(rust_store, "model_file", root=str(root), dir=d, name=n) == answer, (d, n)

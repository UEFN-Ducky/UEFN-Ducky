"""Generated media (``files/generated_media.rs``, through ``/__rs/files/generated_media``):
both backends share the temp app data folder, so what one saves the other lists, and the
names, rows, references and hydrated cards match ``generated_images.py``."""

from __future__ import annotations

import base64
import re
from pathlib import Path
from typing import Any

PNG = b"\x89PNG\r\n\x1a\nfake"


def _rs(rust: Any, what: str, **body: Any) -> Any:
    status, out = rust.request("/__rs/files/generated_media", {"what": what, **body})
    assert status == 200, out
    return out


def _save(rust: Any, raw: bytes, **meta: Any) -> dict:
    return _rs(rust, "save", raw_b64=base64.b64encode(raw).decode(), **meta)


def test_names_and_kinds(rust_store) -> None:
    from frontend.ui_web import generated_images as gi

    for name in ["a.png", "B.JPEG", "c.webp", "d.mp4", "e.MOV", "f.mp3", "g.m4a", "h.html", "i.txt", "noext", ""]:
        assert _rs(rust_store, "kind", name=name) == gi.media_kind(name), name
    for tool in ["openai.image", "meshy_text_to_image", "x.image", "a_to_image_b", "my_generate_image", "meshy_rig", ""]:
        assert _rs(rust_store, "is_image_tool", name=tool) == gi.is_image_tool(tool), tool


def test_saved_media_lists_and_hydrates_alike(rust_store, monkeypatch) -> None:
    from frontend import settings
    from frontend.ui_web import generated_images as gi

    # Python's port is set once per process and an earlier test can move it; Rust's backend uses the default pair.
    monkeypatch.setattr(settings, "PANEL_LISTENER_PORT", 4200)

    assert _rs(rust_store, "list") == gi.list_generated_images() == []
    first = _save(rust_store, PNG, prompt="a cät", gateway="openai.image", model="m1", filename="dir/a.png", mime="image/png", conv_id="c1")
    assert first["ok"] and first["name"] == "a.png" and first["media_url"] == gi.build_generated_image_url("a.png")
    assert Path(first["path"]).parent == gi.generated_images_dir()
    again = _save(rust_store, PNG, filename="a.png", mime="image/png", conv_id="c2")
    assert re.fullmatch(r"a_[0-9a-f]{8}\.png", again["name"]), again
    bad = _save(rust_store, b"vid", filename="bad name.mp4", mime="video/mp4; codecs=x", conv_id="c1")
    assert re.fullmatch(r"gen_\d+_[0-9a-f]{8}\.mp4", bad["name"]) and bad["kind"] == "video"
    assert _save(rust_store, b"", conv_id="c1") == {"ok": False, "error": "empty image"}
    gi.save_generated_image(b"snd", filename="s.wav", mime="audio/wav", conv_id="c1")  # Python's row first now

    assert _rs(rust_store, "list") == gi.list_generated_images()
    assert [r["name"] for r in gi.list_generated_images()][0] == "s.wav"
    for conv, since in [("c1", 0), ("c2", 0), ("c1", 9e12), ("", 0)]:
        assert _rs(rust_store, "turn", conv_id=conv, since=since) == gi.turn_attachments(conv, since)
    for raw in [{"generated": "a.png", "name": "a.png"}, {"generated": bad["name"]}, {"generated": "s.wav"},
                {"generated": "missing.png"}, {"generated": "../x.png"}, {"kind": "image"}]:
        assert _rs(rust_store, "hydrate", raw=raw) == gi.hydrate_generated(raw), raw
    for name in ["a.png", "missing.png", "bad name.png", "index.json"]:
        try:
            theirs: dict = {"path": str(gi.resolve_generated_image_path(name))}
        except (ValueError, OSError) as exc:
            theirs = {"error": str(exc)}
        assert _rs(rust_store, "resolve", name=name) == theirs, name


def _shape(rows: list[dict]) -> list[tuple]:
    return [(r.get("kind"), r.get("gateway"), r.get("prompt"), r.get("conv_id"), r.get("mime"), r.get("bytes"), r.get("model")) for r in rows]


def test_a_tool_s_media_is_kept_for_its_chat(rust_store, tmp_path) -> None:
    from frontend.ui_web import generated_images as gi

    files = tmp_path / "made"
    files.mkdir()
    for name, data in [("x.png", PNG), ("clip.mp4", b"v"), ("scene.motion.html", b"<html>"), ("report.html", b"<p>")]:
        (files / name).write_bytes(data)
    cases = [
        ("openai.image", {"downloaded": [str(files / "x.png")], "data": {"path": str(files / "clip.mp4"), "model": "m"}, "prompt": "p"}, "c9"),
        ("any_tool", {"output_path": str(files / "scene.motion.html"), "file": str(files / "report.html")}, "c9"),
        ("any_tool", {"path": str(files / "x.png")}, "c9"),
        ("google.image", '{"data_base64": "' + base64.b64encode(PNG).decode() + '", "mime": "image/webp", "revised_prompt": "r"}', "c9"),
        ("openai.image", {"path": str(files / "x.png")}, ""),
        ("openai.image", "not json", "c9"),
    ]
    for tool, result, conv in cases:
        ours = _rs(rust_store, "note", tool=tool, result=result, conv_id=conv)
        theirs = gi.note_tool_images(tool, result, conv_id=conv) if conv else []
        assert _shape(ours) == _shape(theirs), (tool, ours, theirs)

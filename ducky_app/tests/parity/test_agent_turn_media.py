"""What a model sees of attachments: both backends build the same Anthropic, OpenAI and
Gemini content, paste or save attached files the same way, and pick up the same capture
PNGs."""

from __future__ import annotations

import base64
import json

from backend.agent import attached_files, capture_vision, multimodal_content
from backend.agent.message_attachment import MessageAttachment

_BLOB = "QUJD" * 120  # 480 base64 chars


def _att(d: dict) -> MessageAttachment:
    d = dict(d)
    d["frames"] = [(p, t) for p, t in d.get("frames", [])]
    return MessageAttachment(**d)


def _gemini(parts) -> list:
    out = []
    for p in parts:
        if p.text is not None:
            out.append({"text": p.text})
        else:
            out.append({"inline_data": {"mime_type": p.inline_data.mime_type, "data": base64.b64encode(p.inline_data.data).decode("ascii")}})
    return out


def test_media_parts_match(rust_store, tmp_path) -> None:
    frame = tmp_path / "f1.jpg"
    frame.write_bytes(b"\xff\xd8jpeg")
    png = tmp_path / "shot.png"
    png.write_bytes(b"\x89PNGdata")
    pop = tmp_path / "pop 2.png"
    pop.write_bytes(b"\x89PNGpop")
    (tmp_path / "empty.png").write_bytes(b"")
    content = [
        {"text": "plain", "attachments": []},
        {"text": "files only", "attachments": [{"kind": "file", "name": "a.txt", "text": "x"}, {"kind": "image", "name": "nopix"}]},
        {"text": "", "attachments": [{"kind": "image", "name": "i", "mime": "image/webp", "data_base64": "QUJD"}, {"kind": "image", "name": "j", "data_base64": "QUJD"}]},
        {"text": "watch", "attachments": [
            {"kind": "video", "name": "clip", "file_path": "C:/v/clip.mp4", "frames": [[str(frame), 75.6], [str(tmp_path / "gone.jpg"), 3]], "transcript": "hello"},
            {"kind": "video", "name": "old", "file_path": "C:/v/old.mp4", "omitted": True},
            {"kind": "video", "name": "noframes", "file_path": "C:/v/n.mp4"},
            {"kind": "video", "name": "nofile"},
        ]},
    ]
    long_line = "y" * 2500
    files = [
        ["a.txt", "short", 100, "", ""],
        ["b.txt", "word " * 200, 0, "C:\\s\\b.txt", ""],
        ["c.txt", f"data:image/png;base64,{_BLOB} end", 1000, "C:\\s\\c.txt", ""],
        ["d.md", "# Top\n## Mid\n#### deep\n<H3 id=x>Tag <i>it</i></h3>\n<h1>open\n" + "body line\n" * 400, 50, "C:\\s\\d.md", "C:\\s\\d.md.readable.txt"],
        ["e.min.js", f"{long_line}\n{_BLOB}\n" + "z\n" * 200, 20, "C:/s/e.min.js", "C:/s/e.min.js.readable.txt"],
        ["f.txt", "é" * 3000, 10, "C:/s/f.txt", ""],
    ]
    captures = [
        ["take_high_res_screenshot", json.dumps({"ok": True, "path": str(png)})],
        ["uefn_popups", "json\n" + json.dumps({"popups": [{"path": str(pop)}, {"path": str(tmp_path / "empty.png")}, "x"], "path": ""})],
        ["fortnite_client_move", {"files": [{"path": str(png)}, {"path": str(pop)}]}],
        ["not_a_capture", json.dumps({"path": str(png)})],
        ["uefn_window_capture", "not json"],
        ["uefn_window_capture", "[1, 2]"],
    ]
    texts = ["", "plain", f"a {_BLOB} b {_BLOB}==", "q" * 1000, "q" * 1001 + "\n" + "r" * 2000, f"data:font/woff2;base64,{_BLOB}"]
    windows = [0, -5, 50_000, 79_999, 1_000_000]
    status, ours = rust_store.request("/__rs/agent/turn/media", {
        "content": content, "files": files, "captures": captures, "texts": texts, "windows": windows,
    })
    assert status == 200, ours
    for case, got in zip(content, ours["content"]):
        atts = [_att(a) for a in case["attachments"]]
        assert got["anthropic"] == multimodal_content.build_anthropic_user_content(case["text"], atts)
        assert got["openai"] == multimodal_content.build_openai_user_content(case["text"], atts)
        assert got["gemini"] == _gemini(multimodal_content.build_gemini_user_parts(case["text"], atts))

    def count(text: str) -> int:
        return len(text) // 4

    assert ours["files"] == [list(attached_files.file_block(n, t, count_tokens=count, budget=b, saved_path=s, readable_path=r))
                             for n, t, b, s, r in files]
    want = []
    for tool, data in captures:
        atts = capture_vision.vision_attachments_from_capture_result(tool, data)
        want.append([{"kind": a.kind, "name": a.name, "mime": a.mime, "data_base64": a.data_base64} for a in atts])
    assert ours["captures"] == want
    assert ours["stripped"] == [list(attached_files.strip_embedded_data(t)) for t in texts]
    assert ours["readable"] == [attached_files.readable_text(t) for t in texts]
    assert ours["needed"] == [attached_files.readable_copy_needed(t) for t in texts]
    assert ours["budgets"] == [attached_files.inline_token_budget(w) for w in windows]

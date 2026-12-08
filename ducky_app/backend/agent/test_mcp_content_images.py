"""MCP image content blocks (e.g. Epic Canvas GetCardImages) are saved under tool_captures."""

from __future__ import annotations

import base64
from pathlib import Path
from types import SimpleNamespace

from backend.agent.mcp_content import (
    format_saved_mcp_images,
    mcp_content_to_text,
    save_mcp_images,
)

# Valid 1x1 transparent PNG.
_TINY_PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
)


def test_save_mcp_images_writes_dict_and_object_blocks_with_uri(monkeypatch, tmp_path: Path) -> None:
    from frontend.ui_web import tool_captures

    captures_dir = tmp_path / "tool_captures"
    monkeypatch.setattr(tool_captures, "tool_captures_dir", lambda *, for_write=False: (captures_dir.mkdir(parents=True, exist_ok=True) if for_write else None) or captures_dir)
    monkeypatch.setattr(tool_captures, "_use_db", lambda: False)

    b64 = base64.b64encode(_TINY_PNG).decode("ascii")
    blocks = [
        {"type": "text", "text": '[{"label": "Output", "uri": "canvas://img/1"}]'},
        {"type": "image", "data": b64, "mimeType": "image/png", "_meta": {"uri": "canvas://img/1"}},
        SimpleNamespace(type="image", data=b64, mimeType="image/jpeg", meta={"uri": "canvas://img/2"}),
        {"type": "image", "data": "not-valid-base64!!!", "mimeType": "image/png"},
    ]

    assert mcp_content_to_text(blocks) == '[{"label": "Output", "uri": "canvas://img/1"}]'
    saved = save_mcp_images(blocks, prefix="unreal_call_tool")
    assert len(saved) == 2
    assert saved[0]["uri"] == "canvas://img/1"
    assert saved[0]["path"].endswith(".png")
    assert Path(saved[0]["path"]).read_bytes() == _TINY_PNG
    assert saved[1]["uri"] == "canvas://img/2"
    assert saved[1]["path"].endswith(".jpg")
    assert Path(saved[1]["path"]).read_bytes() == _TINY_PNG

    footer = format_saved_mcp_images(saved)
    assert "[Saved MCP images — open with view_image(path):]" in footer
    assert f"- {saved[0]['path']} (uri: canvas://img/1)" in footer
    assert f"- {saved[1]['path']} (uri: canvas://img/2)" in footer

"""Normalize MCP / FastMCP call_tool return values to plain text."""

from __future__ import annotations

import base64
import json
from typing import Any

_MAX_MCP_IMAGE_BYTES = 20 * 1024 * 1024
_MIME_TO_EXT = {
    "image/png": ".png",
    "image/jpeg": ".jpg",
    "image/jpg": ".jpg",
    "image/webp": ".webp",
    "image/gif": ".gif",
}


def _block_field(block: Any, key: str) -> Any:
    if isinstance(block, dict):
        return block.get(key)
    return getattr(block, key, None)


def _block_uri(block: Any) -> str:
    meta = _block_field(block, "_meta") or _block_field(block, "meta")
    if isinstance(meta, dict):
        uri = meta.get("uri")
        if isinstance(uri, str) and uri.strip():
            return uri.strip()
    if hasattr(block, "model_dump"):
        try:
            dumped = block.model_dump(by_alias=True)
            if isinstance(dumped, dict):
                dumped_meta = dumped.get("_meta") or dumped.get("meta")
                if isinstance(dumped_meta, dict) and isinstance(dumped_meta.get("uri"), str):
                    return dumped_meta["uri"].strip()
        except Exception:  # noqa: BLE001
            pass
    return ""


def save_mcp_images(blocks: Any, *, prefix: str = "mcp_image") -> list[dict[str, str]]:
    """Save MCP ``type == 'image'`` content blocks under Ducky's ``tool_captures`` folder so
    agents can inspect them with ``view_image(path)`` (e.g. Epic Canvas GetCardImages)."""
    if isinstance(blocks, tuple) and len(blocks) >= 1 and isinstance(blocks[0], (list, tuple)):
        blocks = blocks[0]
    if not isinstance(blocks, (list, tuple)):
        return []
    saved: list[dict[str, str]] = []
    for block in blocks:
        if _block_field(block, "type") != "image":
            continue
        raw_b64 = _block_field(block, "data")
        if not isinstance(raw_b64, str) or not raw_b64.strip():
            continue
        try:
            raw = base64.b64decode(raw_b64, validate=False)
        except Exception:  # noqa: BLE001
            continue
        if not raw or len(raw) > _MAX_MCP_IMAGE_BYTES:
            continue
        mime = str(_block_field(block, "mimeType") or "image/png").split(";", 1)[0].strip().lower()
        ext = _MIME_TO_EXT.get(mime, ".png")
        try:
            from frontend.ui_web.tool_captures import save_tool_capture_bytes

            meta = save_tool_capture_bytes(raw, ext=ext, prefix=prefix)
        except Exception:  # noqa: BLE001
            continue
        path = str(meta.get("path") or "").replace("\\", "/")
        if not path:
            continue
        entry: dict[str, str] = {"path": path, "mimeType": mime or "image/png"}
        uri = _block_uri(block)
        if uri:
            entry["uri"] = uri
        saved.append(entry)
    return saved


def format_saved_mcp_images(saved: list[dict[str, str]]) -> str:
    """Compact footer listing saved MCP image paths for ``view_image``."""
    if not saved:
        return ""
    lines = ["[Saved MCP images — open with view_image(path):]"]
    for item in saved:
        uri = item.get("uri") or ""
        suffix = f" (uri: {uri})" if uri else ""
        lines.append(f"- {item['path']}{suffix}")
    return "\n".join(lines)


def mcp_content_to_text(blocks: Any) -> str:
    if isinstance(blocks, str):
        return blocks
    # FastMCP call_tool returns (content_blocks, meta_dict) — use blocks only.
    if isinstance(blocks, tuple) and len(blocks) >= 1:
        head = blocks[0]
        if isinstance(head, (list, tuple)):
            return mcp_content_to_text(head)
        if isinstance(head, str):
            return head
    if isinstance(blocks, dict):
        if "result" in blocks:
            return mcp_content_to_text(blocks["result"])
        return json.dumps(blocks, ensure_ascii=False)
    parts: list[str] = []
    if isinstance(blocks, (list, tuple)):
        for block in blocks:
            # Skip image/audio content — vision is attached separately; never
            # stringify base64 blobs into the tool-result text envelope.
            btype = getattr(block, "type", None) or (
                block.get("type") if isinstance(block, dict) else None
            )
            if btype in ("image", "audio", "resource"):
                continue
            if hasattr(block, "text") and getattr(block, "type", "text") in (None, "text"):
                parts.append(str(block.text))
            elif isinstance(block, dict) and block.get("type") == "text":
                parts.append(str(block.get("text", "")))
            elif isinstance(block, (list, tuple)):
                nested = mcp_content_to_text(block)
                if nested:
                    parts.append(nested)
            elif isinstance(block, dict):
                continue
            elif hasattr(block, "text"):
                parts.append(str(block.text))
            else:
                # Avoid dumping ImageContent/AudioContent reprs into the LLM.
                continue
    return "\n".join(parts) if parts else ("" if isinstance(blocks, (list, tuple)) else str(blocks))

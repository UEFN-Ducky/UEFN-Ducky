"""One chat's own setup: create it (and the first-run welcome ducky), its ducky config,
skills, style, mute flag and files, the ducky catalog and custom Verse templates."""

from __future__ import annotations

from typing import Any

import frontend.ui_web.panel_api as _pa


def _conversation_row(conv: Any) -> dict[str, Any]:
    return {
        "id": conv.id,
        "title": conv.title,
        "ducky_style": conv.ducky_style,
        "ducky_name": conv.ducky_name or "",
        "profile_id": getattr(conv, "profile_id", None) or "",
        "ducky_personality": conv.ducky_personality,
        "tts_voice": getattr(conv, "tts_voice", None) or "",
        "tts_speed": float(getattr(conv, "tts_speed", 0) or 0.0),
        "thinking_effort": getattr(conv, "thinking_effort", None) or "",
        "file_path": conv.file_path,
        "model": conv.model or "",
        "provider": conv.provider or "",
        "coding_agent": getattr(conv, "coding_agent", None) or "ducky",
    }


def set_muted(self, conv_id: str, muted: bool) -> dict[str, Any]:
    """Mute or unmute a chat or a group hub. Only stores the flag: its agent keeps running."""
    cid = (conv_id or "").strip()
    conv = _pa.load_conversation(cid)
    if conv is None:
        return {"ok": False, "error": "Conversation not found"}
    conv.muted = bool(muted)
    _pa.save_conversation(conv)
    _pa.notify_chats_changed(conv.id, conv.title, conv.folder_id, open_tab=False)
    return {"ok": True, "id": conv.id, "muted": conv.muted, "is_group": bool(getattr(conv, "is_group", False))}



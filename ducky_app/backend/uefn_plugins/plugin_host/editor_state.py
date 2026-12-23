"""A Verse editor tab's last state (cursor, selection, vim mode), as the window reported it
to Ducky-Backend: what ``backend.plugin_api.get_state`` answers plugins (the Vim plugin's
``workspace_editor_get_state``). The window reports to Rust, so this host keeps no copy."""

from __future__ import annotations

from typing import Any

from . import rust


def get_state(relative_path: str) -> dict[str, Any] | None:
    """The tab's state; None when no editor reported one, or Ducky-Backend can't be reached."""
    if not str(relative_path or "").strip():
        return None
    try:
        state = rust.call("get_editor_state", {"relative_path": str(relative_path)}, timeout=5)
    except (RuntimeError, OSError, ValueError):
        return None
    return dict(state) if isinstance(state, dict) and state else None

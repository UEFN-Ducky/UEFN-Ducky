"""A plugin's ``contributes.ui.panels`` rows, read while the host loads it (moved from
``webview.py``, which serves the pages and still re-exports these two names)."""

from __future__ import annotations

import re
from pathlib import Path
from typing import Any

_PANEL_ID_RE = re.compile(r"^[a-z][a-z0-9_-]{0,63}$")


def sanitize_entry(entry: str, plugin_root: Path) -> str | None:
    """Return a jail-safe relative entry path, or None if hostile / missing.

    Rejects absolute paths, ``..`` segments, and paths that escape ``plugin_root``.
    The file must exist under the plugin directory.
    """
    raw = (entry or "").strip().replace("\\", "/")
    if not raw or raw.startswith("/") or raw.startswith("~"):
        return None
    parts = [p for p in raw.split("/") if p and p != "."]
    if not parts or any(p == ".." for p in parts):
        return None
    rel = "/".join(parts)
    try:
        resolved = (plugin_root / rel).resolve()
        resolved.relative_to(plugin_root.resolve())
    except (OSError, ValueError):
        return None
    if not resolved.is_file():
        return None
    return rel


def merge_ui_panels(
    contributes: dict[str, Any],
    plugin_id: str,
    plugin_root: Path,
    *,
    version: int | str | None = None,
) -> list[dict[str, Any]]:
    """Parse ``contributes.ui.panels`` into contribution rows (empty if none/invalid)."""
    from backend.uefn_plugins.plugin_version import format_plugin_version

    # Each install writes plugin.json again: an open page of a draft installed again under the
    # same version loads its new files by this.
    try:
        build = str((plugin_root / "plugin.json").stat().st_mtime_ns)
    except OSError:
        build = ""
    raw = contributes.get("ui.panels") or contributes.get("ui_panels") or []
    if not isinstance(raw, list):
        return []
    out: list[dict[str, Any]] = []
    for item in raw:
        if not isinstance(item, dict):
            continue
        panel_id = str(item.get("id") or "").strip().lower()
        if not _PANEL_ID_RE.match(panel_id):
            continue
        entry = sanitize_entry(str(item.get("entry") or "ui/index.html"), plugin_root)
        if not entry:
            continue
        row: dict[str, Any] = {
            "id": panel_id,
            "title": str(item.get("title") or panel_id),
            "icon": str(item.get("icon") or "duck"),
            "entry": entry,
            "plugin_id": plugin_id,
        }
        if version is not None:
            row["version"] = format_plugin_version(version)
        if build:
            row["build"] = build
        out.append(row)
    return out

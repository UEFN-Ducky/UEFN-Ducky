"""Loopback URLs for tool screenshots — keep base64 out of MCP / agent context.

HARD: never write captures into the UEFN project folder. AppData only
(%LOCALAPPDATA%/UEFN-Ducky/tool_captures). Project-side Ducky storage is
``.ducky/**`` only.
"""

from __future__ import annotations

import re
import time
import uuid
from pathlib import Path

from frontend.app_paths import resolve_app_data_dir
from frontend.ui_web.panel_bind import panel_port

_TOOL_CAPTURE_RE = re.compile(r"^tool-captures/([A-Za-z0-9._-]+\.(?:png|jpe?g|webp))$", re.IGNORECASE)
_MAX_KEEP = 40


def tool_captures_dir(*, for_write: bool = False) -> Path:
    path = resolve_app_data_dir(for_write=for_write) / "tool_captures"
    if for_write:
        path.mkdir(parents=True, exist_ok=True)
    return path


def tool_captures_re() -> re.Pattern[str]:
    return _TOOL_CAPTURE_RE


def build_tool_capture_url(filename: str) -> str:
    from frontend.ui_web.media_sign import signed_path

    name = Path(filename).name
    return f"http://127.0.0.1:{panel_port()}{signed_path('tool-captures', name, name)}"


def resolve_tool_capture_path(filename: str) -> Path:
    name = Path(filename or "").name
    if not name or name != (filename or "").replace("\\", "/").rsplit("/", 1)[-1]:
        raise ValueError("Invalid capture name")
    if not _TOOL_CAPTURE_RE.match(f"tool-captures/{name}"):
        raise ValueError("Invalid capture name")
    target = (tool_captures_dir() / name).resolve()
    root = tool_captures_dir().resolve()
    try:
        target.relative_to(root)
    except ValueError as exc:
        raise ValueError("Path escapes tool captures") from exc
    if not target.is_file():
        raise ValueError("Not a file")
    return target


def _use_db() -> bool:
    from backend.store.switch import use_db

    return use_db("captures")


def _rows():
    from backend.store.importers import phase6
    from backend.store.repos import misc

    phase6.ensure("captures")
    return misc


def _prune_old_captures(directory: Path) -> None:
    if _use_db():
        # Prune by row: files the index never saw (dropped there by hand) are removed
        # too, which the old prefix-only glob never did (803 MB on one machine).
        rows = _rows()
        for name in rows.capture_prune(_MAX_KEEP):
            try:
                (directory / name).unlink()
            except OSError:
                pass
        known = rows.capture_names()
        for f in directory.glob("*.*"):
            if f.name not in known and f.is_file():
                try:
                    f.unlink()
                except OSError:
                    pass
        return
    files = sorted(directory.glob("*.*"), key=lambda p: p.stat().st_mtime, reverse=True)
    for stale in files[_MAX_KEEP:]:
        try:
            stale.unlink()
        except OSError:
            pass


def _record_capture(name: str, prefix: str, nbytes: int) -> None:
    if _use_db():
        try:
            _rows().capture_add(name, prefix=prefix, nbytes=nbytes)
        except Exception:  # noqa: BLE001 — never fail a screenshot over bookkeeping
            pass


def _safe_capture_prefix(prefix: str) -> str:
    return re.sub(r"[^A-Za-z0-9_-]+", "_", (prefix or "capture").strip())[:40] or "capture"


def copy_png_to_ducky_captures(raw: bytes, *, prefix: str = "capture", filename: str = "") -> str:
    """Write PNG under AppData tool_captures (never the UEFN project folder).

    Name kept for callers; historically mirrored to Saved/DuckyCaptures — that
    is forbidden now (project storage = ``.ducky/**`` only).
    """
    if not raw:
        return ""
    try:
        dest_dir = tool_captures_dir(for_write=True)
        if filename:
            name = Path(filename).name
        else:
            name = f"{_safe_capture_prefix(prefix)}_{int(time.time())}_{uuid.uuid4().hex[:8]}.png"
        dest = dest_dir / name
        dest.write_bytes(raw)
        _prune_old_captures(dest_dir)
        return str(dest)
    except Exception:
        return ""


_CAPTURE_EXTS = frozenset({".png", ".jpg", ".jpeg", ".webp", ".gif"})


def save_tool_capture_bytes(raw: bytes, *, ext: str = ".png", prefix: str = "capture") -> dict[str, object]:
    """Persist image bytes under AppData tool_captures; return short metadata (no base64)."""
    clean_ext = ext.lower() if ext.lower() in _CAPTURE_EXTS else ".png"
    directory = tool_captures_dir(for_write=True)
    safe_prefix = _safe_capture_prefix(prefix)
    name = f"{safe_prefix}_{int(time.time())}_{uuid.uuid4().hex[:8]}{clean_ext}"
    path = directory / name
    path.write_bytes(raw)
    _record_capture(name, safe_prefix, len(raw))
    _prune_old_captures(directory)
    return {
        "path": str(path),
        "filename": name,
        "media_url": build_tool_capture_url(name),
        "bytes": len(raw),
        "format": clean_ext.lstrip("."),
    }


def save_tool_capture_png(raw: bytes, *, prefix: str = "capture") -> dict[str, object]:
    """Persist PNG bytes under AppData; return short metadata (no base64)."""
    return save_tool_capture_bytes(raw, ext=".png", prefix=prefix)


def save_capture_for_agents(raw: bytes, *, prefix: str = "capture", conv_id: str = "") -> dict[str, object]:
    """Save a Ducky screenshot in the active chat folder. Never Temp, tool_captures, or the project."""
    from frontend.ui_web.conversation_attachments import save_chat_screenshot

    return save_chat_screenshot(raw, prefix=prefix, conv_id=conv_id)

"""The app icon as a multi-size ``.ico``, for the builds (the launcher draws the tray itself)."""

from __future__ import annotations

from pathlib import Path
from typing import Literal

ConnectionIcon = Literal["online", "wedged", "offline"]

_STATUS_PNG: dict[ConnectionIcon, str] = {
    "online": "OnlineMCPIcon.png",
    "wedged": "WedgedMCPIcon.png",
    "offline": "OfflineMCPIcon.png",
}

_STATUS_ALIASES: dict[str, ConnectionIcon] = {
    "ok": "online",
    "partial": "wedged",
    "offline": "offline",
    "idle": "offline",
}

_ICO_SIZES = (16, 32, 48, 64, 128, 256)


def open_png(path: Path):
    """Decode a PNG without Pillow's Image.init() codec sweep (AVIF/WebP/JPEG2000)."""
    from PIL.PngImagePlugin import PngImageFile

    img = PngImageFile(str(path))
    img.load()
    return img


def _normalize_mode(mode: str | ConnectionIcon) -> ConnectionIcon:
    if mode in _STATUS_PNG:
        return mode  # type: ignore[return-value]
    return _STATUS_ALIASES.get(mode, "offline")


def _ui_web_root() -> Path:
    return Path(__file__).resolve().parent / "ui_web" / "web"


def _png_search_dirs() -> list[Path]:
    dirs: list[Path] = []
    try:
        from frontend.bundle_root import is_packaged_runtime, packaged_data_root

        if is_packaged_runtime():
            root = packaged_data_root()
            if root:
                dirs.append(root / "frontend" / "ui_web" / "web" / "dist")
    except Exception:
        pass

    web = _ui_web_root()
    dirs.extend((web / "dist", web / "public"))
    return dirs


def resolve_status_png_path(mode: ConnectionIcon) -> Path | None:
    """Resolve bundled or dev PNG for a connection state."""
    mode = _normalize_mode(mode)
    name = _STATUS_PNG[mode]
    for directory in _png_search_dirs():
        candidate = directory / name
        if candidate.is_file():
            return candidate
    return None


def write_ico_from_png(dest: Path, png: Path) -> None:
    """Write multi-size ``.ico`` from a PNG source, preserving alpha transparency."""
    from PIL import Image

    src = open_png(png).convert("RGBA")
    images: list[Image.Image] = []
    for sz in _ICO_SIZES:
        images.append(src.resize((sz, sz), Image.Resampling.LANCZOS))
    images[-1].save(
        dest,
        format="ICO",
        sizes=[(sz, sz) for sz in _ICO_SIZES],
        append_images=images[:-1],
    )


def write_ico(path: Path, mode: ConnectionIcon = "online") -> None:
    """Write multi-size ``.ico`` for PyInstaller + Windows shell."""
    mode = _normalize_mode(mode)
    png = resolve_status_png_path(mode)
    if not png:
        raise FileNotFoundError(f"Missing PNG for connection mode: {mode}")
    write_ico_from_png(path, png)

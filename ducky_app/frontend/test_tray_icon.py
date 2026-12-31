"""Tray icon helpers — no GUI required."""

from __future__ import annotations

import sys
from pathlib import Path

from frontend.tray_icon import open_png, write_ico_from_png

LOGO = Path(__file__).resolve().parent / "ui_web" / "web" / "public" / "OnlineMCPIcon.png"


def test_open_png_skips_avif_codec() -> None:
    """PNG decode must not load Pillow's AVIF native codec."""
    for name in ("PIL.AvifImagePlugin", "PIL._avif"):
        sys.modules.pop(name, None)
    img = open_png(LOGO)
    assert img.size[0] > 0
    assert "PIL.AvifImagePlugin" not in sys.modules
    assert "PIL._avif" not in sys.modules


def test_the_app_icon_is_written_for_the_build(tmp_path: Path) -> None:
    """build_exes.py writes app_icon.ico with this on every system before it packs the app."""
    from PIL import Image

    write_ico_from_png(tmp_path / "app_icon.ico", LOGO)
    data = (tmp_path / "app_icon.ico").read_bytes()
    assert data[:4] == b"\x00\x00\x01\x00" and data[4] == 6, "an icon with all six sizes"
    assert Image.open(tmp_path / "app_icon.ico").size == (256, 256)

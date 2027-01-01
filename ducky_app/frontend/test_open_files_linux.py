"""Linux desktop glue: the packaged menu entry and icons."""
from __future__ import annotations

import shutil
import subprocess
from pathlib import Path

import pytest

PACKAGING = Path(__file__).resolve().parents[2] / "packaging" / "linux"


@pytest.mark.skipif(shutil.which("desktop-file-validate") is None, reason="desktop-file-utils not installed")
def test_desktop_file_validates():
    out = subprocess.run(["desktop-file-validate", str(PACKAGING / "uefn-ducky.desktop")],
                         capture_output=True, text=True)
    assert out.returncode == 0 and not out.stdout.strip(), out.stdout + out.stderr


def test_hicolor_icons_are_square_pngs():
    from PIL.PngImagePlugin import PngImageFile

    for size in (16, 32, 48, 64, 128, 256):
        icon = PACKAGING / "icons" / "hicolor" / f"{size}x{size}" / "apps" / "uefn-ducky.png"
        with PngImageFile(str(icon)) as png:
            assert png.size == (size, size)

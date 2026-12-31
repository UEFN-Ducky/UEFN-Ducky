"""Linux desktop glue: xdg-open, and the packaged menu entry and icons."""
from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from frontend import open_files


@pytest.fixture()
def linux(monkeypatch):
    monkeypatch.setattr(sys, "platform", "linux")
    started: list[list[str]] = []

    class FakePopen:
        def __init__(self, cmd, **kw):
            assert kw.get("start_new_session") is True  # never tied to Ducky's own session
            started.append(list(cmd))

    monkeypatch.setattr(open_files.shutil, "which", lambda name: f"/usr/bin/{name}")
    monkeypatch.setattr(open_files.subprocess, "Popen", FakePopen)
    return started


def test_a_link_opens_with_xdg_open(linux):
    assert open_files.open_url("https://uefnducky.org") is True
    assert linux == [["/usr/bin/xdg-open", "https://uefnducky.org"]]


def test_no_xdg_open_is_false(linux, monkeypatch):
    monkeypatch.setattr(open_files.shutil, "which", lambda name: None)
    assert open_files.open_url("https://x") is False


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


def test_gv_str():
    assert open_files.gv_str("it's \\ ok") == "'it\\'s \\\\ ok'"

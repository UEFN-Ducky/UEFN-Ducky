"""A release only ships a panel that matches its recovery archive."""
import zipfile

import pytest

from frontend.ui_web import panel_assets as pa


@pytest.fixture
def panel(tmp_path):
    root = tmp_path / "ui_web" / "web" / "dist"
    (root / "assets").mkdir(parents=True)
    (root / "index.html").write_text(
        '<script src="./assets/main.js"></script><link href="./assets/main.css">',
        encoding="utf-8",
    )
    (root / "assets" / "main.js").write_text("import('./lazy.js')", encoding="utf-8")
    (root / "assets" / "main.css").write_text("body{}", encoding="utf-8")
    (root / "assets" / "lazy.js").write_text("export default 42", encoding="utf-8")
    archive = root.parent.parent / "panel-dist.zip"
    pa.create_panel_archive(root, archive)
    return root, archive


def test_a_complete_panel_passes(panel):
    pa.verify_bundled_panel(*panel)


@pytest.mark.parametrize("missing", ["index.html", "assets/main.js", "assets/lazy.js"])
def test_a_missing_file_fails(panel, missing):
    root, archive = panel
    (root / missing).unlink()
    with pytest.raises((OSError, ValueError)):
        pa.verify_bundled_panel(root, archive)


def test_an_equal_size_corrupted_file_fails(panel):
    root, archive = panel
    path = root / "assets" / "main.js"
    path.write_bytes(b"x" * path.stat().st_size)
    with pytest.raises(ValueError, match="differs from its recovery archive"):
        pa.verify_bundled_panel(root, archive)


@pytest.mark.parametrize("name", ["../escape.js", "/absolute.js", "C:/escape.js", "..\\\\escape.js"])
def test_an_archive_cannot_name_a_file_outside_the_panel(panel, name):
    root, archive = panel
    with zipfile.ZipFile(archive, "a") as bundle:
        entry = zipfile.ZipInfo("placeholder.js")
        entry.filename = name
        bundle.writestr(entry, "untrusted")
    with pytest.raises(ValueError, match="Invalid panel archive"):
        pa.verify_bundled_panel(root, archive)

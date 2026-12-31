"""The panel's recovery archive: a build writes it and checks it. Ducky-Backend recovers from it."""
from __future__ import annotations

import zipfile
import zlib
from pathlib import Path, PurePosixPath


def create_panel_archive(dist: Path, archive: Path) -> None:
    from frontend.ui_web.panel_httpd import verify_panel_dist

    verify_panel_dist(dist)
    # Stored, not deflated: Setup's solid LZMA2 stream then finds these exact bytes
    # next to the installed panel and the copy costs ~0 MB of download (deflated it
    # cost ~5 MB). The copy still takes the panel's size on disk.
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_STORED) as bundle:
        for path in sorted(dist.rglob("*")):
            if path.is_file():
                bundle.write(path, path.relative_to(dist).as_posix())


def _entries(bundle: zipfile.ZipFile) -> list[zipfile.ZipInfo]:
    entries = bundle.infolist()
    names = set()
    for entry in entries:
        path = PurePosixPath(entry.filename)
        if (entry.is_dir() or path.is_absolute() or ".." in path.parts
                or "\\" in entry.filename or ":" in entry.filename
                or entry.filename in names
                or (entry.external_attr >> 16) & 0o170000 == 0o120000):
            raise ValueError(f"Invalid panel archive entry: {entry.filename}")
        names.add(entry.filename)
    if "index.html" not in names:
        raise ValueError("Panel recovery archive has no index.html")
    return entries


def _matches(root: Path, entries: list[zipfile.ZipInfo]) -> bool:
    for entry in entries:
        path = root / entry.filename
        try:
            if path.stat().st_size != entry.file_size:
                return False
            crc = 0
            with path.open("rb") as stream:
                for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                    crc = zlib.crc32(chunk, crc)
            if crc != entry.CRC:
                return False
        except OSError:
            return False
    return True


def verify_bundled_panel(root: Path, archive: Path) -> None:
    """Release gate: every installed file must match the recovery archive."""
    from frontend.ui_web.panel_httpd import verify_panel_dist

    verify_panel_dist(root)
    with zipfile.ZipFile(archive) as bundle:
        entries = _entries(bundle)
        if bundle.testzip() is not None or not _matches(root, entries):
            raise ValueError("Packaged panel differs from its recovery archive")

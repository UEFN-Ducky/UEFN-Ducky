"""The app folders under ``versions\\``: where unchanged files can be copied from, and the
leftovers to drop. Ducky-Backend downloads and stages an update (``api/update_stage.rs``).
"""

from __future__ import annotations

import sys
import time
from pathlib import Path

from frontend import __version__
from frontend.app_versions import (
    NEXT_DIR_NAME,
    PARTIAL_SUFFIX,
    PREVIOUS_DIR_NAME,
    STABLE_DIR_NAME,
    discard,
    folder_version,
    in_use,
    is_bad,
    is_ready,
    parse_version,
    ready_versions,
    stable_exe,
    versions_dir,
)

# Inside app.next.partial: the version that download is for (another one starts over).
PARTIAL_FOR = ".for"


def local_sources() -> list[Path]:
    """App folders on this PC to copy unchanged files from: the running one first."""
    seen: list[Path] = []
    for folder in (Path(sys.executable).parent, stable_exe().parent, *(f for _, f in ready_versions())):
        try:
            resolved = folder.resolve()
        except OSError:
            continue
        if resolved not in seen and (resolved / "UEFN-Ducky.exe").is_file():
            seen.append(resolved)
    return seen


def prune(running: str = __version__) -> list[str]:
    """Keep app, app.next while it is newer than the running version, its download, and
    app.previous while it is older (the rollback); drop everything else under versions\\
    (``app-<v>`` folders of 1.2.529 and older, a swap's leftovers). A folder a Ducky
    program still runs from is left for later."""
    root = versions_dir()
    mine = parse_version(running) or (0, 0, 0)

    def key(version: str) -> tuple[int, int, int]:
        return parse_version(version) or (0, 0, 0)

    removed: list[str] = []
    try:
        entries = list(root.iterdir())
    except OSError:
        return removed
    for entry in entries:
        name = entry.name
        if not entry.is_dir() or not name.startswith(STABLE_DIR_NAME) or name == STABLE_DIR_NAME:
            continue
        if name == NEXT_DIR_NAME:
            version = folder_version(entry)
            if key(version) > mine and not is_bad(version):
                continue
        elif name == NEXT_DIR_NAME + PARTIAL_SUFFIX:
            try:
                if key((entry / PARTIAL_FOR).read_text(encoding="utf-8").strip()) > mine:
                    continue
            except OSError:
                pass
        elif name.startswith(f"{STABLE_DIR_NAME}-") and not name.endswith(PARTIAL_SUFFIX):
            # 1.2.529 and older downloaded here: a newer one is still the update to move in.
            if key(folder_version(entry)) > mine and is_ready(entry) and not is_bad(folder_version(entry)):
                continue
        elif name == PREVIOUS_DIR_NAME:
            if (0, 0, 0) < key(folder_version(entry)) < mine:
                continue
        elif name.startswith(f"{STABLE_DIR_NAME}.new-"):
            try:
                if time.time() - entry.stat().st_mtime < 600:
                    continue  # another process may be swapping right now
            except OSError:
                continue
        if in_use(entry):
            continue
        discard(entry)
        if not entry.exists():
            removed.append(name)
    return removed

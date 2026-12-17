"""Fingerprint of the listener source tree, captured at import time.

``LOADED_STAMP`` describes the code that is actually RUNNING (computed when the
package is imported / re-imported by reload_listener). The MCP host computes the
same stamp over the AppData source tree on disk; a mismatch means "newer code is
deployed but not loaded" and triggers an automatic reload_listener. Keep the
algorithm in sync with ``frontend/deploy.py:listener_tree_stamp`` and
``bridge/deploy.rs:tree_stamp`` (all three share one test vector): if they disagree,
every check reloads the listener.
"""

from __future__ import annotations

import hashlib
import os
from pathlib import Path


def stamp_from_rows(rows: list[str]) -> str:
    """``"<file count>:<16 hex>"``: sha256 over the sorted ``path\\tsize\\tmtime_ms`` rows."""
    digest = hashlib.sha256("\n".join(sorted(rows)).encode("utf-8")).hexdigest()[:16]
    return f"{len(rows)}:{digest}"


def compute_stamp(root: Path) -> str:
    """Names, sizes and mtimes of every ``.py`` (skips __pycache__): a redeploy that keeps
    mtimes still changes a name or a size."""
    rows: list[str] = []
    try:
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = [d for d in dirnames if d != "__pycache__"]
            for name in filenames:
                if not name.endswith(".py"):
                    continue
                path = Path(dirpath) / name
                try:
                    st = path.stat()
                except OSError:
                    continue
                rows.append(f"{path.relative_to(root).as_posix()}\t{st.st_size}\t{st.st_mtime_ns // 1_000_000}")
    except OSError:
        pass
    return stamp_from_rows(rows)


_PACKAGE_ROOT = Path(__file__).resolve().parent

LOADED_STAMP = compute_stamp(_PACKAGE_ROOT)

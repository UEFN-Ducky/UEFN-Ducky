"""Remove the scratch folders killed test runs leave in the temp folder (pytest AppData roots,
end-to-end browser profiles)."""

from __future__ import annotations

import os
import shutil
import time
from pathlib import Path

__all__ = ["remove_tree_with_retry", "sweep_stale_temp_dirs"]

#: Support escape hatch.
DISABLE_ENV = "UEFN_DUCKY_NO_TEMP_SWEEP"


def _default_temp() -> str:
    import tempfile

    return tempfile.gettempdir()


def _dir_size(entry: Path) -> int:
    total = 0
    try:
        for path in entry.rglob("*"):
            try:
                if path.is_file():
                    total += path.stat().st_size
            except OSError:
                continue
    except OSError:
        return total
    return total


def sweep_stale_temp_dirs(
    prefix: str,
    *,
    temp_dir: str | os.PathLike[str] | None = None,
    min_age_s: float = 7200.0,
    budget_s: float = 10.0,
    now: float | None = None,
) -> tuple[int, int]:
    """Delete our own scratch directories left behind by crashed runs.

    For throwaway trees we create ourselves — pytest's isolated AppData, the
    end-to-end driver's browser profiles — where the only thing protecting a
    live one is age. A browser profile can be a third of a gigabyte, so a few
    crashed runs cost more disk than the app itself.

    Never raises, and only ever touches names starting with ``prefix``.
    """
    if os.environ.get(DISABLE_ENV, "").strip():
        return (0, 0)
    if budget_s <= 0 or not prefix:
        return (0, 0)
    root = Path(temp_dir) if temp_dir is not None else Path(_default_temp())
    deadline = time.monotonic() + budget_s
    clock = time.time() if now is None else now
    removed = 0
    freed = 0
    try:
        entries = sorted(root.iterdir())
    except OSError:
        return (0, 0)
    for entry in entries:
        if time.monotonic() >= deadline:
            break
        try:
            if not entry.name.startswith(prefix) or not entry.is_dir():
                continue
            if clock - entry.stat().st_mtime < min_age_s:
                continue
            size = _dir_size(entry)
            shutil.rmtree(entry, ignore_errors=True)
            if not entry.exists():
                removed += 1
                freed += size
        except OSError:
            continue
    return (removed, freed)


def remove_tree_with_retry(path: str | os.PathLike[str], *, attempts: int = 5, delay_s: float = 0.4) -> bool:
    """Delete a tree, retrying while a just-killed process releases its handles.

    A browser told to exit still holds its profile for a moment; a single
    ``rmtree(ignore_errors=True)`` silently leaves most of it behind.
    """
    target = Path(path)
    for attempt in range(max(1, attempts)):
        if not target.exists():
            return True
        shutil.rmtree(target, ignore_errors=True)
        if not target.exists():
            return True
        if attempt + 1 < attempts:
            time.sleep(delay_s)
    return not target.exists()

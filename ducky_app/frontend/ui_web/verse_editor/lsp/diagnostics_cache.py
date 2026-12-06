"""Per-project Verse diagnostics cache (memory + pruned disk).

Disk lives under %LOCALAPPDATA%/UEFN-Ducky/verse_diagnostics/<slug>/.ducky_verse_scan.json
so a restart can skip unchanged files. Ghost Problems from deleted files are avoided by:

- CACHE_VERSION bump (ignore old unpruned caches)
- prune_deleted() on every load / load_for_ui / save
- mtime+size fingerprints so edited files re-scan
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import threading
from pathlib import Path
from typing import Any

CACHE_VERSION = 3  # bump: v2 could persist false "0 errors" from empty pulls
CACHE_DIR_NAME = "verse_diagnostics"
CACHE_FILE_NAME = ".ducky_verse_scan.json"

_mem_lock = threading.Lock()
_MEM: dict[str, dict[str, Any]] = {}
# Disk-file fingerprint (mtime_ns, size) observed when _MEM was last loaded/saved —
# so an external clear/rescan (another process) is picked up instead of resurrecting
# poisoned RAM over a clean on-disk snapshot.
_MEM_DISK_FP: dict[str, tuple[int, int]] = {}
_legacy_purged = False


def _use_db() -> bool:
    from backend.store.switch import use_db

    return use_db("diagnostics")


def _rows():
    from backend.store.importers import phase6
    from backend.store.repos import misc

    phase6.ensure("verse_diagnostics")
    return misc


def _project_id(project_root: str) -> str:
    from frontend.ui_web.chats.store import project_slug

    return project_slug(project_root)


def _disk_fingerprint(project_root: str) -> tuple[int, int] | None:
    if _use_db():
        try:
            return _rows().diag_stamp(_project_id(project_root))
        except Exception:
            return None
    path = _disk_path(project_root)
    try:
        st = path.stat()
    except OSError:
        return None
    return int(st.st_mtime_ns), int(st.st_size)


def cache_enabled() -> bool:
    return True


def _norm_key(path: str) -> str:
    return path.strip().replace("\\", "/").lstrip("/").lower()


def _norm_root(project_root: str) -> str:
    return str(project_root or "").strip().replace("\\", "/").rstrip("/").lower()


def _cache_dir() -> Path:
    from frontend.settings import default_app_data_dir

    return default_app_data_dir() / CACHE_DIR_NAME


def _slug_for_root(project_root: str) -> str:
    return hashlib.sha256(_norm_root(project_root).encode("utf-8")).hexdigest()[:16]


def _disk_path(project_root: str) -> Path:
    return _cache_dir() / _slug_for_root(project_root) / CACHE_FILE_NAME


def purge_legacy_v1_caches() -> None:
    """Drop v1 on-disk caches once (they could keep ghost deleted-file errors)."""
    global _legacy_purged
    if _legacy_purged:
        return
    _legacy_purged = True
    root = _cache_dir()
    if not root.is_dir():
        return
    try:
        for path in root.rglob(CACHE_FILE_NAME):
            try:
                raw = json.loads(path.read_text(encoding="utf-8"))
            except Exception:
                path.unlink(missing_ok=True)
                continue
            if not isinstance(raw, dict) or int(raw.get("v") or 0) != CACHE_VERSION:
                path.unlink(missing_ok=True)
    except Exception:
        pass


def _empty() -> dict[str, Any]:
    return {"v": CACHE_VERSION, "files": {}}


def _read_disk(project_root: str) -> dict[str, Any] | None:
    if _use_db():
        try:
            files = _rows().diag_get(_project_id(project_root))
        except Exception:
            return None
        return {"v": CACHE_VERSION, "files": files} if files else None
    path = _disk_path(project_root)
    if not path.is_file():
        return None
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return None
    if not isinstance(raw, dict) or int(raw.get("v") or 0) != CACHE_VERSION:
        return None
    files = raw.get("files")
    if not isinstance(files, dict):
        return None
    return {"v": CACHE_VERSION, "files": files}


def _write_disk(project_root: str, data: dict[str, Any]) -> None:
    if _use_db():
        try:
            _rows().diag_replace(_project_id(project_root), data.get("files") or {})
        except Exception:
            pass
        return
    path = _disk_path(project_root)
    try:
        from frontend.atomic_json import write_json_plain

        write_json_plain(path, {"v": CACHE_VERSION, "files": data.get("files") or {}}, ensure_ascii=False)
    except Exception:
        pass


def load(project_root: str) -> dict[str, Any]:
    """Return THE live in-memory state dict for this project (mutations stick)."""
    purge_legacy_v1_caches()
    key = _norm_root(project_root)
    with _mem_lock:
        store = _MEM.get(key)
        disk_fp = _disk_fingerprint(project_root)
        mem_fp = _MEM_DISK_FP.get(key)
        disk = _read_disk(project_root)
        if store is not None and disk_fp is not None and mem_fp == disk_fp:
            return store
        if store is not None and disk is None and (store.get("files") or {}):
            # Disk cache was deleted (maintenance / manual clear) — drop RAM zombies
            # so the next Problems read cannot resurrect stale errors.
            store = _empty()
            _MEM[key] = store
            _MEM_DISK_FP.pop(key, None)
            return store
        # Cold start, or disk changed under us (another process wrote a cleaner scan).
        store = disk if disk is not None else _empty()
        prune_deleted(project_root, store)
        _MEM[key] = store
        if disk_fp is not None:
            _MEM_DISK_FP[key] = disk_fp
        else:
            _MEM_DISK_FP.pop(key, None)
        return store


def save(project_root: str, data: dict[str, Any]) -> None:
    """Adopt data into memory (if needed) and persist pruned snapshot to disk."""
    key = _norm_root(project_root)
    with _mem_lock:
        current = _MEM.get(key)
        if current is not data and isinstance(data, dict):
            store = {"v": CACHE_VERSION, "files": data.get("files") or {}}
            _MEM[key] = store
        else:
            store = current if current is not None else _empty()
            _MEM[key] = store
        prune_deleted(project_root, store)
        _write_disk(project_root, store)
        disk_fp = _disk_fingerprint(project_root)
        if disk_fp is not None:
            _MEM_DISK_FP[key] = disk_fp
        else:
            _MEM_DISK_FP.pop(key, None)


def clear(project_root: str | None = None) -> None:
    """Drop session + disk state for one project (or all)."""
    with _mem_lock:
        if project_root is None:
            _MEM.clear()
            _MEM_DISK_FP.clear()
            try:
                shutil.rmtree(_cache_dir(), ignore_errors=True)
            except Exception:
                pass
            return
        key = _norm_root(project_root)
        _MEM.pop(key, None)
        _MEM_DISK_FP.pop(key, None)
    try:
        path = _disk_path(project_root)
        path.unlink(missing_ok=True)
        parent = path.parent
        if parent.is_dir() and not any(parent.iterdir()):
            parent.rmdir()
    except Exception:
        pass


def fingerprint(abs_path: Path) -> tuple[int, int]:
    st = abs_path.stat()
    return int(st.st_mtime_ns), int(st.st_size)


def should_skip_dir(name: str) -> bool:
    """Folders under Content/ that never hold user .verse files."""
    low = name.lower()
    return low.startswith("__external") or low.startswith(".") or low == "node_modules"


def _disk_files(project_root: str) -> dict[str, Path]:
    content = Path(project_root) / "Content"
    if not content.is_dir():
        return {}
    out: dict[str, Path] = {}
    # os.walk, and never into __ExternalActors__ / __ExternalObjects__ (one .uasset per actor,
    # no Verse), hidden dirs, or node_modules: rglob over a big island took minutes.
    for folder, dirs, names in os.walk(content):
        dirs[:] = [d for d in dirs if not should_skip_dir(d)]
        for name in names:
            if name.lower().endswith(".verse"):
                path = Path(folder) / name
                out[_norm_key(str(path.relative_to(Path(project_root))).replace("\\", "/"))] = path
    return out


def is_fresh(entry: dict[str, Any], abs_path: Path) -> bool:
    try:
        mtime_ns, size = fingerprint(abs_path)
    except OSError:
        return False
    return entry.get("mtime_ns") == mtime_ns and entry.get("size") == size


def stale_keys(
    project_root: str,
    cache: dict[str, Any] | None = None,
    *,
    clean_build_ns: int | None = None,
) -> list[str]:
    """Keys that need a verse-lsp recheck.

    - Any new or modified file (fingerprint mismatch) is always stale.
    - When at least one Verse file in the project changed, previously flagged
      files (errors/warnings) are also revalidated so cross-file fixes clear
      them — except error-only lsp_only files verified by a newer clean build.
    - When NO Verse file changed on disk, already-scanned unchanged files are
      NOT marked stale, avoiding endless background re-scan loops.
    """
    cache = cache if cache is not None else load(project_root)
    cached = cache.get("files") or {}
    disk = _disk_files(project_root)
    states: list[tuple[str, tuple[int, int] | None, dict[str, Any] | None, bool]] = []
    for key, path in disk.items():
        entry = cached.get(key)
        entry_dict = entry if isinstance(entry, dict) else None
        try:
            fp: tuple[int, int] | None = fingerprint(path)
        except OSError:
            fp = None
        fresh = (
            entry_dict is not None
            and fp is not None
            and entry_dict.get("mtime_ns") == fp[0]
            and entry_dict.get("size") == fp[1]
        )
        states.append((key, fp, entry_dict, fresh))
    any_disk_changed = any(not fresh for _, _, _, fresh in states)
    stale: list[str] = []
    for key, fp, entry_dict, fresh in states:
        if not fresh:
            stale.append(key)
            continue
        if not any_disk_changed or entry_dict is None:
            continue
        errors = int(entry_dict.get("errors") or 0)
        warnings = int(entry_dict.get("warnings") or 0)
        if errors == 0 and warnings == 0:
            continue
        if warnings == 0 and clean_build_ns is not None and fp is not None and fp[0] < clean_build_ns:
            continue
        stale.append(key)
    return stale


def files_for_ui(cache: dict[str, Any]) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    files = cache.get("files") or {}
    for key in sorted(files):
        entry = files[key]
        if not isinstance(entry, dict):
            continue
        out.append(
            {
                "path": key,
                "errors": int(entry.get("errors") or 0),
                "warnings": int(entry.get("warnings") or 0),
                "items": list(entry.get("items") or []),
            }
        )
    return out


def apply_file(
    project_root: str,
    cache: dict[str, Any],
    key: str,
    fp: tuple[int, int],
    result: dict[str, Any],
    *,
    persist: bool = True,
) -> None:
    files = cache.setdefault("files", {})
    mtime_ns, size = fp
    files[_norm_key(key)] = {
        "mtime_ns": mtime_ns,
        "size": size,
        "errors": int(result.get("errors") or 0),
        "warnings": int(result.get("warnings") or 0),
        "items": list(result.get("items") or []),
    }
    if persist:
        save(project_root, cache)


def prune_deleted(project_root: str, cache: dict[str, Any]) -> None:
    disk = _disk_files(project_root)
    files = cache.get("files") or {}
    for key in list(files):
        if key not in disk:
            del files[key]


def load_for_ui(project_root: str) -> dict[str, Any]:
    """Authoritative snapshot: cache pruned against disk + stale count."""
    cache = load(project_root)
    prune_deleted(project_root, cache)
    stale = stale_keys(project_root, cache)
    return {
        "files": files_for_ui(cache),
        "stale_count": len(stale),
        "from_cache": True,
    }

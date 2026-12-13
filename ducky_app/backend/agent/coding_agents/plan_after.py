"""A plan step's ``after``: the step ids it waits for."""

from __future__ import annotations

from typing import Any

# A step's ``after`` holds this many ids at most (tree.rs AFTER_MAX). It was 20, cut without a
# word: a final check behind 30 build steps lost ten of them (Dec 13 2026).
AFTER_MAX = 200


def _normalize_after(raw: Any, *, own_id: str = "") -> list[str]:
    """Step ids this step waits for: a list (or one id / comma list), deduped, never itself."""
    if isinstance(raw, str):
        raw = [part for part in raw.split(",")]
    out: list[str] = []
    for item in raw if isinstance(raw, list) else []:
        sid = str(item or "").strip()
        if sid and sid != own_id and sid not in out:
            out.append(sid)
    return out[:AFTER_MAX]

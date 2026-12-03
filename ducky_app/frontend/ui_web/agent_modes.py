"""Kept for Store plugins (island-media-kit, account): old import path of ``agent_turns/*``."""

from __future__ import annotations

import importlib
from typing import Any

_PARTS = ("push", "errors", "state", "pending", "run", "routing")


def __getattr__(name: str) -> Any:
    for part in _PARTS:
        found = vars(importlib.import_module(f"frontend.ui_web.agent_turns.{part}"))
        if name in found:
            return found[name]
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")

"""Kept for Store plugins (playtester, roguelike-design-platform, uasset-preview): old import path of ``chats/*``."""

from __future__ import annotations

import importlib
from typing import Any

_PARTS = ("store", "saves", "conversations", "folders", "groups", "lanes")


def __getattr__(name: str) -> Any:
    for part in _PARTS:
        found = vars(importlib.import_module(f"frontend.ui_web.chats.{part}"))
        if name in found:
            return found[name]
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")

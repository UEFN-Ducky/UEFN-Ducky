"""Kept for Store plugins (account, artstudio, blender, discord, openai, playtester, uefn, vim): old import path of ``plugin_host/*``."""

from __future__ import annotations

import importlib
from typing import Any

# Same parts, same order as uefn-plugin-account's host_compat stand-in.
_PARTS = ("state", "lifecycle", "gateways", "boot", "contributions", "loader", "folders", "services", "api",
          "panel_rpc", "tool_registry", "ui_registry", "backends", "crash_guard", "errors")


def __getattr__(name: str) -> Any:
    for part in _PARTS:
        found = vars(importlib.import_module(f"backend.uefn_plugins.plugin_host.{part}"))
        if name in found:
            return found[name]
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")

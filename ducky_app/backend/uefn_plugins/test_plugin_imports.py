"""Every app module a Store plugin imports must still exist (list: scripts/plugin_imports.py).

A module here that you deleted on purpose comes back as a thin re-export shim.
"""

from __future__ import annotations

import importlib.util
from pathlib import Path

LIST = Path(__file__).with_name("plugin_imports.txt")


def _missing(name: str) -> bool:
    try:
        return importlib.util.find_spec(name) is None
    except ModuleNotFoundError:  # a parent package is gone
        return True


def test_every_plugin_import_exists():
    names = [line.strip() for line in LIST.read_text(encoding="utf-8").splitlines() if line.strip()]
    missing = [n for n in names if _missing(n)]
    assert not missing, "Store plugins import these, restore them as shims:\n" + "\n".join(missing)

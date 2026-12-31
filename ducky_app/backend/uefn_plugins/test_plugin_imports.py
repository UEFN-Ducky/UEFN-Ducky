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


def test_the_scan_names_a_module_imported_from_its_package(tmp_path: Path):
    script = Path(__file__).resolve().parents[3] / "scripts" / "plugin_imports.py"
    spec = importlib.util.spec_from_file_location("plugin_imports_script", script)
    scanner = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(scanner)
    (tmp_path / "plugin").mkdir()
    (tmp_path / "plugin" / "main.py").write_text(
        "from backend.uefn_plugins import json_merge, no_such_module\n", encoding="utf-8"
    )
    assert scanner.scan(tmp_path) == ["backend.uefn_plugins", "backend.uefn_plugins.json_merge"]


def test_every_plugin_import_exists():
    names = [line.strip() for line in LIST.read_text(encoding="utf-8").splitlines() if line.strip()]
    missing = [n for n in names if _missing(n)]
    assert not missing, "Store plugins import these, restore them as shims:\n" + "\n".join(missing)

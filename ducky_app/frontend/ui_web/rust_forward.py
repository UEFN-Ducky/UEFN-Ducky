"""The panel methods Ducky-Backend serves, read from the UI port's route files: a plugin that
calls one on ``PanelApi`` after it left Python is answered by Ducky-Backend."""

from __future__ import annotations

import re
from pathlib import Path

_HERE = Path(__file__).resolve().parent
# The build ships the two route files here (build/unified.spec); a source checkout reads them in place.
_BUNDLED = _HERE / "rust_routes"
_SOURCE = _HERE.parents[2] / "native_launcher" / "crates" / "server" / "src"


def method_names(folder: Path) -> frozenset[str]:
    """``rust_methods.txt`` plus the ``/__panel_api/<method>`` entries of ``RUST_PATHS``."""
    lib = (folder / "lib.rs").read_text(encoding="utf-8")
    paths = re.search(r"pub const RUST_PATHS: &\[&str\] = &\[(.*?)\];", lib, re.S)
    names = (folder / "rust_methods.txt").read_text(encoding="utf-8").split()
    return frozenset([*names, *(re.findall(r'"/__panel_api/(\w+)"', paths.group(1)) if paths else [])])


def routes_folder() -> Path:
    return _BUNDLED if (_BUNDLED / "rust_methods.txt").is_file() else _SOURCE

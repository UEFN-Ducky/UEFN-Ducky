"""The app and its compiled plugins are built with one exact Python.

CI builds the app with ``actions/setup-python``; the plugin build kit downloads NuGet's Python
(Windows) and python-build-standalone (Linux, macOS). A loose pin such as ``"3.13"`` lets the app
drift to a newer patch than the kit, and a plugin built for one patch can crash in another.
"""

from __future__ import annotations

import re
from pathlib import Path

REPO = Path(__file__).resolve().parents[3]
COMPILE_PY = REPO / "ducky_app" / "backend" / "uefn_plugins" / "plugin_host" / "compile.py"
WORKFLOW_DIR = REPO / ".github" / "workflows"
# security.yml only runs a dependency scanner: it builds and loads nothing, so its Python can't
# meet a plugin.
NOT_BUILDS = frozenset({"security.yml"})

_EXACT = re.compile(r"^\d+\.\d+\.\d+$")


def _kit_python() -> str:
    text = COMPILE_PY.read_text(encoding="utf-8")
    m = re.search(r'^APP_PYTHON_VERSION = "([^"]+)"$', text, re.M)
    assert m, "compile.py has no APP_PYTHON_VERSION"
    for name in ("NUGET_PYTHON_VERSION", "PBS_PYTHON_VERSION"):
        assert re.search(rf"^{name} = APP_PYTHON_VERSION$", text, re.M), (
            f"compile.py: {name} must be APP_PYTHON_VERSION"
        )
    return m.group(1)


def _workflow_pins(path: Path) -> list[str]:
    text = path.read_text(encoding="utf-8")
    return re.findall(r"""python-version:\s*["']?([^"'\s,}]+)""", text)


def _workflows() -> list[Path]:
    # Every workflow in the folder, so a new one can't be left on a loose pin.
    found = sorted(p for p in WORKFLOW_DIR.iterdir() if p.suffix in (".yml", ".yaml"))
    return [p for p in found if p.name not in NOT_BUILDS]


def test_kit_python_is_exact() -> None:
    assert _EXACT.match(_kit_python())


def test_workflows_pin_the_kit_python() -> None:
    want = _kit_python()
    wrong = {}
    for path in _workflows():
        bad = sorted({p for p in _workflow_pins(path) if p != want})
        if bad:
            wrong[path.name] = bad
    assert not wrong, f"python-version must be {want}, as compile.py builds plugins with it: {wrong}"


def test_the_app_builds_pin_a_python() -> None:
    # These build or test the shipped app; losing their pin must not pass as "nothing to check".
    for name in ("store-publish.yml", "windows-tests.yml", "linux-tests.yml", "macos-app.yml", "linux-appimage.yml"):
        assert _workflow_pins(WORKFLOW_DIR / name), f"{name}: no python-version found"


def test_the_scanner_exception_still_exists() -> None:
    # A renamed scanner workflow would leave a stale exception behind.
    assert all((WORKFLOW_DIR / name).is_file() for name in NOT_BUILDS)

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
WORKFLOWS = ("store-publish.yml", "windows-tests.yml", "linux-tests.yml")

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


def _workflow_pins(name: str) -> list[str]:
    text = (REPO / ".github" / "workflows" / name).read_text(encoding="utf-8")
    return re.findall(r"""python-version:\s*["']?([^"'\s,}]+)""", text)


def test_kit_python_is_exact() -> None:
    assert _EXACT.match(_kit_python())


def test_workflows_pin_the_kit_python() -> None:
    want = _kit_python()
    for name in WORKFLOWS:
        pins = _workflow_pins(name)
        assert pins, f"{name}: no python-version found"
        wrong = sorted({p for p in pins if p != want})
        assert not wrong, f"{name}: python-version {wrong}, compile.py builds plugins with {want}"

"""A plugin loading while another thread imports backend.tools gets whole modules."""

from __future__ import annotations

import subprocess
import sys
import textwrap
from pathlib import Path

DUCKY_APP = Path(__file__).resolve().parents[3]

# The app imports backend.tools while two plugins import its panel modules mid-way, as
# Account did at start (Nov 10 2026).
_RACE = textwrap.dedent(
    """
    import importlib, sys, threading
    from backend.uefn_plugins.plugin_host import loader

    WAIT = sys.argv[1] == "1"
    PLUGIN_IMPORTS = ("backend.tools.panel.panel_ai_plugins", "backend.tools.panel.panel_ui",
                      "backend.tools.panel.panel_plugin_check")
    APP_IMPORTS = ("backend.tools", "backend.server", "backend.bridge.shared_mcp")
    errs, go = [], threading.Barrier(len(APP_IMPORTS) + len(PLUGIN_IMPORTS))

    def app(name):
        go.wait()
        try:
            importlib.import_module(name)
        except Exception as e:
            errs.append(repr(e))

    def plugin(name):
        go.wait()
        if WAIT:
            loader._wait_tools_import()
        try:
            importlib.import_module(name)
        except Exception as e:
            errs.append(repr(e))

    ts = [threading.Thread(target=app, args=(n,)) for n in APP_IMPORTS] + [threading.Thread(target=plugin, args=(n,)) for n in PLUGIN_IMPORTS]
    [t.start() for t in ts]
    [t.join() for t in ts]
    print("ERRS", errs)
    """
)


def _race(wait: bool) -> str:
    out = subprocess.run([sys.executable, "-c", _RACE, "1" if wait else "0"], cwd=DUCKY_APP,
                         capture_output=True, text=True, timeout=180)
    return out.stdout + out.stderr


def test_plugin_import_waits_for_backend_tools() -> None:
    for _ in range(3):
        out = _race(wait=True)
        assert "ERRS []" in out, out


def test_the_race_is_real_without_the_wait() -> None:
    """Guards the test above: without the wait this race breaks an import."""
    assert any("ERRS []" not in _race(wait=False) for _ in range(3))


# Two plugins load in a fresh process: one with no app tool imports (Discord-like), one that
# imports backend.tools.panel. Only the second pulls backend.tools in.
_LOAD = textwrap.dedent(
    """
    import json, sys, tempfile
    from pathlib import Path
    from backend.uefn_plugins.plugin_host import loader

    def load(pid, src):
        root = Path(tempfile.mkdtemp()) / pid
        (root / "backend").mkdir(parents=True)
        (root / "backend" / "__init__.py").write_text(src, encoding="utf-8")
        manifest = {"id": pid, "kind": "plugin", "version": "1", "label": pid,
                    "backend": {"entry": "backend", "register": "register"}}
        (root / "plugin.json").write_text(json.dumps(manifest), encoding="utf-8")
        loader._load_one(pid, root, manifest)
        return pid in loader._REGISTERED

    plain = load("plain-chat", "def register(api):\\n    pass\\n")
    print("PLAIN", plain, "backend.tools.uefn" in sys.modules)
    tools = load("tool-user", "from backend.tools.panel import panel_ui\\ndef register(api):\\n    pass\\n")
    print("TOOLS", tools, "backend.tools" in sys.modules)
    """
)


def test_a_plugin_with_no_tool_imports_loads_without_backend_tools(tmp_path) -> None:
    import os

    env = {**os.environ, "APPDATA": str(tmp_path), "LOCALAPPDATA": str(tmp_path), "HOME": str(tmp_path)}
    out = subprocess.run([sys.executable, "-c", _LOAD], cwd=DUCKY_APP, capture_output=True, text=True,
                         timeout=180, env=env)
    text = out.stdout + out.stderr
    # backend.server is still imported: it holds the plugin tool registry (write_tool_schemas).
    assert "PLAIN True False" in text, text
    assert "TOOLS True True" in text, text


def test_the_tool_import_check_reads_the_plugins_source(tmp_path) -> None:
    from backend.uefn_plugins.plugin_host import loader

    for name, src, uses in (("a", "import json\n", False), ("b", "from backend.tools.panel import panel_ui\n", True),
                            ("c", "import backend.server\n", True), ("d", "from backend import tools\n", True),
                            ("e", "from backend.uefn_plugins import store\n", False)):
        (tmp_path / name).mkdir()
        (tmp_path / name / "x.py").write_text(src, encoding="utf-8")
        assert loader._imports_backend_tools(tmp_path / name) is uses, name

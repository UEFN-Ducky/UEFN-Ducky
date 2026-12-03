from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

import plugin_imports  # noqa: E402


def test_keeps_app_imports_drops_plugin_local(tmp_path):
    a = tmp_path / "uefn-plugin-a" / "backend"
    a.mkdir(parents=True)
    (a / "tools_paint.py").write_text("x = 1\n")
    (a / "main.py").write_text(
        "from backend.tools_paint import x\n"
        "from backend.agent.providers.thinking import ThinkSplitter\n"
        "from . import sibling\n"
        "import os\n"
    )
    b = tmp_path / "uefn-plugin-b" / "tests"
    b.mkdir(parents=True)
    (b / "test_b.py").write_text("import frontend.ui_web.project_chats\n")

    assert plugin_imports.scan(tmp_path) == [
        "backend.agent.providers.thinking",
        "frontend.ui_web.project_chats",
    ]

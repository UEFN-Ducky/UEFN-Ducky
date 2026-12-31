"""What a start may load and show."""

from __future__ import annotations

import inspect
import subprocess
import sys
from pathlib import Path

from frontend import launcher

APP_ROOT = Path(__file__).resolve().parents[2]


def test_no_logo_splash_anywhere_in_a_start() -> None:
    """The window is the first thing a start shows: the floating logo duck is gone."""
    assert "early_splash" not in inspect.getsource(launcher)
    assert not (APP_ROOT / "frontend" / "early_splash.py").exists()


def test_panel_api_loads_no_webview() -> None:
    code = (
        "import sys; import frontend.ui_web.panel_api; "
        "print(any(m in sys.modules for m in ('webview', 'clr', 'webview.platforms.winforms')))"
    )
    out = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, cwd=APP_ROOT, timeout=120)
    assert out.returncode == 0, out.stderr[-2000:]
    assert out.stdout.strip().splitlines()[-1] == "False"

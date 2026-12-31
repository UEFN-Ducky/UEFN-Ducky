"""The launcher's name and ``panel.pid``, the file a second launch finds the running Ducky by."""

from __future__ import annotations

import os
from pathlib import Path

from frontend.app_paths import resolve_app_data_dir

# The native launcher. Its name never starts with ``UEFN-Ducky`` so the sweeps in older
# versions (``UEFN-Ducky*``) never match it.
LAUNCHER_EXE = "Ducky-Launcher.exe" if os.name == "nt" else "Ducky-Launcher"


def panel_pid_path(*, for_write: bool = False) -> Path:
    return resolve_app_data_dir(for_write=for_write) / "panel.pid"


def release_panel_process() -> None:
    """Clear ``panel.pid`` when the panel exits cleanly."""
    path = panel_pid_path()
    try:
        if path.is_file() and int(path.read_text(encoding="utf-8").strip()) == os.getpid():
            path.unlink()
    except (OSError, ValueError):
        try:
            path.unlink(missing_ok=True)
        except OSError:
            pass

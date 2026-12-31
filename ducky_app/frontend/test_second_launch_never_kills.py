"""Another launch or another Ducky never closes the person's running Ducky.

Oct 21 2026: opening Ducky while it was starting killed it as "wedged" (its server is up
~10 s in), and a test copy of Ducky that quit took the person's Ducky down with it; both
showed as "Ducky closed by itself" with no crash trace.
"""

from __future__ import annotations

import subprocess
import sys

import pytest

from frontend import open_files


@pytest.mark.skipif(sys.platform != "win32", reason="Win32 process handles")
def test_an_exited_ducky_is_not_alive_while_a_handle_to_it_is_open() -> None:
    """Oct 22 + 23 2026: after a frozen Ducky was force-closed, its process could still be
    opened (another process held a handle), so the next launch called it alive and spent
    45 s trying to hand off to it, then ~5 s taskkilling it."""
    proc = subprocess.Popen([sys.executable, "-c", "pass"])  # Popen keeps a handle to it
    assert proc.wait(timeout=30) == 0
    assert open_files.panel_process_alive(proc.pid) is False
    import os

    assert open_files.panel_process_alive(os.getpid()) is True

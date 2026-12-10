from __future__ import annotations

import sys

import pytest

pytestmark = pytest.mark.skipif(sys.platform != "win32", reason="process_table reads sizes with the Win32 API")

from process_table import table  # noqa: E402


def test_table_groups_the_window_tree_by_role() -> None:
    procs = [
        {"pid": 1, "ppid": 0, "name": "explorer.exe", "ws_mb": 90, "commit_mb": 100},
        {"pid": 10, "ppid": 1, "name": "UEFN-Ducky.exe", "path": r"C:\Ducky\UEFN-Ducky.exe", "ws_mb": 21, "commit_mb": 30},
        {"pid": 11, "ppid": 10, "name": "UEFN-Ducky.exe", "cmdline": "UEFN-Ducky.exe --backend", "ws_mb": 517, "commit_mb": 611},
        {"pid": 12, "ppid": 11, "name": "UEFN-Ducky.exe", "path": r"C:\Ducky\host\UEFN-Ducky.exe", "ws_mb": 742, "commit_mb": 902},
        {"pid": 13, "ppid": 10, "name": "msedgewebview2.exe", "ws_mb": 450, "commit_mb": 500},
        {"pid": 14, "ppid": 13, "name": "msedgewebview2.exe", "ws_mb": 93, "commit_mb": 120},
        {"pid": 15, "ppid": 11, "name": "claude.exe", "ws_mb": 70, "commit_mb": 80},
        {"pid": 16, "ppid": 15, "name": "Ducky-Backend.exe", "ws_mb": 5, "commit_mb": 6},
        {"pid": 17, "ppid": 15, "name": "bash.exe", "ws_mb": 4, "commit_mb": 5},
        {"pid": 18, "ppid": 15, "name": "UEFN-Ducky.exe", "cmdline": "UEFN-Ducky.exe --backend mcp -", "ws_mb": 3, "commit_mb": 3},
        # Not ours: another program's webview and a shell outside the tree.
        {"pid": 20, "ppid": 1, "name": "msedgewebview2.exe", "ws_mb": 300, "commit_mb": 300},
        {"pid": 21, "ppid": 1, "name": "cmd.exe", "ws_mb": 3, "commit_mb": 3},
    ]
    rows = {r["role"]: r for r in table(procs)}
    assert rows["window"] == {"role": "window", "count": 1, "ws_mb": 21, "commit_mb": 30}
    assert rows["backend"]["ws_mb"] == 517 and rows["plugin host"]["commit_mb"] == 902
    assert rows["webview2"] == {"role": "webview2", "count": 2, "ws_mb": 543, "commit_mb": 620}
    assert rows["agents"]["count"] == 1 and rows["relays"]["count"] == 2 and rows["shells"]["count"] == 1
    assert rows["total"] == {"role": "total", "count": 9, "ws_mb": 1905, "commit_mb": 2257}
    assert "other" not in rows
    # --root: only that window's tree.
    only = {r["role"]: r for r in table(procs, root=12)}
    assert only["plugin host"]["count"] == 1 and only["total"]["count"] == 1

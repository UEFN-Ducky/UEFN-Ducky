"""A version started by an update waits for the one that switched to it before it starts.

1.2.534: without the wait, Ducky-Launcher handed its start to the closing old Ducky and none
was left running."""

from __future__ import annotations

import sys


def test_the_new_version_waits_for_the_old_one(monkeypatch) -> None:
    from frontend import app_versions, launcher

    waited: list[int] = []
    monkeypatch.setattr(app_versions, "wait_for_exit", lambda pid, *a, **kw: waited.append(pid))
    monkeypatch.setattr(sys, "argv", ["UEFN-Ducky.exe", "--after-update", "4242"])
    launcher._wait_for_previous_version()
    assert waited == [4242]

    waited.clear()
    monkeypatch.setattr(sys, "argv", ["UEFN-Ducky.exe"])
    launcher._wait_for_previous_version()
    assert waited == []

"""Linux and macOS side of folder_access (test_folder_access.py is Windows-only module-wide): no
Defender calls."""

from __future__ import annotations

import os

import pytest

from frontend import folder_access as fa


def test_macos_asks_no_defender(monkeypatch):
    import sys

    monkeypatch.setattr(sys, "platform", "darwin")
    monkeypatch.setattr(fa.subprocess, "run", lambda *a, **k: pytest.fail("ran a Windows tool"))
    assert fa._blocks(120_000) == []
    assert fa.refusal_hint("/Users/pat/Documents/Fortnite Projects/x.verse") == ""


@pytest.mark.skipif(os.name == "nt", reason="Linux/macOS: no Defender to ask")
def test_no_windows_calls_off_windows(monkeypatch):
    monkeypatch.setattr(fa.subprocess, "run", lambda *a, **k: pytest.fail("ran a Windows tool"))
    assert fa._blocks(120_000) == []
    assert fa.refusal_hint("/home/pat/x.txt") == ""

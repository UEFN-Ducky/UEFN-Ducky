"""macOS desktop glue in open_files: `open <url>`."""
from __future__ import annotations

import sys

import pytest

from frontend import open_files


@pytest.fixture()
def mac(monkeypatch):
    monkeypatch.setattr(sys, "platform", "darwin")
    started: list[list[str]] = []

    class FakePopen:
        def __init__(self, cmd, **kw):
            assert kw.get("start_new_session") is True
            started.append(list(cmd))

    monkeypatch.setattr(open_files.subprocess, "Popen", FakePopen)
    monkeypatch.setattr(open_files, "gdbus_call", lambda *a, **k: pytest.fail("no D-Bus on macOS"))
    monkeypatch.setattr(open_files.shutil, "which", lambda name: pytest.fail(f"no {name} on macOS"))
    return started


def test_a_link_opens_with_open(mac):
    assert open_files.open_url("https://uefnducky.org") is True
    assert mac == [["open", "https://uefnducky.org"]]


def test_no_open_binary_is_false(mac, monkeypatch):
    def boom(*a, **k):
        raise OSError("no open")

    monkeypatch.setattr(open_files.subprocess, "Popen", boom)
    assert open_files.open_url("https://x") is False

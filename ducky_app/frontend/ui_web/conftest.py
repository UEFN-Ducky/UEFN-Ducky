"""Shared fixtures for the panel's Python tests."""

from __future__ import annotations

from pathlib import Path

import pytest

from frontend import open_files


@pytest.fixture(autouse=True)
def _test_files_count_as_opened(request, monkeypatch, tmp_path_factory):
    """The ext: files these tests read stand for files the person dropped or opened: any
    file under pytest's temp folder counts as opened, nothing else does. A test of the
    gate itself asks for ``real_outside_gate``."""
    if "real_outside_gate" in request.fixturenames:
        return
    base = open_files._outside_key(tmp_path_factory.getbasetemp())  # a Mac's has a capital: /private/var/…/T/
    real = open_files.outside_allowed

    def allowed(path: str | Path) -> bool:
        return open_files._outside_key(path).startswith(base + "/") or real(path)

    monkeypatch.setattr(open_files, "outside_allowed", allowed)


@pytest.fixture
def real_outside_gate(monkeypatch):
    """The real opened-files gate, starting from an empty list."""
    monkeypatch.setattr(open_files, "_opened_outside", set())

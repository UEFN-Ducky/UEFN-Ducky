"""Listener tests never read this PC's real local secret (a running Ducky's file)."""

from __future__ import annotations

import pytest


@pytest.fixture(autouse=True)
def _no_real_local_secret(monkeypatch, tmp_path):
    monkeypatch.setenv("UEFN_DUCKY_LOCAL_SECRET_FILE", str(tmp_path / "no-local-secret"))

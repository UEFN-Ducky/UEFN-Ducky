"""Health probes on macOS: no /proc, no Win32 calls; psutil (or nothing) instead."""

from __future__ import annotations

import builtins
import ctypes
import os
import sys

import pytest

from frontend import gpu_memory, heap_trim, memory_report


@pytest.fixture
def mac(monkeypatch):
    monkeypatch.setattr(sys, "platform", "darwin")
    real_open = builtins.open

    def no_proc(path, *a, **k):
        if str(path).startswith("/proc"):
            pytest.fail(f"read {path} on macOS")
        return real_open(path, *a, **k)

    monkeypatch.setattr(builtins, "open", no_proc)
    if hasattr(ctypes, "WinDLL"):
        monkeypatch.setattr(ctypes, "WinDLL", lambda *a, **k: pytest.fail("Win32 call on macOS"))
    if hasattr(ctypes, "windll"):
        monkeypatch.setattr(ctypes, "windll", None)


def test_heap_trim_is_a_noop(mac, monkeypatch):
    monkeypatch.setattr(heap_trim, "_malloc_trim", lambda: pytest.fail("malloc_trim on macOS"))
    assert heap_trim.trim()["skipped"]
    assert heap_trim.maybe_trim(now=1e6) is False
    assert heap_trim.heap_free_mb() == 0.0


def test_gpu_memory_is_unknown(mac):
    assert gpu_memory.read() is None


@pytest.mark.skipif(sys.platform.startswith("linux"), reason="psutil's Linux backend reads /proc itself")
def test_memory_report_uses_psutil(mac):
    psutil = pytest.importorskip("psutil")
    assert memory_report.mallinfo() is None
    assert memory_report._native() == {}
    got = memory_report._process()
    assert got["pid"] == os.getpid() and got["rss_mb"] > 0
    if hasattr(psutil.Process().memory_full_info(), "uss"):
        assert got["private_mb"] > 0 and "error" not in got

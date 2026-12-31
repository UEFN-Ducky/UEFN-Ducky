"""macOS: a window on pywebview's Cocoa backend (WKWebView) recovers without WinForms."""

from __future__ import annotations

import sys
import types

import pytest

from frontend import platform_info
from frontend.ui_web import webview_recover


@pytest.fixture(autouse=True)
def _mac(monkeypatch) -> None:
    monkeypatch.setattr(sys, "platform", "darwin")
    monkeypatch.setattr(platform_info, "IS_WINDOWS", False)
    monkeypatch.setattr(platform_info, "IS_LINUX", False)


def test_mac_reloads_the_page_with_script() -> None:
    ran: list[str] = []
    webview_recover.reload_main_page(types.SimpleNamespace(run_js=ran.append))
    assert ran == ["location.reload()"]


def test_mac_skips_the_winforms_nudge() -> None:
    native = types.SimpleNamespace(webview=None)
    webview_recover.nudge_webview_visible(types.SimpleNamespace(native=native))  # no raise

"""macOS: Cocoa owns the main thread, so nothing in the panel ever imports tkinter."""

from __future__ import annotations

import builtins
import sys

import pytest

from frontend import boot_report, mac_alert


@pytest.fixture
def mac(monkeypatch):
    tried: list[str] = []
    real = builtins.__import__

    def spy(name, *a, **kw):
        if name.split(".")[0] == "tkinter":
            tried.append(name)
        return real(name, *a, **kw)

    monkeypatch.setattr(builtins, "__import__", spy)
    monkeypatch.setattr(sys, "platform", "darwin")
    alerts: list[tuple[str, list[str]]] = []
    monkeypatch.setattr(mac_alert, "ask", lambda title, message, buttons=("OK",), **kw: alerts.append((title, list(buttons))) or 0)
    monkeypatch.setattr(boot_report, "_test_copy", lambda: False)
    monkeypatch.setattr(boot_report, "_write_state", lambda: None)
    monkeypatch.setattr(boot_report, "_save", lambda body, prefix: "")
    monkeypatch.setattr(boot_report, "_send", lambda body, version: False)
    return {"tried": tried, "alerts": alerts}


def test_no_tkinter_import_on_darwin(mac):
    assert boot_report._ask_to_send({"message": "x"}) is True
    boot_report.show_now(None, {"message": "the window got stuck"}, reload=lambda: None)
    assert mac["tried"] == []
    assert mac["alerts"][-1][1] == ["Send report", "Don't send", "Reload"]

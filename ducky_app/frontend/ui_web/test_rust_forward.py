"""A panel method that left Python is answered by Ducky-Backend (rust_forward, PanelApi.__getattr__)."""

from __future__ import annotations

import pytest

from backend.uefn_plugins.plugin_host import rust
from frontend.ui_web import rust_forward
from frontend.ui_web.panel_api import PanelApi


def test_a_plugin_s_call_to_a_method_that_moved_to_rust_reaches_ducky_backend(monkeypatch):
    # The plugin host: Ducky-Backend is named by DUCKY_BACKEND_ORIGIN.
    asked: list[tuple[str, list]] = []
    monkeypatch.setattr(rust, "call", lambda name, args: asked.append((name, args)) or {"ok": True})
    api = object.__new__(PanelApi)
    monkeypatch.delenv(rust.ORIGIN_ENV, raising=False)
    with pytest.raises(AttributeError, match="remote_status"):
        api.remote_status()  # no backend named: still Python's own error
    monkeypatch.setenv(rust.ORIGIN_ENV, "http://127.0.0.1:1")
    assert api.remote_status("a", 1) == {"ok": True}
    assert asked == [("remote_status", ["a", 1])]
    with pytest.raises(AttributeError, match="no_such_method"):
        api.no_such_method()


def test_the_names_are_the_ui_port_s_rust_routes():
    names = rust_forward.method_names(rust_forward.routes_folder())
    # rust_methods.txt and RUST_PATHS (the turn and update calls among them).
    assert {"list_folders", "get_appearance", "send_message", "get_app_update_status"} <= names
    assert "fonts" not in names

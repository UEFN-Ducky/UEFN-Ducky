"""Reading the listener status never contacts UEFN (decision 2026-11-03)."""
import threading

from backend.uefn_plugins.plugin_host.testing import patch_host
from frontend.ui_web import panel_api


def test_status_read_shows_live_plugin_rows_without_fetching_uefn(monkeypatch):
    # Nov 5 2026: Blender opened after the last UEFN fetch kept saying Offline in the header,
    # and a plugin loaded after that fetch had no row, until UEFN was checked again.
    api = panel_api.PanelApi.__new__(panel_api.PanelApi)
    api._listener_status_lock = threading.Lock()
    fetched = []
    monkeypatch.setattr(api, "_fetch_listener_status", lambda: fetched.append(1) or {}, raising=False)
    blender = {"online": False}
    patch_host(
        monkeypatch,
        "attach_plugin_connections",
        lambda s: {**s, "plugin_connections": [{"id": "blender", "online": blender["online"]}]},
        raising=False,
    )
    assert api.get_listener_status()["plugin_connections"] == [{"id": "blender", "online": False}]
    blender["online"] = True  # Blender opened: the next read says so
    assert api.get_listener_status()["plugin_connections"] == [{"id": "blender", "online": True}]
    assert fetched == []

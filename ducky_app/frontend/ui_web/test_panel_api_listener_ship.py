"""Reading the listener status never ships, revives or contacts UEFN (decision 2026-11-03)."""
import threading

from backend.uefn_plugins.plugin_host.testing import patch_host
from frontend import ship_newest
from frontend.ui_web import panel_api


def test_status_reads_and_refreshes_never_ship_or_revive(monkeypatch):
    # Oct 10 2026: every status poll that saw the listener come online re-shipped every skill
    # pack to every IDE. Nov 3 2026: a ship runs only at app start and on Settings -> Apply.
    shipped = []
    monkeypatch.setattr(ship_newest, "ship_newest_everywhere", lambda **kw: shipped.append(kw) or [])
    monkeypatch.setattr(ship_newest, "ship_newest_everywhere_async", lambda **kw: shipped.append(kw))
    api = panel_api.PanelApi.__new__(panel_api.PanelApi)
    api._listener_status_lock = threading.Lock()
    flips = iter([{"online": False}, {"online": True, "wedged": False}] * 5)
    done = threading.Event()
    fetched = []

    def fetch():
        fetched.append(1)
        if len(fetched) == 10:
            done.set()
        return dict(next(flips))

    monkeypatch.setattr(api, "_fetch_listener_status", fetch, raising=False)
    monkeypatch.setattr(api, "_push_panel", lambda event: None, raising=False)
    patch_host(monkeypatch, "attach_plugin_connections", lambda s: s, raising=False)
    for _ in range(10):  # ten offline/online flips, each from a refresh
        api.get_listener_status(refresh=True)
        while api._listener_status_cache()._inflight:
            threading.Event().wait(0.01)
    assert done.wait(5)
    assert shipped == []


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

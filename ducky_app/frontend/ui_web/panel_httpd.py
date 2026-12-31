"""The panel's address, and what Python code still says to its windows. Rust serves the panel
(``native_launcher/crates/server``); the web server that lived here is gone."""

from __future__ import annotations

import logging

from frontend.ui_web.panel_bind import panel_port
from frontend.ui_web.panel_dist import verify_panel_dist  # noqa: F401 -- tests patch it on this module

PANEL_UI_HTTP_PORT = panel_port()
# Where a window showing another UEFN Ducky loads the bundle.
REMOTE_DUCKY_DIR = "remote-ducky/"

_log = logging.getLogger(__name__)


def panel_ui_http_url() -> str:
    return f"http://127.0.0.1:{PANEL_UI_HTTP_PORT}/"


def publish_panel_events(events: list[dict[str, object]]) -> None:
    """Send events to every window, through Ducky-Backend. A process it did not start (a test,
    a script) has no windows: nothing is sent."""
    from backend.uefn_plugins.plugin_host import events as host_events, rust

    if not rust.origin():
        return
    for event in events:
        host_events.push_ui_event(dict(event))


def kick_all_remote() -> None:
    """End every remote browser session and Remote View viewer. They live in the Rust server."""
    from backend.uefn_plugins.plugin_host import rust

    try:
        rust.call("remote_sign_out_all", timeout=10.0)
    except Exception as exc:  # noqa: BLE001 -- signing out goes on without it
        _log.warning("remote sessions not ended: %s", exc)

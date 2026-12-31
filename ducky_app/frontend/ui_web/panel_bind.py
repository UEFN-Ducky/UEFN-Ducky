"""The panel UI's port."""

from __future__ import annotations


def panel_port() -> int:
    """The panel UI port right now: the listener port's pair, which the backend moves when
    Windows reserved it. Build URLs with this when they are made, never from a copy taken at import."""
    from frontend import settings

    return int(settings.PANEL_LISTENER_PORT) - 1

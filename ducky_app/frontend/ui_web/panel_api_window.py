"""The window part of PanelApi that is still Python's: plugins reach it through the plugin API.
Ducky-Launcher and Ducky-Backend answer every other window method."""

from __future__ import annotations


class PanelApiWindowMixin:
    def report_plugin_panel(self, window_id: str = "", tab_id: str = "", visible: bool = True, open: bool = True) -> None:  # noqa: A002
        """A plugin panel tab was shown, hidden or closed (agents are told when it is off screen;
        Live goes on: it is the whole team copy's, not a tab's)."""
        from backend.uefn_plugins.panel_presence import note_panel

        try:
            note_panel(window_id or "main", str(tab_id or ""), visible=bool(visible), open_=bool(open))
        except Exception:
            pass

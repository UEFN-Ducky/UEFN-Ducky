"""ducky_ui_navigate leaves an Open button in chat instead of switching the person's tab."""

from __future__ import annotations

import json

from backend.uefn_plugins.plugin_host.testing import patch_host


def test_navigate_leaves_an_open_button_and_moves_nothing(monkeypatch) -> None:
    from backend.tools.panel import panel_ui

    calls = []
    monkeypatch.setattr(panel_ui, "panel_rpc", lambda method, params, **kw: calls.append(method) or {"ok": True})
    patch_host(monkeypatch, "get_contributions",
               lambda: {"ui_panels": [{"plugin_id": "imk", "id": "main", "title": "Island Media Kit"}]})
    out = json.loads(panel_ui.ducky_ui_navigate("plugin_panel", "imk"))
    assert out["in_chat"] is True and out["item_id"] == "imk:main" and out["title"] == "Island Media Kit"
    out = json.loads(panel_ui.ducky_ui_navigate("workflows"))
    assert out["ok"] is True and out["route"] == "workflows"
    assert calls == []  # nothing pulled to the front
    assert "error" in json.loads(panel_ui.ducky_ui_navigate("plugin_panel", "nothing"))
    assert "error" in json.loads(panel_ui.ducky_ui_navigate("nowhere"))

"""panel_chats.folders: sidebar rows and where a layout or chat lives."""

from __future__ import annotations

from types import SimpleNamespace

import frontend.ui_web.panel_api as _pa
from frontend.ui_web.panel_chats import folders


def test_sidebar_context_tokens_falls_back_to_the_stored_size():
    assert folders._sidebar_context_tokens(SimpleNamespace(coding_agent_stats={"context_tokens": 7})) == 7
    assert folders._sidebar_context_tokens(SimpleNamespace()) == 0


def test_global_agents_layouts_save_with_no_island(monkeypatch):
    monkeypatch.setattr(_pa.PanelSettings, "load",
                        staticmethod(lambda: SimpleNamespace(uefn_project_root="C:/Isles/SomeIsland")))
    assert folders._layout_project_root("") is None
    assert folders._layout_project_root(folders.GLOBAL_SLUG) == ""



"""Which plugin panels are open, from both backends (``plugins/panel_presence.rs``): what one
writes to ``workspace_state`` the other reads. The Rust cases skip until the backend serves
``/__rs/plugins/panel_presence/...``; the Python cases check the move into the plugin host."""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from backend.uefn_plugins.plugin_host import panel_presence as pp


def _rust(rust_store, function: str, **body):
    status, reply = rust_store.request(f"/__rs/plugins/panel_presence/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/plugins/panel_presence yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


def _same(a: dict, b: dict) -> None:
    # `since` / `closed` are times each side took; only whether they are set must agree.
    assert {k: v for k, v in a.items() if k not in ("since", "closed")} == {k: v for k, v in b.items() if k not in ("since", "closed")}
    assert bool(a["since"]) == bool(b["since"]) and bool(a["closed"]) == bool(b["closed"])


def test_a_tab_noted_by_one_reads_the_same_from_the_other(rust_store) -> None:
    pp.forget_all()
    pp.note_panel("main", "plugin:Forge:board~2", visible=False)
    _rust(rust_store, "note_panel", window_id="w2", tab_id="plugin:forge:notes", visible=True)
    _same(_rust(rust_store, "panel_state", plugin_id="forge"), pp.panel_state("forge"))
    assert pp.panel_state("forge")["panels"] == ["board", "notes"] and pp.panel_state("forge")["visible"] is True
    _rust(rust_store, "note_panel", window_id="w2", tab_id="plugin:forge:notes", visible=False, open=False)
    _same(_rust(rust_store, "panel_state", plugin_id="forge"), pp.panel_state("forge"))
    assert pp.panel_state("forge")["closed"] > 0 and pp.panel_state("forge")["visible"] is False
    _rust(rust_store, "note_panel", window_id="", tab_id="chat:abc", visible=True)
    assert _rust(rust_store, "forget_all") == 1
    assert pp.panel_state("forge") == {"open": False, "visible": False, "since": 0.0, "closed": 0.0, "panels": []}


@pytest.mark.parametrize("tab", ["plugin:Forge:main~2", "plugin:forge", "chat:a:b", ""])
def test_tab_ids_parse_the_same(rust_store, tab) -> None:
    assert _rust(rust_store, "tab_plugin", tab_id=tab) == pp.tab_plugin(tab)


def test_the_local_folder_is_the_same_path(rust_store) -> None:
    made = _rust(rust_store, "plugin_local_dir", plugin_id="My Forge!", name=" thumbs / v2 ")
    assert os.path.normcase(made) == os.path.normcase(str(pp.plugin_local_dir("My Forge!", " thumbs / v2 ")))
    _rust(rust_store, "erase_plugin_local", plugin_id="my forge")
    assert not Path(made).exists()


def test_old_paths_reach_the_plugin_host() -> None:
    import backend.uefn_plugins.panel_presence as old
    from backend.uefn_plugins import webview
    from backend.uefn_plugins.plugin_host import ui_panels

    assert old is pp and Path(pp.__file__).parent.name == "plugin_host"
    assert webview.merge_ui_panels is ui_panels.merge_ui_panels and webview.sanitize_entry is ui_panels.sanitize_entry


def test_panel_rows_are_read_in_the_host(tmp_path) -> None:
    from backend.uefn_plugins.plugin_host.ui_panels import merge_ui_panels, sanitize_entry

    (tmp_path / "ui").mkdir()
    (tmp_path / "ui" / "index.html").write_text("<p>", encoding="utf-8")
    assert sanitize_entry("../x", tmp_path) is None and sanitize_entry("ui\\index.html", tmp_path) == "ui/index.html"
    rows = merge_ui_panels({"ui.panels": [{"id": "Main"}, {"id": "9bad"}, {"id": "gone", "entry": "nope.html"}]}, "forge", tmp_path)
    assert rows == [{"id": "main", "title": "main", "icon": "duck", "entry": "ui/index.html", "plugin_id": "forge"}]

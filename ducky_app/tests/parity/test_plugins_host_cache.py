"""A plugin's cache and prefs from both backends (``plugins/host_cache.rs``): what one writes
the other reads, sealed the same way, on a temp data folder. Skips until the backend serves
``/__rs/plugins/host_cache/...``."""

from __future__ import annotations

import pytest

from backend.uefn_plugins.plugin_host import panel_methods
from frontend.ui_web import plugin_host_api as host


def _where(plugin: str = "board") -> dict:
    answer = panel_methods.plugin_cache_where(plugin)
    assert answer["ok"] and answer["db"], answer
    return {"account": answer["account"], "scope": answer["scope"], "closed": answer["closed"]}


def _rust(rust_store, function: str, **body):
    status, reply = rust_store.request(f"/__rs/plugins/host_cache/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/plugins/host_cache yet")
    assert status == 200 and reply["ok"] is True, reply
    return reply["result"]


def test_a_cache_doc_reads_the_same_from_both(rust_store) -> None:
    at = _where()
    host.cache_set("board", "Scottish Gaelic", {"a": 1, "é": [True, None]})
    assert _rust(rust_store, "cache_get", plugin_id="board", key="Scottish Gaelic", **at) == {"a": 1, "é": [True, None]}
    _rust(rust_store, "cache_set", plugin_id="board", key="move/1", data={"o": "x"}, **at)
    assert host.cache_get("board", "move/1") == {"o": "x"}
    assert _rust(rust_store, "cache_get", plugin_id="board", key="missing", **at) == {}
    closed = {**at, "closed": True}
    assert _rust(rust_store, "cache_get", plugin_id="board", key="move/1", **closed) == {}


def test_a_cache_clear_clears_the_same_keys(rust_store) -> None:
    at = _where()
    for key in ("vf_chinese_a", "vf_chinese_b", "vf_greek", "other"):
        host.cache_set("board", key, {"k": key})
    assert _rust(rust_store, "cache_clear", plugin_id="board", key="vf_chinese_*", **at) == {"ok": True, "cleared": ["vf_chinese_a", "vf_chinese_b"]}
    assert _rust(rust_store, "cache_clear", plugin_id="board", key="other", **at) == {"ok": True, "cleared": ["other"]}
    assert _rust(rust_store, "cache_clear", plugin_id="board", key="", **at) == {"ok": True, "cleared": ["vf_greek"]}
    assert host.cache_get("board", "vf_greek") == {}


def test_prefs_merge_the_same_from_both(rust_store) -> None:
    at = _where()
    host.prefs_plugin_set("board", {"zoom": 2, "dark": True, "bad": [1]})
    host.prefs_plugin_set("notes", {"font": "mono"})
    assert _rust(rust_store, "prefs_all_get", plugin_id="board", **at) == host.prefs_all_get()
    answer = _rust(rust_store, "prefs_plugin_set", plugin_id="board", prefs={"zoom": 3, "gone": None}, **at)
    assert answer == {"ok": True, "prefs": {"board": {"zoom": 3}, "notes": {"font": "mono"}}}
    assert host.prefs_all_get() == answer["prefs"]


def test_the_sidecar_names_the_local_scope_for_every_plugin(tmp_path, monkeypatch) -> None:
    from backend.store import db

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    db.reset_for_tests()
    every = panel_methods.plugin_cache_where(every=True)
    assert every["ok"] and every["db"] and every["moved"] == {}
    assert _where() == {"account": every["account"], "scope": every["scope"], "closed": False}
    assert panel_methods.plugin_cache_where("!!") == {"ok": False, "error": "plugin_id required"}

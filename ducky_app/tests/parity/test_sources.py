"""Plugin-listed rows from both backends (``sources/project.rs`` against
``project_sources.py``, ``sources/reference.rs`` against ``reference_sources.py``), on fake
sources and fake plugin replies; project paths are temp folders. Skips until the backend
serves ``/__rs/sources/...``."""

from __future__ import annotations

import pytest

from backend.uefn_plugins.plugin_host.testing import patch_host
from backend.uefn_plugins.project_sources import list_plugin_projects
from backend.uefn_plugins.reference_sources import list_plugin_references, refresh_events

from .parity_harness import plain


def _rust(rust_store, function: str, **body):
    status, reply = rust_store.request(f"/__rs/sources/{function}", body)
    if status == 404:
        pytest.skip("Ducky-Backend does not serve /__rs/sources yet")
    assert status == 200, reply
    assert reply["ok"] is True, reply
    return reply["result"]


def _patch(monkeypatch, getter: str, sources, replies) -> None:
    def call(_pid, method, _params):
        answer = replies[method]  # a method not there raises, as a plugin that fails
        if isinstance(answer, dict) and "__raise" in answer:
            raise RuntimeError(answer["__raise"])
        return answer

    patch_host(monkeypatch, getter, lambda: sources)
    patch_host(monkeypatch, "call_panel_rpc", call)


REF_SOURCES = [
    {"id": "boards", "rpc": "boards", "panel": " Board ", "label": "Kanban", "icon": "data:image/svg+xml;base64,AA",
     "plugin_id": "kanban", "refresh_on": ["kanban_changed", "bad event!", 7, "a:b.c-d"]},
    {"id": "broken", "rpc": "boom", "panel": "main", "plugin_id": "other", "refresh_on": "notes_changed"},
    {"id": "missing", "rpc": "gone", "panel": "main", "plugin_id": "ghost"},
    {"id": "wrapped", "rpc": "wrapped", "panel": "main", "trigger": "@", "plugin_id": "people", "group": "  "},
    {"id": "rows", "rpc": "rows", "panel": "Main", "plugin_id": "notes", "icon": "📝", "trigger": "/"},
    {"id": "odd", "rpc": "odd", "panel": "p", "plugin_id": "odd", "group": "", "label": "Odd label"},
]
REF_REPLIES = {
    "boards": [
        {"id": "b123", "label": "Limo backlog", "description": "12 cards"},
        {"id": "bad id!", "label": "Dropped: the id can't go in a link"},
        {"id": "b9", "name": "Art", "icon": "🎨"},
        {"id": " padded ", "label": "  Spaces  ", "description": "x" * 300, "icon": "HTTPS://e.com/i.png"},
        {"id": "nolabel"},
        {"id": 42, "label": "Number id", "icon": "too long to be an emoji"},
        "junk",
    ],
    "boom": {"__raise": "plugin crashed"},
    "wrapped": {"items": [{"id": "p1", "label": "Mr Apple"}]},
    "rows": {"items": [], "rows": [{"id": "n.1", "label": "Note", "icon": ""}]},
    "odd": [{"id": f"i{n}", "label": f"Item {n}"} for n in range(250)],
}


def test_refresh_events_are_pythons(rust_store, monkeypatch) -> None:
    _patch(monkeypatch, "get_reference_sources", REF_SOURCES, REF_REPLIES)
    assert _rust(rust_store, "refresh_events", sources=REF_SOURCES) == refresh_events()


def test_plugin_references_are_pythons(rust_store, monkeypatch) -> None:
    _patch(monkeypatch, "get_reference_sources", REF_SOURCES, REF_REPLIES)
    want = plain(list_plugin_references())
    assert len(want) > 200  # the 200-row cap is per source
    assert _rust(rust_store, "references", sources=REF_SOURCES, replies=REF_REPLIES) == want


def test_plugin_projects_are_pythons(rust_store, monkeypatch, tmp_path) -> None:
    roblox = tmp_path / "Rojo Game"
    roblox.mkdir()
    (roblox / "default.project.json").write_text("{}")
    godot = tmp_path / "godot"
    godot.mkdir()
    (godot / "project.godot").write_text("")
    sources = [
        {"id": "rojo", "label": "Rojo", "rpc": "rojo", "icon": "data:image/png;base64,AA", "plugin_id": "roblox"},
        {"id": "broken", "rpc": "boom", "plugin_id": "bad"},
        {"id": "dicty", "rpc": "dicty", "plugin_id": "dict", "label": ""},
    ]
    replies = {
        "rojo": [
            {"path": str(roblox), "thumbnail_url": "https://e.com/t.png"},
            {"path": str(godot / ".." / "godot"), "name": "Named"},
            {"path": str(tmp_path / "not there"), "flavor": "unity"},
            {"path": "   "},
            {"name": "no path"},
            "junk",
        ],
        "boom": {"__raise": "plugin crashed"},
        "dicty": {"items": [{"path": str(roblox)}]},
    }
    _patch(monkeypatch, "get_project_sources", sources, replies)
    want = plain(list_plugin_projects())
    assert [len(part) for part in want] == [3, 3]
    assert _rust(rust_store, "projects", sources=sources, replies=replies) == want

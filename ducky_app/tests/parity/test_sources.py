"""Plugin-listed rows (``sources/project.rs`` against ``project_sources.py``;
``sources/reference.rs`` against the rows written out here), on fake sources and fake
plugin replies; project paths are temp folders."""

from __future__ import annotations

import pytest

from backend.uefn_plugins.plugin_host.testing import patch_host
from backend.uefn_plugins.project_sources import list_plugin_projects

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


def _ref(where: str, label: str, group: str, *, trigger: str = "/", **more) -> dict:
    link = f"plugin:{where}"
    return {"trigger": trigger, "id": link, "label": label, "group": group, "href": link,
            "plugin_id": where.split("/")[0], **more}


def test_refresh_events_are_the_sources_own(rust_store) -> None:
    assert _rust(rust_store, "refresh_events", sources=REF_SOURCES) == ["a:b.c-d", "kanban_changed", "notes_changed"]


def test_plugin_references(rust_store) -> None:
    svg = "data:image/svg+xml;base64,AA"
    assert _rust(rust_store, "references", sources=REF_SOURCES, replies=REF_REPLIES) == [
        _ref("kanban/board:b123", "Limo backlog", "Kanban", description="12 cards", icon_url=svg),
        _ref("kanban/board:b9", "Art", "Kanban", icon_url="🎨"),
        _ref("kanban/board:padded", "Spaces", "Kanban", description="x" * 200, icon_url="HTTPS://e.com/i.png"),
        _ref("kanban/board:42", "Number id", "Kanban", icon_url=svg),
        _ref("people/main:p1", "Mr Apple", "Plugins", trigger="@"),
        _ref("notes/main:n.1", "Note", "notes", icon_url="📝"),
        *(_ref(f"odd/p:i{n}", f"Item {n}", "Odd label") for n in range(200)),  # the cap is per source
    ]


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

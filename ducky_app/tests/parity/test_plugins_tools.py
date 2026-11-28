"""The Rust Store and chat tools (``plugins/tools.rs``, ``api/chats/tools.rs``) against Python.

The Rust unit tests pin the catalog filter, the category counts and the chat-read shape;
these check Python gives those same answers, and that every Rust tool is a contract tool.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
BACKEND = ROOT / "native_launcher" / "crates" / "backend" / "src"
CONTRACT = ROOT / "ducky_app" / "backend" / "tools" / "tool_contract.json"

ROWS = [
    {"slug": "blender", "name": "Blender", "kind": "plugin", "state": "installed", "categories": ["3D", "Plugins"],
     "tags": ["mesh"], "icon_data_url": "data:x"},
    {"slug": "verse", "name": "Verse", "kind": "skill", "state": "available", "category": "skills", "description": "Write Verse"},
    "not a row",
]


def _rust_tools(rel: str) -> list[str]:
    return re.findall(r'tool!\("([a-z_]+)"', (BACKEND / rel).read_text(encoding="utf-8"))


def test_every_rust_tool_is_a_contract_tool():
    contract = json.loads(CONTRACT.read_text(encoding="utf-8"))
    names = _rust_tools("plugins/tools.rs") + _rust_tools("api/chats/tools.rs")
    assert len(names) == 13
    assert [n for n in names if n not in contract] == []


def test_catalog_filter_matches_the_rust_unit_test():
    from backend.tools.panel.panel_store import filter_catalog_items

    everything = filter_catalog_items(ROWS)
    assert len(everything) == 2 and "icon_data_url" not in everything[0]
    assert filter_catalog_items(ROWS, query="MESH")[0]["slug"] == "blender"
    assert filter_catalog_items(ROWS, category="skills")[0]["slug"] == "verse"
    assert len(filter_catalog_items(ROWS, category="3d", kind="plugin", state="installed")) == 1
    assert filter_catalog_items(ROWS, query="write", kind="plugin") == []


def test_categories_match_the_rust_unit_test():
    from backend.tools.panel.panel_store import _categories_from_items

    assert _categories_from_items(ROWS) == [{"id": "3d", "count": 1}, {"id": "plugins", "count": 1}, {"id": "skills", "count": 1}]
    assert _categories_from_items([{"kind": "Skill"}]) == [{"id": "skill", "count": 1}]


def test_chat_read_shape_matches_the_rust_unit_test():
    from backend.tools.panel import ducky_panel

    long = "x" * (ducky_panel._MAX_MESSAGE_CHARS + 5)
    out = ducky_panel._serialize_messages([
        {"role": "user", "content": "hi", "ts": 1.5},
        {"role": "assistant", "content": " ", "blocks": [{"type": "text", "text": "a"}, {"type": "tool_call", "name": "t"}]},
        {"role": "assistant", "content": long},
    ])
    assert out[0] == {"role": "user", "content": "hi", "ts": 1.5}
    assert out[1] == {"role": "tool", "name": "t", "status": "?", "ts": None}
    assert len(out[2]["content"]) == ducky_panel._MAX_MESSAGE_CHARS and out[2]["content"].endswith("…")

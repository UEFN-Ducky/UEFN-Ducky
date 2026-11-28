"""The Rust Store, AI-plugin, MCP-settings and chat tools (``plugins/tools.rs``,
``plugins/ai_drafts.rs``, ``plugins/mcp_tools.rs``, ``api/chats/tools.rs``) against Python.

The Rust unit tests pin the catalog filter, the category counts, the chat-read shape, the
Archive tree and the draft files; these check Python gives those same answers, and that
every Rust tool is a contract tool. Drafts live in a temp folder, never the person's.
"""

from __future__ import annotations

import json
import re
from pathlib import Path

import pytest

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


FILES = ("plugins/tools.rs", "plugins/ai_drafts.rs", "plugins/mcp_tools.rs", "api/chats/tools.rs")


def test_every_rust_tool_is_a_contract_tool():
    contract = json.loads(CONTRACT.read_text(encoding="utf-8"))
    names = [n for rel in FILES for n in _rust_tools(rel)]
    assert len(names) == len(set(names)) == 41
    assert [n for n in names if n not in contract] == []
    # Every plugin and MCP-settings tool of the contract runs in Rust.
    wanted = {n for n in contract if n.startswith(("ducky_plugin_", "ducky_mcp_"))} | {"ducky_list_archive", "ducky_list_projects"}
    assert sorted(wanted - set(names)) == []


def test_the_sidecar_has_every_method_the_rust_tools_call():
    from backend.uefn_plugins.plugin_host import panel_methods

    called = set(re.findall(r'"(ai_plugin_\w+|mcp_tool)"', (BACKEND / "plugins/ai_drafts.rs").read_text(encoding="utf-8")))
    called |= set(re.findall(r'"(mcp_tool)"', (BACKEND / "plugins/mcp_tools.rs").read_text(encoding="utf-8")))
    assert called and sorted(called - set(panel_methods.METHODS)) == []
    mcp = set(re.findall(r'tool!\("(ducky_mcp_\w+)"', (BACKEND / "plugins/mcp_tools.rs").read_text(encoding="utf-8")))
    assert mcp == set(panel_methods.MCP_TOOLS)
    assert panel_methods.mcp_tool("ducky_plugin_list")["ok"] is False


@pytest.fixture
def drafts(tmp_path, monkeypatch):
    """Drafts, locks and writer notes in a temp folder."""
    import frontend.app_paths
    from backend.uefn_plugins import store

    monkeypatch.setattr(store, "appdata_ai_plugins_dir", lambda: tmp_path / "ai_plugins")
    monkeypatch.setattr(store, "load_plugin_manifest", lambda _pid: None)
    monkeypatch.setattr(store, "note_draft_creator", lambda _pid: None)
    monkeypatch.setattr(frontend.app_paths, "resolve_app_data_dir", lambda: tmp_path)
    return tmp_path


def test_a_scaffold_writes_what_the_rust_one_writes(drafts):
    from backend.tools.panel import panel_ai_plugins as ai

    made = ai.scaffold_ai_plugin("my-tool", data_sharing=True)
    assert made["manifest"]["label"] == "My Tool" and made["manifest"]["data_sharing"] is True
    assert made["manifest"]["contributes"]["agent.tools"]["intent_pattern"] == r"\\bmy-tool\\b"
    assert ai.list_ai_plugin_drafts("my-tool")["files"] == ["backend/__init__.py", "plugin.json", "skills/my-tool/SKILL.md"]
    rust = (BACKEND / "plugins/ai_drafts.rs").read_text(encoding="utf-8")
    stub = re.search(r'const REGISTER_STUB: &str = r#"(.*?)"#;', rust, re.S).group(1)
    assert stub.replace("<PID>", "my-tool").replace("<FN>", "my_tool") == ai._register_stub("my-tool")
    assert ai.scaffold_ai_plugin("my-tool")["ok"] is False


def test_a_stale_write_is_refused_as_in_rust(drafts, monkeypatch):
    from backend.tools.panel import panel_ai_plugins as ai

    ai.scaffold_ai_plugin("p")
    monkeypatch.setattr(ai, "_me", lambda: ("a", "seat a"))
    assert ai.write_ai_plugin_file("p", "x.py", "one")["ok"]
    monkeypatch.setattr(ai, "_me", lambda: ("b", "seat b"))
    refused = ai.write_ai_plugin_file("p", "x.py", "two")
    assert refused["stale"] and refused["error"].startswith("NOT SAVED: seat a (chat a) just now saved this version")
    read = ai.read_ai_plugin_file("p", "x.py")
    assert read["content"] == "one\n" and read["last_changed_by"]["name"] == "seat a"
    assert ai.edit_ai_plugin_file("p", "x.py", "one", "three")["replacements"] == 1
    assert ai.write_ai_plugin_file("p", "k.env", "s")["error"] == "refusing secret-looking file: k.env"
    assert ai.move_ai_plugin_file("p", "plugin.json", "x.json")["error"] == "plugin.json stays where it is: edit it instead"
    assert ai.move_ai_plugin_file("p", "skills", "skills/inner")["error"] == "a folder can't move inside itself"


def test_a_read_slice_matches_the_rust_unit_test():
    from backend.tools.panel.panel_ai_plugins import _read_slice

    body = "def first():\n" + "    x = 1\n" * 6000
    out = _read_slice("p", "a.py", body, 0, 0)
    assert out["partial"] and out["outline"] == ["1: def first():"]
    assert _read_slice("p", "a.py", "a\nb\nc\n", 2, 9)["content"] == "b\nc\n"
    assert _read_slice("p", "a.py", "a\n", 3, 0)["error"] == "no lines 3-1: the file has 1 lines"


def test_the_archive_tree_matches_the_rust_unit_test():
    from backend.tools.panel.archive_tree import archive_tree

    rows = [{"id": i, "parent_conv_id": p} for i, p in (("g", ""), ("a", "g"), ("b", "a"), ("x", "gone"), ("l1", "l2"), ("l2", "l1"))]
    tree = archive_tree(rows)
    assert [n["id"] for n in tree] == ["g", "x", "l1"]
    assert tree[0]["inside_count"] == 2 and tree[0]["inside"][0]["inside"][0]["id"] == "b"
    assert tree[2]["inside"][0]["id"] == "l2"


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

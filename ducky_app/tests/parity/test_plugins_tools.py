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


def test_team_units_answer_as_the_python_tools(monkeypatch):
    """``plugins::panel_methods::team_status`` / ``team_lock`` forward these two sidecar methods."""
    from backend.tools.panel import panel_plugin_data
    from backend.uefn_plugins import spaces
    from backend.uefn_plugins.plugin_host import panel_methods

    rust = (BACKEND / "plugins/panel_methods.rs").read_text(encoding="utf-8")
    assert {"ai_plugin_team_status", "ai_plugin_team_lock"} <= set(re.findall(r'"(ai_plugin_\w+)"', rust)) <= set(panel_methods.METHODS)
    assert '"action must be acquire or release"' in rust and '"invalid plugin id: {}"' in rust
    monkeypatch.setattr(panel_plugin_data, "_team_summary", lambda pid: {"scope": {"kind": "personal"}, "state": "ok"})
    assert panel_methods.ai_plugin_team_status(" notes ") == {"ok": True, "plugin": "notes", "scope": {"kind": "personal"}, "state": "ok"}
    assert json.loads(panel_plugin_data.ducky_team_status("notes")) == panel_methods.ai_plugin_team_status("notes")

    def refuse(pid, unit, action):
        raise PermissionError(f"{unit} is held by Sam")

    monkeypatch.setattr(spaces, "team_lock", refuse)
    assert panel_methods.ai_plugin_team_lock("notes", "doc:a") == {"ok": False, "error": "doc:a is held by Sam"}
    assert json.loads(panel_plugin_data.ducky_team_lock("notes", "doc:a")) == panel_methods.ai_plugin_team_lock("notes", "doc:a")
    monkeypatch.setattr(spaces, "team_lock", lambda pid, unit, action: {"ok": True, "unit": unit, "action": action})
    assert panel_methods.ai_plugin_team_lock("notes", "doc:a", "release") == {"ok": True, "unit": "doc:a", "action": "release"}
    assert json.loads(panel_plugin_data.ducky_team_lock("notes", "doc:a", "sideways")) == {"ok": False, "error": "action must be acquire or release"}


def test_a_group_is_reused_as_the_rust_group_find_or_create_reuses_it(monkeypatch):
    """Same name inside the caller's folder wins; archived groups and plain folders are skipped."""
    from types import SimpleNamespace

    import frontend.ui_web.panel_api as _pa
    from frontend.ui_web.chats import conversations, folders as chat_folders
    from frontend.ui_web.panel_chats import groups

    folders = [
        SimpleNamespace(id="plain", name="Team", parent_id="", group_hub_id=""),
        SimpleNamespace(id="old", name="Team", parent_id="archive", group_hub_id="h0"),
        SimpleNamespace(id="top", name="Team", parent_id="", group_hub_id="h1"),
        SimpleNamespace(id="inner", name="Team", parent_id="outer", group_hub_id="h2"),
    ]
    hubs = {h: SimpleNamespace(id=h, title="Team", is_group=True, leader_conv_id=" l ", group_members=None, folder_id="")
            for h in ("h0", "h1", "h2")}
    monkeypatch.setattr(_pa, "load_folders", lambda root=None: folders)
    monkeypatch.setattr(_pa, "load_conversation", lambda cid, project_root=None: hubs.get(cid))
    monkeypatch.setattr(chat_folders, "folder_project_slug", lambda fid: "")
    monkeypatch.setattr(conversations, "conversation_project_slug", lambda cid: "")
    want = {"ok": True, "id": "h2", "title": "Team", "is_group": True, "leader_conv_id": "l", "group_members": [], "folder_id": "inner", "reused": True}
    assert groups.group_find_or_create(None, name=" Team ", folder_id="outer") == want
    assert groups.group_find_or_create(None, name="Team")["id"] == "h1"
    rust = (BACKEND / "api/chats/groups.rs").read_text(encoding="utf-8")
    for refusal in ("Not a group chat", "Conversation not found", "Cannot add a group hub as a leaf member", "Group has no folder", "Lane not kept: {}"):
        assert f'"{refusal}"' in rust
    assert "sort_by_key(|folder| folder.parent_id.trim() != parent)" in rust


def test_a_release_run_is_held_and_noted_as_the_rust_releases_unit_tests(tmp_path, monkeypatch):
    """``plugins/releases.rs`` against ``panel_ai_plugins``: the same record, refusal and note
    lines. No release starts: the live run is a stand-in, nothing is published."""
    from backend.automations import live_runs
    from backend.tools.panel import panel_ai_plugins as p

    runs: list[dict] = []
    notes: list[tuple[str, str, str]] = []
    monkeypatch.setattr(p, "_releases_dir", lambda: tmp_path / ".releases")
    monkeypatch.setattr(live_runs, "runs", lambda wid="": [r for r in runs if r["id"] == wid])
    monkeypatch.setattr(p, "_append_step_note", lambda c, s, line: notes.append((c, s, line)))
    out = p.start_release_run("Island-Media-Kit", "wf", "7f3a", chat_id="lead", step_id="s1")
    assert out == {"ok": True, "plugin": "island-media-kit", "workflow_id": "wf", "run_id": "7f3a", "chat_id": "lead", "step_id": "s1", "clone": ""}
    assert notes == [("lead", "s1", "Release workflow run `7f3a` started.")]
    runs.append({"id": "wf", "run": "7f3a", "state": "started", "events": []})
    assert p.release_busy("island-media-kit") == "release workflow 7f3a is running"
    assert p.release_busy("island-media-kit", run_id="7f3a") == ""
    runs[0].update(state="error", events=[{"type": "workflow_run", "error": "first"}, {"type": "workflow_step", "error": "x"},
                                          {"type": "workflow_run", "error": "boom"}])
    assert p.release_busy("island-media-kit") == ""
    assert notes[-1] == ("lead", "s1", "workflow run 7f3a FAILED: boom")
    assert p.finish_release_run("island-media-kit") == {"ok": False, "error": "no release run recorded"}
    rust = (BACKEND / "plugins/releases.rs").read_text(encoding="utf-8")
    for line in ("Release workflow run `{run_id}` started.", "release workflow {} is running", "workflow run 7f3a FAILED: boom",
                 "no release run recorded", '"done" => "PASSED"', '"error" => "FAILED"', '"stopped" => "STOPPED"'):
        assert line in rust


def test_a_chats_name_and_top_team_are_read_as_agent_maker_reads_them(monkeypatch):
    """``api::chats::for_teams::chat_name_and_team`` is ``_agent_maker``'s chat part."""
    from types import SimpleNamespace

    from backend.tools.panel import panel_automations, panel_ui
    from frontend.ui_web import group_orchestrator
    from frontend.ui_web.chats import conversations

    convs = {
        "m1": SimpleNamespace(id="m1", title="", ducky_name=" Timeline Editing ", parent_conv_id="inner"),
        "inner": SimpleNamespace(id="inner", title="Inner", is_group=True),
        "outer": SimpleNamespace(id="outer", title=" Island Media Kit Delivery ", is_group=True),
    }
    monkeypatch.setattr(panel_ui, "_resolve_ask_user_conv_id", lambda: "m1")
    monkeypatch.setattr(conversations, "load_conversation", lambda cid, **kw: convs.get(cid))
    monkeypatch.setattr(group_orchestrator, "_hub_chain", lambda hub: [(hub, [], []), ("outer", ["Inner"], [hub])])
    assert panel_automations._agent_maker() == ("m1", "Timeline Editing", "Island Media Kit Delivery")
    rust = (BACKEND / "api/chats/for_teams.rs").read_text(encoding="utf-8")
    assert 'chain(&sb.folders().await?, &hub).last()' in rust and '[&chat["title"], &chat["ducky_name"]]' in rust


def test_available_duckies_match_the_rust_unit_test(monkeypatch):
    """``for_teams::list_agent_profiles_available``: shipped first, then custom in the order
    made, archived ones in, deleted ones out (the rows of the Rust unit test)."""
    from frontend import agent_profiles as ap

    shipped = [ap._normalize_profile({"id": i, "name": i.upper(), "kind": "bundled"}, bundled=True) for i in ("a", "b", "c")]
    rows = [
        {"id": "b", "kind": "bundled", "data": {}, "archived": True, "deleted": True},
        {"id": "c", "kind": "bundled", "data": {}, "archived": True, "deleted": False},
        {"id": "x", "kind": "custom", "data": {"name": "X"}, "archived": True, "deleted": False},
        {"id": "y", "kind": "custom", "data": {"name": "Y"}, "archived": False, "deleted": True},
        {"id": "z", "kind": "custom", "data": {"name": "Z"}, "archived": False, "deleted": False},
    ]
    monkeypatch.setattr(ap, "_load_rows", lambda: rows)
    monkeypatch.setattr(ap, "_load_bundled_raw", lambda: shipped)
    assert [p["id"] for p in ap.list_agent_profiles_available()] == ["a", "c", "x", "z"]
    rust = (BACKEND / "api/chats/for_teams.rs").read_text(encoding="utf-8")
    assert 'assert_eq!(ids, ["a", "c", "x", "z"]);' in rust

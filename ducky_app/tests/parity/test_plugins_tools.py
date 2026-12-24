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
    found = re.findall(r'tool!\("([a-z_]+)"|\("([a-z_]+)", \(\|args: Value', (BACKEND / rel).read_text(encoding="utf-8"))
    return [a or b for a, b in found]


FILES = ("plugins/tools.rs", "plugins/ai_drafts.rs", "plugins/mcp_tools.rs", "plugins/general_tools.rs", "api/chats/tools.rs")


def test_every_rust_tool_is_a_contract_tool():
    contract = json.loads(CONTRACT.read_text(encoding="utf-8"))
    names = [n for rel in FILES for n in _rust_tools(rel)]
    assert len(names) == len(set(names)) == 50
    # ducky_memory_overview runs in Rust (74e69ac74) but is the `uefn` plugin's tool, listed by it,
    # not by the contract (as Rust's every_rust_tool_is_in_the_contract skips it).
    assert [n for n in names if n not in contract and n != "ducky_memory_overview"] == []
    # Every plugin and MCP-settings tool of the contract runs in Rust.
    wanted = {n for n in contract if n.startswith(("ducky_plugin_", "ducky_mcp_", "ducky_storage_"))}
    wanted |= {"ducky_list_archive", "ducky_list_projects", "ducky_find", "ducky_generate_image"}
    assert sorted(wanted - set(names)) == []


def test_the_sidecar_has_every_method_the_rust_tools_call():
    from backend.uefn_plugins.plugin_host import panel_methods

    called = set(re.findall(r'"(ai_plugin_\w+|mcp_tool)"', (BACKEND / "plugins/ai_drafts.rs").read_text(encoding="utf-8")))
    called |= set(re.findall(r'"(mcp_tool)"', (BACKEND / "plugins/mcp_tools.rs").read_text(encoding="utf-8")))
    general = set(re.findall(r'forward\(app\(\)\?, "(\w+)"', (BACKEND / "plugins/general_tools.rs").read_text(encoding="utf-8")))
    assert len(general) == 6
    called |= general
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
    # Both start a draft from the same files.
    for name in ("backend.py.txt", "panel.html"):
        assert f'tools/panel/plugin_stubs/{name}");' in rust and (ai.PLUGIN_STUBS / name).is_file()
    assert '"item", ident=key' in ai._register_stub("my-tool") and "my_tool_save" in ai._register_stub("my-tool")
    tab = ai.scaffold_ai_plugin("my-tab", panel=True)
    assert tab["manifest"]["contributes"]["ui.panels"][0]["entry"] == "ui/index.html"
    assert "ui/index.html" in ai.list_ai_plugin_drafts("my-tab")["files"]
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
    fake = lambda pid: {"scope": {"kind": "personal"}, "state": "ok"}  # noqa: E731
    # The sidecar calls the public name, the app tool the private one: the same fake for both.
    monkeypatch.setattr(panel_plugin_data, "team_summary", fake)
    monkeypatch.setattr(panel_plugin_data, "_team_summary", fake)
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


@pytest.fixture
def storage(monkeypatch):
    """General storage as an in-memory stand-in: nothing leaves the test."""
    from backend.uefn_plugins import general_storage as gs

    kept = {"n1": {"id": "n1", "kind": "note", "name": "todo", "folder": "", "text": "hi"},
            "f1": {"id": "f1", "kind": "file", "name": "a.png", "folder": "Promo"}}
    data = {"f1": b"\x89PNG bytes"}
    calls: list[tuple] = []

    def get(item_id, with_data=False):
        row = kept.get(item_id)
        return None if row is None else {**row, **({"data": data.get(item_id)} if with_data else {})}

    monkeypatch.setattr(gs, "where", lambda: {"kind": "personal", "label": "Local"})
    monkeypatch.setattr(gs, "items", lambda folder="", query="": [r for r in kept.values() if query in r["name"]])
    monkeypatch.setattr(gs, "get", get)
    monkeypatch.setattr(gs, "find", lambda name, folder="": next(({**r} for r in kept.values() if r["name"] == name), None))
    monkeypatch.setattr(gs, "put_file", lambda name, raw, folder="", by="": calls.append(("file", name, raw, folder, by)) or {"ok": True, "id": "new"})
    monkeypatch.setattr(gs, "put_value", lambda name, value, folder="", by="": calls.append(("value", name, value, folder, by)) or {"ok": True, "id": "new"})
    monkeypatch.setattr(gs, "delete", lambda item_id: {"ok": item_id in kept, "id": item_id})
    return calls


def _tool(fn, *args, **kwargs):
    return json.loads(fn(*args, **kwargs))


def test_storage_list_answers_as_the_python_tool(storage):
    from backend.tools.panel import panel_general_storage as tool
    from backend.uefn_plugins.plugin_host import panel_methods as pm

    assert pm.general_storage_list(query="a") == _tool(tool.ducky_storage_list, query="a")
    assert pm.general_storage_list()["count"] == 2
    assert '"ducky_storage_list"' in (BACKEND / "plugins/general_tools.rs").read_text(encoding="utf-8")


def test_storage_get_answers_as_the_python_tool_and_hands_rust_the_bytes(storage):
    import base64

    from backend.tools.panel import panel_general_storage as tool
    from backend.uefn_plugins.plugin_host import panel_methods as pm

    assert pm.general_storage_get(id="n1") == _tool(tool.ducky_storage_get, id="n1")
    assert pm.general_storage_get(name="todo") == _tool(tool.ducky_storage_get, name="todo")
    assert pm.general_storage_get(id="gone") == _tool(tool.ducky_storage_get, id="gone")
    by_name = pm.general_storage_get(name="a.png", with_data=True)["item"]
    assert base64.b64decode(by_name.pop("data_b64")) == b"\x89PNG bytes" and "data" not in by_name
    assert by_name == pm.general_storage_get(id="f1")["item"]
    rust = (BACKEND / "plugins/general_tools.rs").read_text(encoding="utf-8")
    assert '"That file hasn\'t reached this PC yet. Try again after a sync."' in rust
    assert 'Op::ImportOver { from: staged }' in rust and 'tool: "ducky_storage_get".into()' in rust


def test_storage_get_save_to_replaces_an_existing_file_as_the_python_tool(storage, tmp_path, monkeypatch):
    """Python saves over the file through the writer's ``import`` path op; Rust imports over
    it (``Op::ImportOver``): the same bytes on disk and the same answer, ``saved`` added."""
    from backend.tools.panel import panel_general_storage as tool
    from backend.uefn_plugins.plugin_host import panel_methods as pm
    from backend.workspace import runtime

    ops: list[tuple] = []

    class Writer:
        def path_op(self, op, path, tool="", perform=None):
            ops.append((op, path, tool))
            perform()

    monkeypatch.setattr(runtime, "get_writer", lambda: Writer())
    dest = tmp_path / "a.png"
    dest.write_bytes(b"old bytes")
    python = _tool(tool.ducky_storage_get, id="f1", save_to=str(tmp_path) + "/")
    assert dest.read_bytes() == b"\x89PNG bytes" and ops == [("import", str(dest), "ducky_storage_get")]
    sidecar = pm.general_storage_get(id="f1", with_data=True)
    sidecar["item"].pop("data_b64")
    sidecar["item"]["saved"] = str(dest)  # what read_or_save adds after the import
    assert sidecar == python
    rust = (BACKEND / "plugins/general_tools.rs").read_text(encoding="utf-8")
    assert 'found["item"]["saved"] = json!(dest.to_string_lossy());' in rust and "Op::Import {" not in rust


def test_storage_put_answers_as_the_python_tool(storage, tmp_path):
    from backend.tools.panel import panel_general_storage as tool
    from backend.uefn_plugins.plugin_host import panel_methods as pm

    src = tmp_path / "logo.png"
    src.write_bytes(b"raw")
    cases = [dict(name="n", text="hi"), dict(name="j", json_value='{"a": 1}'), dict(name="b", b64="cmF3"),
             dict(name="", source_path=str(src)), dict(name="x", source_path=str(tmp_path / "missing.png")),
             dict(name="bad", json_value="{nope"), dict(name="bad", b64="***")]
    for case in cases:
        assert pm.general_storage_put(**case) == _tool(tool.ducky_storage_put, **case), case
    assert storage[:4] == [("value", "n", "hi", "", "ducky"), ("value", "n", "hi", "", "ducky"),
                           ("value", "j", {"a": 1}, "", "ducky"), ("value", "j", {"a": 1}, "", "ducky")]
    assert ("file", "logo.png", b"raw", "", "ducky") in storage


def test_storage_delete_answers_as_the_python_tool(storage):
    from backend.tools.panel import panel_general_storage as tool
    from backend.uefn_plugins.plugin_host import panel_methods as pm

    assert pm.general_storage_delete("n1") == _tool(tool.ducky_storage_delete, "n1") == {"ok": True, "id": "n1"}
    assert pm.general_storage_delete("gone") == _tool(tool.ducky_storage_delete, "gone")


def test_find_answers_as_the_python_tool(monkeypatch):
    """Only what the person can open: the find index's own answer, passed on as it is."""
    from backend.search import find as found
    from backend.tools.panel import ducky_panel
    from backend.uefn_plugins.plugin_host import panel_methods as pm

    seen: list[tuple] = []
    monkeypatch.setattr(found, "find", lambda q, plugin="", limit=10: seen.append((q, plugin, limit)) or {"ok": True, "hits": [{"title": q}]})
    import asyncio

    python = json.loads(asyncio.run(ducky_panel.ducky_find("promo")))
    assert pm.ducky_find_items("promo", limit=0) == python == {"ok": True, "hits": [{"title": "promo"}]}
    assert seen == [("promo", "", 10), ("promo", "", 10)]
    assert "if asked == 0 { 10 } else { asked }" in (BACKEND / "plugins/general_tools.rs").read_text(encoding="utf-8")


@pytest.fixture
def makers(tmp_path, monkeypatch):
    """A fake picture maker: no paid call, the picture is a file in a temp folder."""
    from backend.automations import media
    from frontend.ui_web import generated_images as gen

    row = {"id": "gw-img", "plugin_id": "gateway", "label": "Gateway Image", "plugin": "Gateway", "node": ""}
    state = {"ready": True, "step": None}
    saved: list[dict] = []

    def run_media(kind, cfg, inputs, folder):
        if state["step"] is not None:
            return state["step"]
        out = Path(folder) / "made.png"
        out.write_bytes(b"png")
        return {"ok": True, "outputs": {"image": {"path": str(out)}}}

    def save(raw, **kw):
        path = tmp_path / "kept.png"
        path.write_bytes(raw)
        saved.append(kw)
        return {"path": str(path), "media_url": "/m/kept.png"}

    monkeypatch.setattr(media, "pick_backend", lambda kind, pick="", *, ask=False: row)
    monkeypatch.setattr(media, "is_ready", lambda r: state["ready"])
    monkeypatch.setattr(media, "why_not", lambda r, label: "Add one in Settings.")
    monkeypatch.setattr(media, "plugin_label", lambda r: "Gateway")
    monkeypatch.setattr(media, "cost_text", lambda r: "2 credits")
    monkeypatch.setattr(media, "run_media", run_media)
    monkeypatch.setattr(gen, "list_generated_images", lambda: [])
    monkeypatch.setattr(gen, "save_generated_image", save)
    monkeypatch.setattr(gen, "_mime_for", lambda p: "image/png")
    monkeypatch.setattr(gen, "_chat_of_caller", lambda: "chat-1")
    return state, saved


def _python_image(**kwargs):
    from backend.tools.core import model_picture, workspace_code

    try:
        with pytest.MonkeyPatch.context() as mp:
            mp.setattr(model_picture, "model_picture", lambda path, side=0: {"type": "image"})
            out = workspace_code.ducky_generate_image(**kwargs)
    except ValueError as exc:
        return {"ok": False, "error": str(exc)}
    return {"ok": True, **json.loads(out[0])}


def test_generate_image_answers_and_refuses_as_the_python_tool(makers):
    from backend.uefn_plugins.plugin_host import panel_methods as pm

    state, saved = makers
    made = pm.generate_image("a duck", backend="gw-img", confirm_spend=True, conv_id="chat-1")
    assert made == _python_image(prompt="a duck", backend="gw-img", confirm_spend=True)
    assert made["backend"] == "Gateway Image" and made["cost"] == "2 credits"
    assert [s["conv_id"] for s in saved] == ["chat-1", "chat-1"]
    # A yes for another maker never charges the default.
    assert pm.generate_image("a duck", confirm_spend=True) == _python_image(prompt="a duck", confirm_spend=True)
    assert pm.generate_image("a duck", confirm_spend=True)["error"].startswith("Nothing was charged.")
    state["step"] = {"ok": False, "gate": True}
    assert pm.generate_image("a duck") == _python_image(prompt="a duck")
    state["step"] = {"ok": False, "error": "maker down"}
    assert pm.generate_image("a duck", confirm_spend=True, backend="gw-img") == _python_image(prompt="a duck", confirm_spend=True, backend="gw-img")
    state["ready"] = False
    assert pm.generate_image("a duck") == _python_image(prompt="a duck")
    assert pm.generate_image("  ") == _python_image(prompt="  ")
    rust = (BACKEND / "plugins/general_tools.rs").read_text(encoding="utf-8")
    assert '"Say what the picture shows (prompt)."' in rust and '("conv_id", json!(arg_str(who, "conv_id").trim()))' in rust


def test_a_plugin_panel_is_looked_up_as_ducky_ui_navigate_does(monkeypatch):
    """``plugins::panel_methods::plugin_panel`` / ``pick_panel`` against ``panel_ui._plugin_panel``
    (a fake plugin's panels): the rows and answers of the Rust unit test."""
    from backend.tools.panel import panel_ui
    from backend.uefn_plugins.plugin_host import ui_registry

    panels = [{"plugin_id": "kit", "id": "main", "title": "Kit"}, {"plugin_id": "kit", "id": "side"}, "junk"]
    monkeypatch.setattr(ui_registry, "get_contributions", lambda: {"ui_panels": panels})
    assert panel_ui._plugin_panel(" KIT :side") == {"plugin_id": "kit", "panel_id": "side", "title": "side"}
    assert panel_ui._plugin_panel("kit:nope") == {"plugin_id": "kit", "panel_id": "main", "title": "Kit"}
    assert panel_ui._plugin_panel("gone") == {"error": "plugin 'gone' has no panel"}
    rust = (BACKEND / "plugins/panel_methods.rs").read_text(encoding="utf-8")
    for line in ('pick_panel(&contrib, " KIT :side"), json!({"plugin_id": "kit", "panel_id": "side", "title": "side"})',
                 'pick_panel(&contrib, "kit:nope"), json!({"plugin_id": "kit", "panel_id": "main", "title": "Kit"})',
                 'pick_panel(&contrib, "gone"), json!({"error": "plugin \'gone\' has no panel"})',
                 '"get_uefn_plugin_contributions"', "pub async fn plugin_panel(item_id: &str) -> Value",
                 'Some("plugins_loading")', "pub async fn loaded() -> Arc<Value>"):
        assert line in rust
    # Python's lookup waits for the load with no time limit; so does the Rust one.
    source = Path(ui_registry.__file__).read_text(encoding="utf-8")
    assert "def get_contributions() -> dict[str, Any]:\n    ensure_plugins_loaded()" in source


def test_tick_plugin_checks_give_the_lines_of_pythons_tick_gate(tmp_path, monkeypatch):
    """The ``tick_plugin_checks`` sidecar method (Rust ``plugins::panel_methods::tick_plugin_checks``)
    on a made-up plugin draft in a temp folder: the same lines as ``tick_gate.lane_plugin_issues``."""
    from backend.agent.coding_agents import tick_gate
    from backend.uefn_plugins.plugin_host import panel_methods as pm

    draft = tmp_path / "my-kit"
    (draft / "backend").mkdir(parents=True)
    (draft / "plugin.json").write_text(json.dumps({"id": "my-kit", "contributes": {"ui": {"panel": "ui/missing.html"}}}), encoding="utf-8")
    (draft / "backend" / "__init__.py").write_text("import json\nX = 0\nY = 1​\n", encoding="utf-8")
    (draft / "backend" / "broken.py").write_text("def (:\n", encoding="utf-8")
    (draft / "notes.md").write_text("ok\n", encoding="utf-8")
    outside = tmp_path / "loose.py"
    outside.write_text("Z = 1​\n", encoding="utf-8")
    files = [p.as_posix() for p in (draft / "backend" / "__init__.py", draft / "backend" / "broken.py", draft / "plugin.json",
                                     draft / "notes.md", outside)]
    monkeypatch.setattr(tick_gate, "_changed_files", lambda lane: files)
    python = tick_gate.lane_plugin_issues(["my-kit/**"])
    out = pm.tick_plugin_checks(files)
    assert out == {"ok": True, "issues": python}
    lines = out["issues"]
    assert "backend/__init__.py:3: hidden character U+200B; delete it (it changes how the code reads)." in lines
    assert any(line.startswith("backend/broken.py: ") for line in lines)
    assert "plugin.json names ui/missing.html, but that file isn't in the plugin." in lines
    assert not any("loose.py" in line for line in lines)  # not in a plugin
    assert pm.tick_plugin_checks(None) == {"ok": True, "issues": []}
    rust = (BACKEND / "plugins/panel_methods.rs").read_text(encoding="utf-8")
    assert "pub async fn tick_plugin_checks(files: &[std::path::PathBuf]) -> Result<Vec<String>, String>" in rust
    assert '"method": "tick_plugin_checks"' in rust and "tick_plugin_checks" in pm.METHODS

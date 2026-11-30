"""The skill and project memory agent tools on both backends: the same call gives the same
``CallToolResult`` and leaves the same files. Packs come from the Skills studio's fixture
tree; memory lives in temp project folders, one per backend."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from .test_skills_studio import _put_back, _tree, studio  # noqa: F401 - the shared fixture
from .test_tools_core import python_call


def _rust(rust: Any, name: str, args: dict[str, Any]) -> dict[str, Any]:
    status, reply = rust.request(f"/__rs/tools/call/{name}", {"args": args, "identity": {}})
    assert status == 200, reply
    if reply == {"error": f"{name} is not a Rust tool"}:
        pytest.skip(f"{name} is not registered in tools::table() yet")
    return reply


@pytest.fixture
def memory_tools(monkeypatch):
    """Python's project memory tools: the `uefn` Store plugin registers them and gates each call
    on it, so they are imported here with the gate open, as with the plugin on."""
    import backend.tools.uefn.memory  # noqa: F401 - registers project_memory_*
    from backend.tools.support import plugin_gate

    monkeypatch.setattr(plugin_gate, "require_plugin", lambda plugin_id: None)


@pytest.fixture
def seeded(studio):  # noqa: F811
    from backend.skills.seeding import seed_skill_packs

    seed_skill_packs()
    studio.start = _tree(studio.root)
    return studio


def test_reading_skills(seeded) -> None:
    for args in ({"pack_id": "own_pack"}, {"pack_id": "own_pack", "subskill_id": "notes"},
                 {"skill": "own_pack", "subskill": "notes", "section": "lanes"}, {"pack": "ship_a", "subskill_id": "extra", "section": "nope"},
                 {"pack_id": "no_such_pack"}, {}):
        assert _rust(seeded.rust, "skill_read_subskill", args) == python_call("skill_read_subskill", args), args


def test_listing_packs(seeded) -> None:
    assert _rust(seeded.rust, "ducky_skills_list_packs", {}) == python_call("ducky_skills_list_packs", {})


def test_setting_a_pack_refuses_what_it_cannot_set(seeded) -> None:
    for args in ({"pack_id": "no_such_pack", "enabled": True}, {"pack_id": "own_pack", "enabled": False, "scope": "weird"}):
        assert _rust(seeded.rust, "ducky_skills_set_pack", args) == python_call("ducky_skills_set_pack", args), args


def test_setting_a_pack_for_one_chat_refuses_what_it_cannot_set(seeded) -> None:
    for args in ({"pack_id": "own_pack", "enabled": False, "scope": "chat"},
                 {"pack_id": "own_pack", "enabled": False, "scope": " Chat ", "chat_id": "  "},
                 {"pack_id": "own_pack", "enabled": False, "scope": "chat", "chat_id": "no-such-chat-7c1"},
                 {"pack_id": "no_such_pack", "enabled": True, "scope": "chat", "chat_id": "no-such-chat-7c1"}):
        assert _rust(seeded.rust, "ducky_skills_set_pack", args) == python_call("ducky_skills_set_pack", args), args


def test_memory_of_an_unknown_project_name_is_refused(rust_store, memory_tools) -> None:
    # The known-project names after the colon come from each backend's own store.
    for name, args in (("project_memory_list", {"project": "No Such Island 7c1 "}), ("project_memory_get", {"project": "No Such Island 7c1 ", "name": "x"})):
        ours, theirs = _rust(rust_store, name, args), python_call(name, args)
        head = f"Error executing tool {name}: Unknown project 'No Such Island 7c1 '. Known projects: "
        assert ours["isError"] and theirs["isError"]
        assert ours["content"][0]["text"].startswith(head) and theirs["content"][0]["text"].startswith(head)
        assert ours["content"][0]["text"].endswith(" — see ducky_list_projects.")


def test_memory_of_an_island_named_by_its_content_mount(tmp_path, rust_store, memory_tools) -> None:
    # The fixture's Documents folder is where both backends look for islands.
    island = tmp_path / "Documents" / "Fortnite Projects" / "Island Folder"
    island.mkdir(parents=True)
    mount = "MountGuid7c1a9e"
    (island / "Island Folder.uefnproject").write_text(json.dumps({"title": "Island Title", "plugins": [{"name": mount, "bIsRoot": True}]}), encoding="utf-8")
    saved = python_call("project_memory_save", {"project": str(island), "name": "spawn-rules", "content": "Spawns face the bridge.", "author": "tester"})
    assert not saved["isError"], saved
    for name, args in (("project_memory_list", {"project": f" {mount.lower()} "}), ("project_memory_get", {"project": mount, "name": "spawn-rules"})):
        ours, theirs = _calm(_rust(rust_store, name, args), island), _calm(python_call(name, args), island)
        assert not theirs[0], theirs
        assert ours == theirs, name


def test_the_skill_prompt_lists_every_pack(seeded) -> None:
    assert _rust(seeded.rust, "uefn_skill", {}) == python_call("uefn_skill", {})


def test_opening_the_studio_without_a_panel_says_so(seeded) -> None:
    ours, theirs = _rust(seeded.rust, "ducky_skills_open_in_studio", {"pack_id": " own_pack "}), python_call("ducky_skills_open_in_studio", {"pack_id": " own_pack "})
    assert not ours["isError"] and not theirs["isError"]
    assert "error" in json.loads(ours["content"][0]["text"]) and "error" in json.loads(theirs["content"][0]["text"])


def test_search_needs_a_query(seeded) -> None:
    assert _rust(seeded.rust, "skill_search", {"query": "  "}) == python_call("skill_search", {"query": "  "})


_WRITES = [
    ("ducky_skills_create_pack", {"pack_id": "tool_pack", "label": "Tool Pack"}),
    ("ducky_skills_create_pack", {"pack_id": "tool_pack"}),
    ("ducky_skills_create_pack", {"pack_id": "Bad Id!"}),
    ("ducky_skills_write_subskill", {"pack_id": "own_pack", "subskill_id": "core", "body": "# Core\nMine.\n"}),
    ("ducky_skills_write_subskill", {"pack_id": "ship_a", "subskill_id": "core", "body": "x"}),
    ("ducky_skills_write_subskill", {"pack_id": "ship_a", "subskill_id": "extra", "body": "x"}),
    ("ducky_skills_write_subskill", {"pack_id": "ship_a", "subskill_id": "mine", "body": "Mine again.\n"}),
    ("ducky_skills_write_subskill", {"pack_id": "ship_a", "subskill_id": "new_one", "body": "Fresh.\n", "label": "New"}),
    ("ducky_skills_write_subskill", {"pack_id": "nope", "subskill_id": "x", "body": "x"}),
]


def test_writing_skills(seeded) -> None:
    theirs = [python_call(name, args) for name, args in _WRITES]
    their_tree = _tree(seeded.root)
    _put_back(seeded.root, seeded.start)
    ours = [_rust(seeded.rust, name, args) for name, args in _WRITES]
    assert ours == theirs
    assert _tree(seeded.root) == their_tree


_TIMES = {"updated", "created", "at", "ts", "time"}


def _calm(reply: dict[str, Any], root: Path) -> Any:
    """The answer with its project folder and clock times taken out."""
    def walk(v: Any) -> Any:
        if isinstance(v, dict):
            return {k: walk(x) for k, x in v.items() if k not in _TIMES}
        if isinstance(v, list):
            return [walk(x) for x in v]
        return v.replace(str(root), "<root>") if isinstance(v, str) else v
    text = reply["content"][0]["text"]
    try:
        return reply["isError"], walk(json.loads(text))
    except ValueError:
        return reply["isError"], walk(text)


def _memory_story(call, root: Path) -> list[Any]:
    p = str(root)
    steps = [
        ("project_memory_list", {"project": p}),
        ("project_memory_save", {"project": p, "name": "device-naming", "content": "Labels are Area_Kind_N.", "description": "Pull before naming devices", "author": "tester"}),
        ("project_memory_save", {"project": p, "name": "device-naming/doors", "content": "Doors end in _Door.", "author": "tester"}),
        ("project_memory_append", {"project": p, "name": "device-naming", "text": "Spawners too.", "author": "tester"}),
        ("project_memory_get", {"project": p, "name": "device-naming"}),
        ("project_memory_get", {"project": p, "name": "no-such-entry"}),
        ("project_memory_list", {"project": p}),
        ("project_memory_delete", {"project": p, "name": "device-naming/doors"}),
        ("project_memory_delete", {"project": p, "name": "device-naming/doors"}),
    ]
    return [_calm(call(name, args), root) for name, args in steps]


def test_project_memory(tmp_path, rust_store, memory_tools) -> None:
    # Memory is only kept for the person's projects: two islands where both backends look.
    islands = tmp_path / "Documents" / "Fortnite Projects"
    theirs_root, ours_root = islands / "python_proj", islands / "rust_proj"
    for root in (theirs_root, ours_root):
        root.mkdir(parents=True)
        (root / f"{root.name}.uefnproject").write_text(json.dumps({"title": root.name}), encoding="utf-8")
    theirs = _memory_story(python_call, theirs_root)
    ours = _memory_story(lambda name, args: _rust(rust_store, name, args), ours_root)
    assert ours == theirs

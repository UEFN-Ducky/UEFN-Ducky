"""The custom Verse template tools (``files/verse_templates.rs``): list, get, save,
delete and apply answer, and leave the template folder and the project, as Python's
``panel_verse_templates.py`` does. Both backends share the test's temp app data folder;
the project is a temp plain folder. Rust runs them through ``/__rs/files/tool``."""

from __future__ import annotations

import json
import re
import shutil
from pathlib import Path
from typing import Any

import pytest

from .test_files_tools import rust_tool, selected  # noqa: F401 - selected is a fixture
from .test_tools_core import _files, _reset, project, python_call  # noqa: F401 - project is a fixture

_ID = re.compile(r"custom:[0-9a-f]{12}")
_SEEDED = {
    "aaaaaaaa1111.json": {"id": "custom:aaaaaaaa1111", "name": "Zebra device", "icon": "🦓", "content": "z := 1\n", "kind": "custom"},
    "bbbbbbbb2222.json": {"id": "custom:bbbbbbbb2222", "name": "alpha pack", "icon": "📦", "content": "", "kind": "custom", "folder": "Alpha",
                          "files": [{"path": "alpha.verse", "content": "a := 1\n"}, {"path": "sub/deep.verse", "content": "d := 2\n"}]},
    "broken.json": "not json",
}


def _dir() -> Path:
    from frontend.verse_template_assets import custom_verse_templates_dir

    return custom_verse_templates_dir()


def _seed() -> None:
    import backend.tools.panel.panel_verse_templates  # noqa: F401 - registers the tools

    shutil.rmtree(_dir(), ignore_errors=True)
    _dir().mkdir(parents=True)
    for name, body in _SEEDED.items():
        text = body if isinstance(body, str) else json.dumps(body, ensure_ascii=False, indent=2) + "\n"
        (_dir() / name).write_text(text, encoding="utf-8", newline="\n")


def _templates() -> dict[str, str]:
    """The template folder, its random ids made one."""
    out = {}
    for path in sorted(_dir().glob("*.json")):
        text = path.read_text(encoding="utf-8")
        name = path.name if path.name in _SEEDED else "new.json"
        out[name] = _ID.sub("custom:ID", text)
    return out


def _payload(result: dict[str, Any]) -> Any:
    text = _ID.sub("custom:ID", result["content"][0]["text"])
    try:
        return {"error": result.get("isError", False), "body": json.loads(text)}
    except ValueError:
        return {"error": result.get("isError", False), "body": text}


_PACK = json.dumps([{"path": "one.verse", "content": "o := 1\n"}, {"path": "x\\two.verse", "content": "t := 2\n"}])


@pytest.mark.parametrize("name,args", [
    ("ducky_verse_template_list", {}),
    ("ducky_verse_template_get", {"template_id": "custom:bbbbbbbb2222"}),
    ("ducky_verse_template_get", {"template_id": "custom:cccccccc3333"}),
    ("ducky_verse_template_get", {"template_id": "plugin:p:x"}),
    ("ducky_verse_template_save", {"name": "My Device", "content": "m := 1\n"}),
    ("ducky_verse_template_save", {"name": "My Pack", "files_json": _PACK}),
    ("ducky_verse_template_save", {"name": "Edited", "icon": "✏️", "template_id": "custom:aaaaaaaa1111", "content": "e := 1\n"}),
    ("ducky_verse_template_save", {"name": "Gone", "template_id": "custom:cccccccc3333"}),
    ("ducky_verse_template_save", {"name": "Bad", "template_id": "plugin:p:x"}),
    ("ducky_verse_template_save", {"name": "  "}),
    ("ducky_verse_template_save", {"name": "x" * 65}),
    ("ducky_verse_template_save", {"name": "Folder only", "folder": "F"}),
    ("ducky_verse_template_save", {"name": "Bad folder", "folder": "a/b", "files_json": _PACK}),
    ("ducky_verse_template_save", {"name": "Bad path", "files_json": json.dumps([{"path": "../up.verse", "content": ""}])}),
    ("ducky_verse_template_save", {"name": "Dupes", "files_json": json.dumps([{"path": "a.verse"}, {"path": "a.verse"}])}),
    ("ducky_verse_template_save", {"name": "Not a list", "files_json": "{}"}),
    ("ducky_verse_template_delete", {"template_id": "custom:aaaaaaaa1111"}),
    ("ducky_verse_template_delete", {"template_id": "custom:aaaaaaaa1111", "confirm": True}),
    ("ducky_verse_template_delete", {"template_id": "custom:cccccccc3333", "confirm": True}),
    ("ducky_verse_template_delete", {"template_id": "plugin:p:x", "confirm": True}),
], ids=lambda v: v if isinstance(v, str) else json.dumps(v, ensure_ascii=False)[:60])
def test_list_get_save_and_delete(project, rust_store, name, args) -> None:  # noqa: F811 - the fixture
    _seed()
    theirs = python_call(name, args)
    python_dir = _templates()
    _seed()
    ours = rust_tool(rust_store, project, name, args)
    assert _payload(ours) == _payload(theirs), f"\nrust   {ours}\npython {theirs}"
    assert _templates() == python_dir


@pytest.mark.parametrize("args", [
    {"template_id": "custom:aaaaaaaa1111"},
    {"template_id": "custom:bbbbbbbb2222"},
    {"template_id": "custom:bbbbbbbb2222", "parent_relative": "src\\"},
    {"template_id": "custom:cccccccc3333"},
    {"template_id": "unknown"},
    {"template_id": "plugin:off-plugin:pack"},
], ids=lambda v: json.dumps(v)[:60])
def test_apply(project, selected, rust_store, args) -> None:  # noqa: F811 - the fixture
    _seed()
    (project / "Content" / "Verse").mkdir(parents=True)
    (project / "Content" / "Verse" / "Zebra_device.verse").write_text("taken\n", encoding="utf-8")
    (project / "Content" / "Verse" / "Alpha").mkdir()
    (project / "Content" / "Verse" / "Alpha" / "taken.verse").write_text("taken\n", encoding="utf-8")
    start = _files(project)
    theirs = python_call("ducky_verse_template_apply", args)
    python_disk = _files(project)
    _reset(project, start)  # rebuilt from its files: the folders Python made are gone
    ours = rust_tool(rust_store, project, "ducky_verse_template_apply", args)
    assert _payload(ours) == _payload(theirs), f"\nrust   {ours}\npython {theirs}"
    assert _files(project) == python_disk

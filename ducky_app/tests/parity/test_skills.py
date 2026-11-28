"""Skill packs: the same catalog, sub-skill bodies and pack files from both backends, on
fixture packs in a temp app data folder (an own pack and a plugin's), and one plugin-tree
walk for a listing of 150 packs."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from .parity_harness import plain

_PACKS = {
    "fx_niagara": {
        "SKILL.md": (
            "---\nname: Niagara FX\ndescription: \"Visual effects: particles, emitters\"\nmetadata:\n  label: Niagara\n"
            "  version: 2.1.0\n  author: Someone\n---\n## Emitters\n\nEmitters spawn particles.\n"
        ),
        "references/core.md": "---\nname: Core\ndescription: Basics\nmetadata:\n  order: 1\n  always_on: true\n---\nStart here.\n",
        "references/smoke.md": (
            "---\nname: Smoke\nmetadata:\n  order: 2\n  load_condition: when smoke\n  parent_id: core\n---\n"
            "Use a GPU emitter for smoke; an éclair of orange.\r\n"
        ),
        "references/empty.md": "",
    },
    "fx_store": {
        "SKILL.md": "---\nname: Store pack\ndescription: Bought\nsource: store\nmetadata:\n  origin: store\n---\nBody.\n",
    },
}
_PLUGIN = "fxplug"
_PLUGIN_PACK = "fx_owned"


def _write(root: Path, packs: dict[str, dict[str, str]]) -> None:
    for pack, files in packs.items():
        for rel, text in files.items():
            path = root / pack / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(text.encode("utf-8"))


@pytest.fixture
def quiet(monkeypatch, request):
    """A Rust backend that never indexes in the background: every pass it makes is a call's."""
    monkeypatch.setenv("DUCKY_SEARCH_AUTOINDEX", "0")
    return request.getfixturevalue("rust_store")


@pytest.fixture
def skills(quiet):
    """Both backends on the same temp app data: fixture packs, and one plugin owning a pack."""
    from backend.skills import ownership
    from backend.skills.discovery import appdata_dir, appdata_skill_packs_dir

    _write(appdata_skill_packs_dir(), _PACKS)
    plugin = appdata_dir() / "uefn_plugins" / _PLUGIN
    plugin.mkdir(parents=True)
    (plugin / "plugin.json").write_text(json.dumps({"id": _PLUGIN, "name": "FX"}), encoding="utf-8")
    _write(plugin / "skills", {_PLUGIN_PACK: {"SKILL.md": "---\nname: Owned\ndescription: From a plugin\n---\nOwned body.\n"}})
    ownership.invalidate()
    yield quiet
    ownership.invalidate()


def _probe(rust, what: str, **body):
    status, reply = rust.request(f"/__rs/skills/{what}", body)
    assert status == 200 and reply["ok"] is True, f"{what}: {status} {reply}"
    return reply["result"]


@pytest.mark.parametrize("include_text", [False, True], ids=["catalog", "with-text"])
def test_catalog_is_pythons(skills, include_text):
    from backend.skills.manifest import list_skill_packs

    ours = _probe(skills, "list_skill_packs", include_text=include_text)
    theirs = plain(list_skill_packs(include_text=include_text))
    assert ours["packs"] == theirs
    assert {p["id"] for p in theirs} >= {"fx_niagara", "fx_store", _PLUGIN_PACK}


def test_subskill_bodies_are_pythons(skills):
    from backend.skills.manifest import read_subskill_body

    for pack, sub in [("fx_niagara", "core"), ("fx_niagara", "smoke"), ("fx_niagara", "empty"), ("fx_niagara", "nope"), ("nope", "core")]:
        assert _probe(skills, "read_subskill_body", pack_id=pack, subskill_id=sub) == read_subskill_body(pack, sub), (pack, sub)


@pytest.mark.parametrize("method", ["get_skill_pack_files", "get_skill_pack_graph"])
def test_pack_files_are_pythons(skills, python, method):
    for pack in ("fx_niagara", " FX_Store ", _PLUGIN_PACK, "missing", "Bad Id!"):
        assert plain(skills.call(method, pack)) == plain(python.call(method, pack)), pack


def test_listing_150_packs_walks_the_plugin_tree_once(quiet):
    """The skill-deploy stat loop: a pass reads the plugin tree once, however many packs."""
    from backend.skills import ownership
    from backend.skills.discovery import appdata_dir, appdata_skill_packs_dir
    from backend.skills.manifest import list_skill_packs

    many = {f"bulk_{i:03d}": {"SKILL.md": f"---\nname: Bulk {i}\n---\nBody {i}.\n", "references/a.md": "A.\n"} for i in range(150)}
    _write(appdata_skill_packs_dir(), many)
    plugin = appdata_dir() / "uefn_plugins" / _PLUGIN
    _write(plugin / "skills", {f"bulk_owned_{i}": {"SKILL.md": "Owned.\n"} for i in range(5)})
    (plugin / "plugin.json").write_text(json.dumps({"id": _PLUGIN}), encoding="utf-8")
    ownership.invalidate()
    ours = _probe(quiet, "list_skill_packs", include_text=True)
    assert ours["tree_walks"] == 1
    assert len(ours["packs"]) == 155
    assert ours["packs"] == plain(list_skill_packs(include_text=True))
    ownership.invalidate()

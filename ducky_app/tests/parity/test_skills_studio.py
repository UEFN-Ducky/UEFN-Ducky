"""The Skills studio on both backends: seeding, authoring, archives, selection, the skill
index and the memory index. Both share one temp app data folder and one fixture tree of
shipped packs, so each story runs from the same start: Python's first, the folder put back,
then Rust's, and the answers and the files left behind must match."""

from __future__ import annotations

import base64
import io
import json
import shutil
import zipfile
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from .parity_harness import plain

_BUNDLED = {
    "ship_a": {
        "SKILL.md": "---\nname: Ship A\ndescription: Shipped pack\nmetadata:\n  version: 2.0.0\n---\nShipped body.\n",
        "references/core.md": "---\nname: Core\nmetadata:\n  order: 1\n  always_on: true\n---\nCore rules.\n",
        "references/extra.md": "---\nname: Extra\ndescription: More\nmetadata:\n  order: 2\n---\n## One\nfirst\n## Two\nsecond\n",
    },
    "ship_b": {"SKILL.md": "---\nname: Ship B\nmetadata:\n  version: 1.0.0\n---\nB.\n"},
}
_APPDATA = {
    "ship_a": {
        "SKILL.md": "---\nname: Ship A\nmetadata:\n  version: 1.0.0\n---\nOld body.\n",
        "references/mine.md": "---\nname: Mine\nmetadata:\n  origin: user\n---\nKept.\n",
    },
    "own_pack": {
        "SKILL.md": "---\nname: Own Pack\ndescription: Made here\n---\nOwn body.\n",
        "references/notes.md": "---\nname: Notes\ndescription: Notes to self\n---\n## Lanes\none owner\n",
    },
    "vfx": {"SKILL.md": "---\nname: Moved\n---\nLeft over.\n"},
}


def _write(root: Path, packs: dict[str, dict[str, str]]) -> None:
    for pack, files in packs.items():
        for rel, text in files.items():
            path = root / pack / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(text.encode("utf-8"))


def _tree(root: Path) -> dict[str, bytes]:
    return {p.relative_to(root).as_posix(): p.read_bytes() for p in sorted(root.rglob("*")) if p.is_file()} if root.is_dir() else {}


def _put_back(root: Path, tree: dict[str, bytes]) -> None:
    from backend.skills import ownership

    shutil.rmtree(root, ignore_errors=True)
    for rel, data in tree.items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_bytes(data)
    ownership.invalidate()


@pytest.fixture
def studio(tmp_path, monkeypatch, request):
    """Both backends on the same shipped fixture packs, with no IDE deploy and no MCP seed."""
    bundled = tmp_path / "bundled_packs"
    _write(bundled, _BUNDLED)
    monkeypatch.setenv("DUCKY_TESTS_BUNDLED_SKILL_PACKS", str(bundled))
    monkeypatch.setenv("DUCKY_SEARCH_AUTOINDEX", "0")
    rust = request.getfixturevalue("rust_store")
    from backend.mcp_plugins import store as mcp_store
    from backend.skills import discovery, ownership
    from frontend import skill_deploy

    monkeypatch.setattr(discovery, "_bundled_skill_packs_dir", lambda: discovery.Path(str(bundled)).resolve())
    monkeypatch.setattr(skill_deploy, "sync_skill_all_ides", lambda *a, **k: [])
    monkeypatch.setattr(mcp_store, "seed_mcp_plugins", lambda *a, **k: None)
    root = discovery.appdata_skill_packs_dir()
    _write(root, _APPDATA)
    ownership.invalidate()
    yield SimpleNamespace(rust=rust, root=root, start=_tree(root))
    ownership.invalidate()


def _probe(rust, what: str, **body):
    status, reply = rust.request(f"/__rs/skills/{what}", body)
    assert status == 200 and reply["ok"] is True, f"{what}: {status} {reply}"
    return reply["result"]


def _app_version() -> str:
    from frontend import __version__

    return str(__version__).strip()


def test_seeding_is_pythons_in_one_walk(studio):
    from backend.skills.seeding import seed_skill_packs

    theirs = [seed_skill_packs(), seed_skill_packs(), seed_skill_packs(force=True)]
    their_tree = _tree(studio.root)
    _put_back(studio.root, studio.start)
    ours = []
    for force in (False, False, True):
        seeded = _probe(studio.rust, "seed", force=force, app_version=_app_version())
        assert seeded["tree_walks"] == 1, seeded
        ours.append(seeded["logs"])
    assert ours == theirs
    assert _tree(studio.root) == their_tree
    assert "vfx/SKILL.md" not in their_tree and "ship_b/SKILL.md" in their_tree


def test_skill_info_seeds_first(studio, python):
    # Python's answer replays from its golden and runs on Rust too (the mirror): Rust seeds
    # once per process, so the tree here is Rust's seeding, checked on what it must have done.
    theirs = plain(python.call("get_skill_info"))
    tree = _tree(studio.root)
    assert b"version: 2.0.0" in tree["ship_a/SKILL.md"]  # the shipped pack's newer version
    assert "vfx/SKILL.md" not in tree  # the moved pack's leftover is gone
    assert plain(studio.rust.call("get_skill_info")) == theirs
    assert _tree(studio.root) == tree


def _authoring_story(call) -> list[Any]:
    steps = [
        ("create_skill_pack", "studio_pack", "Studio Pack", "Made in the studio"),
        ("create_skill_pack", "studio_pack", "Again", ""),
        ("create_skill_pack", "Bad Id!", "x", ""),
        ("save_subskill", "own_pack", "core", "# New core\nRewritten.\n"),
        ("save_subskill", "own_pack", "notes", "Notes body, replaced.\n"),
        ("save_skill_node", "own_pack", "notes", {"label": "Notebook", "description": "Mine", "always_on": True}),
        ("save_skill_node", "own_pack", "missing", {"label": "x"}),
        ("save_pack_manifest", "own_pack", {"label": "Own Pack 2", "description": "Edited", "license": "MIT", "author": "Ann"}),
        ("save_pack_manifest", "nope_pack", {"label": "x"}),
        ("save_skill_layout", "own_pack", {}),
        ("save_skill_layout", "Bad Id!", {}),
        ("delete_subskill", "own_pack", "notes"),
        ("delete_subskill", "own_pack", "notes"),
        ("delete_subskill", "own_pack", "Bad Id!"),
        ("reset_skill_pack", "ship_a"),
        ("reset_skill_pack", "own_pack"),
        ("delete_skill_pack", "studio_pack"),
        ("delete_skill_pack", "studio_pack"),
        ("delete_skill_pack", "Bad Id!"),
    ]
    return [plain(call(method, *args)) for method, *args in steps]


def test_authoring_is_pythons(studio, python):
    theirs = _authoring_story(python.call)
    their_tree = _tree(studio.root)
    _put_back(studio.root, studio.start)
    assert _authoring_story(studio.rust.call) == theirs
    assert _tree(studio.root) == their_tree


def test_create_subskill_matches_the_authoring_call(studio):
    """Python's panel method passes a `parent_id` its authoring call does not take, so it
    always fails there; Rust answers as the authoring call does."""
    from backend.skills.authoring import create_subskill

    def theirs(pack: str, sub: str, label: str, description: str, condition: str) -> Any:
        try:
            return {"ok": True, "path": str(create_subskill(pack, sub, label, description, load_condition=condition)), "subskill_id": sub}
        except Exception as exc:  # noqa: BLE001 - the error text is what is compared
            return {"error": str(exc)}

    steps = [("own_pack", "smoke_fx", "Smoke FX", "Puffs", "when smoke"), ("own_pack", "smoke_fx", "Again", "", ""), ("own_pack", "Bad Id!", "x", "", ""), ("nope_pack", "a", "A", "", "")]
    expected = [plain(theirs(*s)) for s in steps]
    their_tree = _tree(studio.root)
    _put_back(studio.root, studio.start)
    for method in ("create_subskill", "create_skill_node"):
        got = []
        for pack, sub, label, description, condition in steps:
            status, reply = studio.rust.call(method, pack, sub, label, description, "", condition)
            got.append(plain(reply["result"]) if status == 200 and reply.get("ok") else {"error": reply.get("error")})
        assert got == expected, method
        assert _tree(studio.root) == their_tree
        _put_back(studio.root, studio.start)


def _unzipped(answer: Any) -> Any:
    result = answer[1].get("result") if isinstance(answer, (list, tuple)) else None
    if not isinstance(result, dict) or not result.get("data_base64"):
        return answer
    files = {}
    with zipfile.ZipFile(io.BytesIO(base64.b64decode(result["data_base64"]))) as zf:
        for name in zf.namelist():
            data = zf.read(name)
            if name == "export.json":
                meta = json.loads(data)
                meta.pop("exported_at", None)
                files[name] = meta
            else:
                files[name] = data
    return {**{k: v for k, v in result.items() if k != "data_base64"}, "files": files}


def test_archives_are_pythons(studio, python):
    exports = {pack: plain(python.call("export_skill_pack", pack)) for pack in ("own_pack", "ship_a", "nope_pack")}
    for pack, theirs in exports.items():
        assert _unzipped(plain(studio.rust.call("export_skill_pack", pack))) == _unzipped(theirs), pack
    _put_back(studio.root, studio.start)  # exports write LICENSE.txt files; the imports below start alike
    blob = exports["own_pack"][1]["result"]["data_base64"]
    junk = base64.b64encode(b"not a zip").decode()
    steps = [
        ("own_pack.ducky-skill-pack", blob, "", False),  # exists: refused without replace
        ("own_pack.ducky-skill-pack", blob, "", True),
        ("copy.ducky-skill-pack", blob, "own_copy", False),
        ("junk.zip", junk, "", False),
        ("empty.zip", "", "", False),
        ("bad.zip", "%%%", "", False),
    ]
    theirs = [plain(python.call("import_skill_pack_bytes", *s)) for s in steps]
    their_tree = _tree(studio.root)
    _put_back(studio.root, studio.start)
    assert [plain(studio.rust.call("import_skill_pack_bytes", *s)) for s in steps] == theirs
    assert _tree(studio.root) == their_tree


def _sel(s: Any) -> dict:
    return {"disabled_packs": s.disabled_packs, "enabled_subskills": s.enabled_subskills, "enabled_packs": s.enabled_packs}


def test_selection_is_pythons(studio):
    from backend.skills.selection import merge_selection, resolve_conversation_selection

    cases = [
        {},
        {"enabled_packs": ["own_pack", "OWN_PACK ", "zz"], "enabled_subskills": {" own_pack ": ["notes", "notes", ""], "": ["x"], "ship_a": "no"}},
        {"disabled_packs": ["ship_a", "Bad Id!", "ship_a"], "enabled_packs": ["own_pack"]},
    ]
    for case in cases:
        theirs = _sel(merge_selection(case.get("enabled_packs"), case.get("enabled_subskills"), disabled_packs=case.get("disabled_packs")))
        assert _probe(studio.rust, "selection", **case) == theirs, case
    settings = {"default_disabled_packs": ["vfx", "ship_a"]}
    for conv in ({"disabled_packs": None, "enabled_subskills": {"own_pack": ["notes"]}}, {"disabled_packs": ["own_pack"], "enabled_subskills": None}, {}):
        theirs = _sel(resolve_conversation_selection(SimpleNamespace(**conv), SimpleNamespace(**settings)))
        assert _probe(studio.rust, "selection", conv=conv, settings=settings) == theirs, conv


def test_skill_index_is_pythons(studio):
    from backend.skills import selection, skill_index

    for case in ({}, {"disabled_packs": ["vfx"], "allow": {"own_pack": []}}, {"allow": {"ship_a": ["extra"]}}):
        sel = selection.merge_selection(disabled_packs=case.get("disabled_packs"))
        selection.set_active_enabled_subskills(case.get("allow"))
        try:
            for compact, build in ((False, skill_index.build_skill_prompt), (True, skill_index.build_skill_prompt_compact)):
                ours = _probe(studio.rust, "skill_prompt", disabled_packs=case.get("disabled_packs"), allow=case.get("allow"), compact=compact)
                assert ours == build(sel), (case, compact)
        finally:
            selection.set_active_enabled_subskills(None)
    reads = [("own_pack", "", ""), ("own_pack", "core", ""), ("own_pack", "notes", "Lanes"), ("own_pack", "notes", "Nope"), ("ship_a", "extra", "Two"), ("nope", "core", ""), ("Bad Id!", "", "")]
    for denied, allow in (([], None), (["own_pack"], None), ([], {"own_pack": []})):
        selection.set_active_disabled_packs(denied or None)
        selection.set_active_enabled_subskills(allow)
        try:
            for pack, sub, section in reads:
                body = {"pack_id": pack, "subskill_id": sub, "section": section, "denied": denied, "allow": allow}
                status, reply = studio.rust.request("/__rs/skills/skill_read_subskill", body)
                try:
                    theirs: Any = {"ok": True, "result": skill_index.skill_read_subskill(pack, sub, section)}
                except ValueError as exc:  # a bad pack id raises; Rust answers it as an error
                    theirs = {"ok": False, "error": str(exc)}
                assert (status, reply) == (200, theirs), (pack, sub, section, denied, allow)
        finally:
            selection.set_active_disabled_packs(None)
            selection.set_active_enabled_subskills(None)


def test_memory_index_and_settings_are_pythons(rust_store, python, tmp_path):
    from backend.memory import project

    root = tmp_path / "work" / "Isle"
    root.mkdir(parents=True)
    for name, body, description, author, private in [
        ("team-workflow", "Lanes.", "Pull before planning a team", "Ann", False),
        ("team-workflow/git", "Pull first.", "Pull before git push or worktree work", "Bob", False),
        ("bug/skill-deploy", "fixed", "Skill deploy re-walked the plugin tree", "", False),
        ("decision", "x" * 500, "", "Cy", False),
        ("secret", "mine", "Private notes on deploy", "Ann", True),
    ]:
        project.save_entry(name, body, description=description, author=author, project_root=str(root), private=private)
    for kw in ({}, {"max_entries": 2}, {"max_chars": 120}, {"task": "git push worktree"}, {"private_author": "Ann"}):
        theirs = project.index_markdown(str(root), **kw)
        assert _probe(rust_store, "index_markdown", project_root=str(root), **kw) == theirs, kw
    for text, limit in (("git push worktree", 3), ("skill deploy plugin tree", 1), ("nothing matches here", 3), ("deploy", 3)):
        assert _probe(rust_store, "suggest_entries", project_root=str(root), text=text, limit=limit) == project.suggest_entries(text, str(root), limit=limit), text
    assert plain(rust_store.call("get_memory_settings")) == plain(python.call("get_memory_settings"))

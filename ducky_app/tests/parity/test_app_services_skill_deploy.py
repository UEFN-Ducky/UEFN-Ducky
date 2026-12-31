"""App services against ``frontend/skill_deploy.py`` (skill packs copied into an agent's
skills folder, on fixture packs in the shared temp app data), and the ship at an app's start
(in a scratch home, Fortnite install and listener source). Nothing outside ``tmp_path`` is written and no real listener is asked."""

from __future__ import annotations

import json
import sys
from pathlib import Path
from typing import Any

import pytest

_PACKS = {
    "fx_niagara": {
        "SKILL.md": "---\nname: Niagara FX\ndescription: Particles\nmetadata:\n  label: Niagara\n---\n## Emitters\n\nBody.\n",
        "references/core.md": "---\nname: Core\nmetadata:\n  always_on: true\n---\nStart here.\n",
        "references/smoke.md": "---\nname: Smoke\ndescription: Smoke trails\nmetadata:\n  load_condition: when smoke\n---\nGPU smoke, an éclair.\r\n",
        "references/deep/notes.md": "nested\n",
    },
    "fx_store": {"SKILL.md": "---\nname: Store pack\ndescription: Bought\nsource: store\n---\nBody.\n"},
}
_MANAGED = "---\nname: x\nmetadata:\n  managed_by: uefn-ducky\n---\n"


def _write(root: Path, files: dict[str, str]) -> None:
    for rel, text in files.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(text.encode("utf-8"))


@pytest.fixture
def packs(monkeypatch, request):
    """Both backends on the same app data holding the fixture packs; no background index."""
    monkeypatch.setenv("DUCKY_SEARCH_AUTOINDEX", "0")
    rust = request.getfixturevalue("rust_store")
    from backend.skills import ownership
    from backend.skills.discovery import appdata_skill_packs_dir

    for pack, files in _PACKS.items():
        _write(appdata_skill_packs_dir() / pack, files)
    ownership.invalidate()
    yield rust
    ownership.invalidate()


def _probe(rust, what: str, **body: Any) -> Any:
    status, reply = rust.request(f"/__rs/app_services/{what}", body)
    assert status == 200, (what, reply)
    return reply


def _skills_root(root: Path) -> None:
    """A person's own skill, a stale one of ours, ours with a leftover, theirs with extras."""
    _write(root, {
        "mine/SKILL.md": "---\nname: mine\n---\nkeep me\n",
        "gone/SKILL.md": _MANAGED,
        "fx_niagara/SKILL.md": _MANAGED,
        "fx_niagara/old.md": "leftover\n",
        "fx_store/SKILL.md": "---\nname: theirs\n---\n",
        "fx_store/notes.txt": "their notes\n",
    })


def _tree(root: Path) -> dict[str, bytes]:
    return {p.relative_to(root).as_posix(): p.read_bytes() for p in sorted(root.rglob("*")) if p.is_file() and p.name != ".ducky-skills.json"}


def _ledger(root: Path) -> tuple[list[str], dict[str, tuple[str, list[str]]]]:
    doc = json.loads((root / ".ducky-skills.json").read_text(encoding="utf-8"))
    return doc["packs"], {pack: (stamp["src"], sorted(stamp["dest"])) for pack, stamp in doc.get("stamps", {}).items()}


def _shown(lines: list[str], root: Path) -> list[str]:
    return [line.replace(str(root), "<root>") for line in lines]


def test_deployed_skill_md_is_pythons(packs):
    from frontend.skill_deploy import _deployed_skill_md

    for pack in [*_PACKS, "no_such_pack"]:
        assert _probe(packs, "skill_md", pack_id=pack) == _deployed_skill_md(pack), pack


def test_deploy_writes_prunes_and_skips_the_same(packs, tmp_path):
    from frontend.skill_deploy import deploy_skill_folders

    py_root, rs_root = tmp_path / "py", tmp_path / "rs"
    _skills_root(py_root)
    _skills_root(rs_root)
    theirs = deploy_skill_folders(py_root)
    ours = _probe(packs, "deploy_skills", root=str(rs_root))
    assert _shown(ours, rs_root) == _shown(theirs, py_root)
    assert _tree(rs_root) == _tree(py_root)
    assert "fx_store/notes.txt" in _tree(rs_root) and "mine/SKILL.md" in _tree(rs_root)
    assert (rs_root / ".ducky-skills.json").read_text(encoding="utf-8").startswith('{\n  "packs": [')
    assert _ledger(rs_root) == _ledger(py_root)
    # Nothing changed: both skip every pack, and each reads the other's ledger stamps.
    assert deploy_skill_folders(py_root) == []
    assert _probe(packs, "deploy_skills", root=str(rs_root)) == []
    assert _probe(packs, "deploy_skills", root=str(py_root)) == []


def test_a_pack_that_leaves_is_pruned_the_same(packs, tmp_path):
    from backend.skills.discovery import appdata_skill_packs_dir
    from frontend.skill_deploy import deploy_skill_folders
    import shutil

    py_root, rs_root = tmp_path / "py", tmp_path / "rs"
    deploy_skill_folders(py_root)
    _probe(packs, "deploy_skills", root=str(rs_root))
    shutil.rmtree(appdata_skill_packs_dir() / "fx_store")
    for root in (py_root, rs_root):
        (root / "fx_store" / "SKILL.md").write_text("not ours any more", encoding="utf-8")
    theirs = deploy_skill_folders(py_root)
    ours = _probe(packs, "deploy_skills", root=str(rs_root))
    assert _shown(ours, rs_root) == _shown(theirs, py_root) == ["Skill folder pruned -> <root>\\fx_store" if sys.platform == "win32" else "Skill folder pruned -> <root>/fx_store"]
    assert _tree(rs_root) == _tree(py_root)


_LISTENER_SRC = {"listener/__init__.py": "# listener\n", "listener/config.py": "X = 1\n", "listener/handlers/a.py": "A = 1\n"}


@pytest.fixture
def shipping(monkeypatch, tmp_path, request):
    """The backend in a scratch profile: home, Roaming, Fortnite install, listener source
    and a listener port nothing answers on."""
    from .test_bridge import _free_port

    home, src = tmp_path / "home", tmp_path / "listener_src"
    _write(src, _LISTENER_SRC)
    for var in ("USERPROFILE", "HOME"):
        monkeypatch.setenv(var, str(home))
    monkeypatch.setenv("APPDATA", str(home / "AppData" / "Roaming"))
    monkeypatch.setenv("OPENCODE_CONFIG_DIR", str(home / ".config" / "opencode"))
    for var in ("ProgramFiles", "ProgramFiles(x86)"):
        monkeypatch.setenv(var, str(tmp_path / "no-program-files"))
    monkeypatch.setenv("UEFN_DUCKY_FORTNITE_ROOT", str(tmp_path / "fortnite"))
    monkeypatch.setenv("UEFN_DUCKY_LISTENER_SRC", str(src))
    monkeypatch.setenv("PORT", str(_free_port()))  # Rust's listener client
    monkeypatch.setenv("DUCKY_SEARCH_AUTOINDEX", "0")
    return request.getfixturevalue("rust_store"), home


def test_ship_copies_the_listener_and_leaves_a_scratch_profiles_ides_alone(shipping):
    from frontend.deploy import appdata_listener_dir
    from frontend.ide_apply import auto_apply_skip_reason

    rust, home = shipping
    ours = _probe(rust, "ship")
    listener = appdata_listener_dir()
    copied = {p.relative_to(listener).as_posix(): p.read_text(encoding="utf-8")
              for p in listener.rglob("*") if p.is_file() and p.name != ".deploy_stamp"}
    # The source ships no plugins package, so the deploy writes one.
    assert "Store plugin listener handlers" in copied.pop("listener/plugins/__init__.py")
    assert copied == _LISTENER_SRC
    # A scratch USERPROFILE: every IDE is left alone, and the log says why.
    reason = _probe(rust, "ship_skip_reason")
    if sys.platform != "win32":
        # the scratch-profile check reads Windows' known folders; elsewhere it may apply
        assert reason == auto_apply_skip_reason() == ""
        return
    assert reason == auto_apply_skip_reason() != ""
    assert f"IDE configs and skills left alone: {reason}" in ours
    for rel in (".cursor", ".codex", ".gemini", ".claude", "AppData/Roaming/Claude", ".config/opencode"):
        assert not (home / rel).exists(), rel
    assert not any(line.startswith("Bridge → ") for line in ours)
    # The stamp it wrote: a second ship that may skip does.
    assert _probe(rust, "ship", skip_if_recent=True)[0] == "ship_newest: skipped (same exe/version shipped recently)"

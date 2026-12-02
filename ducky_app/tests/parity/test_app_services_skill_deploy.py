"""App services against ``frontend/skill_deploy.py`` (skill packs copied into an agent's
skills folder, on fixture packs in the shared temp app data) and ``frontend/ship_newest.py``
(the ship itself, in a scratch home, Fortnite install and listener source, and its
cross-process stamp). Nothing outside ``tmp_path`` is written and no real listener is asked."""

from __future__ import annotations

import json
import shutil
import sys
import time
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


@pytest.fixture
def shipping(monkeypatch, tmp_path, request):
    """Both backends in a scratch profile: home, Roaming, Fortnite install, listener source
    and a listener port nothing answers on."""
    from backend import bridge
    from frontend import ship_newest

    from .test_bridge import _free_port

    home, src = tmp_path / "home", tmp_path / "listener_src"
    _write(src, {"listener/__init__.py": "# listener\n", "listener/config.py": "X = 1\n", "listener/handlers/a.py": "A = 1\n"})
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
    monkeypatch.setattr(bridge, "listener_get_health", lambda *a, **k: None)  # Python's: offline
    monkeypatch.setattr(ship_newest, "_last_ship_at", 0.0)
    return request.getfixturevalue("rust_store"), home


def _listener(root: Path) -> dict[str, bytes]:
    return {p.relative_to(root).as_posix(): p.read_bytes() for p in sorted(root.rglob("*")) if p.is_file() and p.name != ".deploy_stamp" and "__pycache__" not in p.parts}


def test_ship_runs_pythons_steps_and_leaves_a_scratch_profiles_ides_alone(shipping):
    from frontend import ship_newest
    from frontend.deploy import appdata_listener_dir
    from frontend.ide_apply import auto_apply_skip_reason

    rust, home = shipping
    listener = appdata_listener_dir()
    theirs = ship_newest.ship_newest_everywhere()
    copied = _listener(listener)
    assert "listener/__init__.py" in copied and "listener/handlers/a.py" in copied
    shutil.rmtree(listener)
    ours = _probe(rust, "ship")
    assert _listener(listener) == copied
    # A scratch USERPROFILE: both name the same reason and leave every IDE alone.
    reason = _probe(rust, "ship_skip_reason")
    if sys.platform != "win32":
        # the scratch-profile check reads Windows' known folders; elsewhere both may apply
        assert reason == auto_apply_skip_reason() == ""
        return
    assert reason == auto_apply_skip_reason() != ""
    assert f"IDE configs and skills left alone: {reason}" in ours
    assert f"IDE configs and skills left alone: {reason}" in theirs
    for rel in (".cursor", ".codex", ".gemini", ".claude", "AppData/Roaming/Claude", ".config/opencode"):
        assert not (home / rel).exists(), rel
    assert not any(line.startswith("Bridge → ") for line in ours)
    # The stamp both wrote: a second ship that may skip does.
    assert _probe(rust, "ship", skip_if_recent=True)[0] == "ship_newest: skipped (same exe/version shipped recently)"


@pytest.mark.parametrize(
    ("age", "version", "exe"),
    [(5, None, None), (601, None, None), (5, "0.0.1", None), (5, None, "other.exe")],
    ids=["fresh", "old", "other-version", "other-exe"],
)
def test_ship_stamp_freshness_is_pythons(rust_store, tmp_path, monkeypatch, age, version, exe):
    from frontend import __version__, ship_newest

    stamp = tmp_path / "ship_stamp.json"
    now = time.time()
    stamp.write_text(json.dumps({"version": version or __version__, "exe": exe or sys.executable, "at": now - age}), encoding="utf-8")
    monkeypatch.setattr(ship_newest, "_stamp_path", lambda: stamp)
    ours = _probe(rust_store, "ship_stamp", dir=str(tmp_path), version=__version__, exe=sys.executable, at=now)
    assert ours == {"fresh": ship_newest._recent_ship_stamp()}

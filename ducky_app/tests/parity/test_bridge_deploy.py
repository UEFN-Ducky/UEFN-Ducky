"""Deploy, Rust's panel ``deploy`` (``src/bridge/deploy.rs``) against Python's
``frontend.deploy.deploy_listener``. Each side gets its own temp island, temp home (Documents)
and temp Fortnite install; nothing outside ``tmp_path`` is written."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from backend.mcp_plugins.epic import ensure_editor_auto_start as _real_auto_start  # the fixture stubs the module's

from .test_bridge import _rust_backend

_TOOLSET = Path("Engine", "Plugins", "Experimental", "Toolsets", "EditorToolset", "Content", "Python")


def _world(base: Path, user_init: str | None) -> dict[str, Path]:
    """An island, a home and a Fortnite install under ``base``."""
    island = base / "Island"
    island.mkdir(parents=True)
    (island / "Island.uefnproject").write_text(
        json.dumps({"title": "Islé", "plugins": [{"name": "Island", "bIsRoot": True}], "dataSets": {"x": [1, 2.5]}}),
        encoding="utf-8")
    (island / ".urcignore").write_text("Saved/", encoding="utf-8")
    home = base / "home"
    if user_init is not None:
        (home / "Documents" / "UnrealEngine" / "Python").mkdir(parents=True)
        (home / "Documents" / "UnrealEngine" / "Python" / "init_unreal.py").write_text(user_init, encoding="utf-8")
    fortnite = base / "fortnite"
    (fortnite / _TOOLSET).mkdir(parents=True)
    (fortnite / _TOOLSET / "init_unreal.py").write_text("import unreal\n", encoding="utf-8")
    return {"base": base, "island": island, "home": home, "fortnite": fortnite}


def _use(monkeypatch, world: dict[str, Path]) -> None:
    for var in ("USERPROFILE", "HOME"):
        monkeypatch.setenv(var, str(world["home"]))
    # Rust's project list finds islands under Documents/Fortnite Projects: the temp one.
    monkeypatch.setenv("UEFN_DUCKY_DOCUMENTS_DIR", str(world["home"] / "Documents"))
    for var in ("ProgramFiles", "ProgramFiles(x86)"):
        monkeypatch.setenv(var, str(world["base"] / "no-program-files"))
    monkeypatch.setenv("UEFN_DUCKY_FORTNITE_ROOT", str(world["fortnite"]))


def _files(world: dict[str, Path]) -> dict[str, bytes]:
    base = world["base"]
    return {p.relative_to(base).as_posix(): p.read_bytes() for p in sorted(base.rglob("*")) if p.is_file()}


def _lines(lines: list[str], world: dict[str, Path]) -> list[str]:
    return [ln.replace(str(world["base"]), "<base>") for ln in lines]


@pytest.fixture
def both(monkeypatch, tmp_path):
    from frontend import deploy

    def make(user_init: str | None = None, other_island: bool = False):
        rs_world = _world(tmp_path / "rs", user_init)
        py_world = _world(tmp_path / "py", user_init)
        known: list[str] = []
        if other_island:
            for world in (rs_world, py_world):
                other = world["home"] / "Documents" / "Fortnite Projects" / "Other"
                other.mkdir(parents=True)
                (other / "Other.uefnproject").write_text("{}", encoding="utf-8")
            known.append(str(py_world["home"] / "Documents" / "Fortnite Projects" / "Other"))
        _use(monkeypatch, rs_world)
        backend = _rust_backend(monkeypatch, tmp_path / "rs-appdata")
        _use(monkeypatch, py_world)
        monkeypatch.setattr(deploy, "_shared_deploy_done", False)
        monkeypatch.setattr("frontend.ui_web.known_projects.known_project_roots", lambda: known)
        monkeypatch.setattr("frontend.skill_deploy.sync_skill_on_mcp_update", lambda: [])
        monkeypatch.setattr("backend.mcp_plugins.epic.ensure_editor_auto_start", lambda: False)

        def rust(path: Path) -> list[str]:
            status, reply = backend.call("deploy", str(path))
            assert status == 200, reply
            return reply["result"]

        def run(world_key: str = "island") -> tuple[list[str], list[str]]:
            rs = rust(rs_world[world_key])
            py = deploy.deploy_listener(deploy.resolve_uefn_project_root(py_world[world_key]), 4200)
            return _lines(py, py_world), _lines(rs, rs_world)

        made.append(backend)
        return run, rs_world, py_world, rust

    made: list = []
    yield make
    for backend in made:
        backend.close()


def _same_files(rs_world, py_world) -> None:
    assert _files(rs_world) == _files(py_world)


def test_a_fresh_island_gets_the_same_files_and_lines(both) -> None:
    run, rs_world, py_world, _rust = both()
    py, rs = run()
    assert rs == py
    _same_files(rs_world, py_world)
    assert not (rs_world["base"].parent / "rs-appdata" / "UnrealEditorFortnite").exists()  # no Editor.ini made
    data = json.loads((rs_world["island"] / "Island.uefnproject").read_text(encoding="utf-8"))
    assert data["dataSets"]["experimental"]["pythonExperimental"]["bEnablePythonForProject"] is True
    assert ".ducky" in (rs_world["island"] / ".urcignore").read_text(encoding="utf-8")
    # The second deploy in a process: only the island's own steps, nothing rewritten.
    py, rs = run()
    assert rs == py == []
    _same_files(rs_world, py_world)


def test_a_users_own_documents_init_keeps_its_text(both) -> None:
    run, rs_world, py_world, _rust = both("print('mine')\n")
    py, rs = run()
    assert rs == py and any("Hooked UEFN-Ducky into existing" in ln for ln in rs)
    _same_files(rs_world, py_world)


def test_every_known_island_gets_its_init(both) -> None:
    run, rs_world, py_world, _rust = both(other_island=True)
    py, rs = run()
    assert rs == py and any("Other" in ln and "init_unreal.py" in ln for ln in rs)
    _same_files(rs_world, py_world)


def test_epic_auto_start_is_turned_on_in_editor_ini(both, tmp_path) -> None:
    """Rust's Editor.ini is under its temp LOCALAPPDATA; Python's is the same text in a temp file."""
    _run, rs_world, _py_world, rust = both()
    ini_rel = Path("UnrealEditorFortnite", "Saved", "Config", "WindowsEditor", "Editor.ini")
    for text in ("[A]\nx=1\nbAutoStartServer = false\n", "[A]\nx=1"):
        rs_ini = tmp_path / "rs-appdata" / ini_rel
        py_ini = tmp_path / "py-ini" / "Editor.ini"
        for ini in (rs_ini, py_ini):
            ini.parent.mkdir(parents=True, exist_ok=True)
            ini.write_text(text, encoding="utf-8")
        assert "Enabled Epic MCP Auto Start in UEFN Editor.ini" in rust(rs_world["island"])
        assert _real_auto_start(py_ini) is True
        assert rs_ini.read_bytes() == py_ini.read_bytes()
    assert "Enabled Epic MCP Auto Start in UEFN Editor.ini" not in rust(rs_world["island"])  # already on


def test_content_picks_the_island(both) -> None:
    run, rs_world, py_world, _rust = both()
    (rs_world["island"] / "Content").mkdir()
    (py_world["island"] / "Content").mkdir()
    rs_world["content"], py_world["content"] = rs_world["island"] / "Content", py_world["island"] / "Content"
    py, rs = run("content")
    assert rs == py
    _same_files(rs_world, py_world)


def test_a_folder_project_and_a_missing_folder_are_refused(both, tmp_path) -> None:
    """The panel's own words (``panel_api_project.deploy``); nothing is written."""
    _run, _rs_world, _py_world, rust = both()
    folder = tmp_path / "Repo"
    folder.mkdir()
    assert rust(folder) == ["Repo is a folder project. The UEFN listener only deploys to islands (folders with a .uefnproject file)."]
    assert not (folder / "Content").exists()
    gone = rust(tmp_path / "Gone")
    assert len(gone) == 1 and gone[0].startswith("Invalid project: Select your UEFN project folder")

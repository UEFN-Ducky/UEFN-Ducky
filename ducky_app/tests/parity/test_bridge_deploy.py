"""Deploy, Rust's panel ``deploy`` (``src/bridge/deploy.rs``) against Python's
``frontend.deploy.deploy_listener``. Each side gets its own temp island, temp home (Documents)
and temp Fortnite install; nothing outside ``tmp_path`` is written."""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from backend.mcp_plugins.epic import ensure_editor_auto_start as _real_auto_start  # the fixture stubs the module's

from .test_bridge import FakeListener, _free_port, _rust_backend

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


def _listener_tree(dest: Path) -> dict[str, tuple[bytes, float]]:
    """Each file's bytes and mtime (the running listener's stamp is built from mtimes). The
    plugin loader ``listener/plugins/__init__.py`` is written, not copied: bytes only."""
    written = "listener/plugins/__init__.py"
    return {(rel := p.relative_to(dest).as_posix()): (p.read_bytes(), None if rel == written else round(p.stat().st_mtime, 3))
            for p in sorted(dest.rglob("*")) if p.is_file() and p.name != ".deploy_stamp"}


def test_ship_listener_copies_changed_bytes_and_reloads_a_stale_listener(monkeypatch, tmp_path) -> None:
    """``ship_newest``'s listener step: Rust's ``deploy::ship_listener`` against Python's
    ``sync_listener_to_appdata``, both from one pinned source tree into their own AppData."""
    import os

    from frontend import deploy

    src = tmp_path / "src"
    (src / "listener" / "sub").mkdir(parents=True)
    (src / "listener" / "__pycache__").mkdir()
    (src / "listener" / "__init__.py").write_text("", encoding="utf-8")
    (src / "listener" / "config.py").write_text("PORT = 4200\n", encoding="utf-8")
    (src / "listener" / "sub" / "a.py").write_text("x = 'é'\n", encoding="utf-8")
    (src / "listener" / "__pycache__" / "a.cpython-311.pyc").write_bytes(b"\0")
    (src / "launch_listener.py").write_text("print('boot')\n", encoding="utf-8")
    monkeypatch.setenv("UEFN_DUCKY_LISTENER_SRC", str(src))
    monkeypatch.setenv("PORT", str(_free_port()))  # never the PC's real UEFN
    fake = FakeListener()
    backend = _rust_backend(monkeypatch, tmp_path / "rs-appdata")
    rs_dest = tmp_path / "rs-appdata" / "UEFN-Ducky" / "listener"
    py_dest = tmp_path / "py-appdata" / "listener"
    monkeypatch.setattr(deploy, "appdata_listener_dir", lambda: py_dest)
    monkeypatch.setattr(deploy, "refresh_inits", lambda *a, **k: [])
    monkeypatch.setattr(deploy, "_sweep_orphan_staging", lambda dest: 0)

    def ship() -> bool:
        status, reply = backend.request("/__rs/bridge/ship_listener", {"port": fake.port})
        assert status == 200 and "error" not in reply, reply
        assert deploy.sync_listener_to_appdata() == py_dest
        return reply["changed"]

    def reloads() -> int:
        return sum(1 for c in fake.calls if c.get("command") == "reload_listener")

    def same() -> None:
        assert _listener_tree(rs_dest) == _listener_tree(py_dest)
        rs_stamp = (rs_dest / ".deploy_stamp").read_text(encoding="utf-8").splitlines()
        py_stamp = (py_dest / ".deploy_stamp").read_text(encoding="utf-8").splitlines()
        assert rs_stamp[0] and rs_stamp[1:] == py_stamp[1:]  # line 0: each backend's own version
        assert not any(rs_dest.rglob("*.pyc"))

    try:
        assert ship() is True
        same()
        assert reloads() == 1  # the stand-in reports no source_stamp: stale
        # Nothing changed: nothing written, and no second reload for the same stale pair.
        assert ship() is False
        assert reloads() == 1
        # A changed file is copied over and a leftover one goes; Python recopies the tree.
        (src / "listener" / "sub" / "a.py").write_text("x = 2\n", encoding="utf-8")
        # Newer than every file shipped so far: a slow first start (CI Macs) wrote the plugin
        # loader more than 10 s after the source tree was made.
        import time

        later = time.time() + 10
        os.utime(src / "listener" / "sub" / "a.py", (later, later))
        for dest in (rs_dest, py_dest):
            (dest / "listener" / "stale.py").write_text("old\n", encoding="utf-8")
        assert ship() is True
        same()
        assert (rs_dest / "listener" / "plugins" / "__init__.py").is_file()
        assert not (rs_dest / "listener" / "stale.py").exists()
        assert reloads() == 2  # a new tree on disk: one more reload
    finally:
        backend.close()
        fake.close()

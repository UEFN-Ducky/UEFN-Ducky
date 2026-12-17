"""terrain_remove_generated never deletes by a short prefix or an asset still in use."""

from __future__ import annotations

import importlib.util
import sys
import types
from pathlib import Path

import pytest


@pytest.fixture
def worldgen(monkeypatch):
    unreal = types.ModuleType("unreal")
    monkeypatch.setitem(sys.modules, "unreal", unreal)
    listener = types.ModuleType("listener")
    listener.__path__ = []
    stubs = {name: types.ModuleType(name) for name in (
        "listener.lookup", "listener.dispatch", "listener.island_placeable",
        "listener.project_paths", "listener.serialize", "listener.registry",
        "listener.registry.landscape_heightmap")}
    stubs["listener.registry"].__path__ = []
    heightmap = stubs["listener.registry.landscape_heightmap"]
    for name in ("landscape_create", "landscape_get_info", "landscape_list", "landscape_rename", "landscape_sculpt"):
        setattr(heightmap, name, lambda *a, **k: None)
    stubs["listener.dispatch"].register = lambda _name: (lambda fn: fn)
    ip = stubs["listener.island_placeable"]
    ip.FOLIAGE_SOURCE_FOLDERS = ()
    ip.is_foliage_bake_mesh = lambda *a, **k: False
    ip.resolve_content_drawer_placeable = lambda *a, **k: None
    stubs["listener.project_paths"].content_root = lambda: "/Game/"
    stubs["listener.project_paths"].pin_project_folder = lambda *a, **k: "/Game/Generated/Worldgen"
    stubs["listener.serialize"].is_live = lambda *a, **k: True
    stubs["listener.serialize"].serialize = lambda v, *a, **k: v
    listener.lookup = stubs["listener.lookup"]
    monkeypatch.setitem(sys.modules, "listener", listener)
    for name, mod in stubs.items():
        monkeypatch.setitem(sys.modules, name, mod)
    path = Path(__file__).resolve().parent / "registry" / "worldgen.py"
    spec = importlib.util.spec_from_file_location("worldgen_under_test", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def test_only_own_terrain_or_a_real_prefix_is_removable(worldgen) -> None:
    pick = worldgen.removable_terrain_asset
    assert pick("SM_WG_Terrain_7", "") == "own"
    assert pick("SM_Rock", "S") == "", "a one-letter prefix matches nothing"
    assert pick("SM_MyIsland_1", "SM_MyIsland") == "checked", "a caller's prefix: only if unused"
    assert pick("SM_Rock", "") == ""


def test_generate_never_replaces_someone_elses_mesh(worldgen, monkeypatch) -> None:
    monkeypatch.setattr(worldgen, "_asset_folder", lambda folder="": folder or "/Game/Generated/Worldgen")
    assert worldgen._worldgen_owned("/Game/Props", "SM_WG_Terrain_1")
    assert worldgen._worldgen_owned("/Game/Generated/Worldgen", "SM_Anything")
    assert not worldgen._worldgen_owned("/Game/Props", "SM_Rock")

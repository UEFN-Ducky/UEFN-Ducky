"""Importing a model can't take UEFN down: no Unreal required.

What changes an asset (a save, another job) waits until the import is over, the editor of an
asset that is replaced closes first, and no mesh is made from broken numbers.
"""

from __future__ import annotations

import importlib
import sys
import types
from pathlib import Path

import pytest

_LISTENER_ROOT = Path(__file__).resolve().parents[1]


@pytest.fixture
def listener(monkeypatch):
    """The listener's modules on a stand-in ``unreal``; ``stub(name, ...)`` replaces one."""
    unreal = types.ModuleType("unreal")
    unreal.log = unreal.log_warning = unreal.log_error = lambda *_a, **_k: None
    monkeypatch.setitem(sys.modules, "unreal", unreal)
    for name in [m for m in sys.modules if m == "listener" or m.startswith("listener.")]:
        monkeypatch.delitem(sys.modules, name)
    monkeypatch.setattr(sys, "path", [str(_LISTENER_ROOT), *sys.path])

    def stub(name: str, **members):
        module = types.ModuleType(name)
        module.__dict__.update(members)
        monkeypatch.setitem(sys.modules, name, module)
        return module

    stub("listener.logutil", log_msg=lambda *_a, **_k: None)
    return types.SimpleNamespace(unreal=unreal, stub=stub)


def _registry(listener, name: str):
    """One registry file by itself: its package imports every other one."""
    listener.stub("listener.dispatch", register=lambda _name: lambda fn: fn)
    listener.stub("listener.registry").__path__ = [str(_LISTENER_ROOT / "listener" / "registry")]
    return importlib.import_module(f"listener.registry.{name}")


def test_a_tick_from_inside_an_import_changes_nothing(listener):
    """An import's progress window ticks the editor while the import still runs. That tick
    used to save the level and run waiting jobs in the middle of it."""
    done: list[str] = []
    nothing = types.SimpleNamespace(invalidate=lambda: done.append("caches dropped"))
    listener.stub("listener.lookup", invalidate=nothing.invalidate)
    listener.stub("listener.registry", scene_graph=nothing)
    listener.stub("listener.ducky_capture", before=lambda *_a: None, after=lambda *_a, **_k: None)
    listener.stub("listener.memory_ledger", read_bytes=lambda: 0, record=lambda *_a: None, settle=lambda *_a: None)
    listener.stub("listener.render_trim", request_trim=lambda **_k: done.append("trim"), tick=lambda: done.append("trim"))
    listener.stub("listener.save_coalesce", flush_pending_save=lambda: done.append("save"))
    listener.stub("listener.traffic", TRAFFIC=types.SimpleNamespace(record_tick=lambda *_a: None))
    listener.stub("listener.dispatch", dispatch=lambda *_a: {})
    listener.unreal._mcp_project_cache = {"at": 9e12, "project_name": "P"}
    tick = importlib.import_module("listener.tick")

    def importing(_command, _params):
        done.clear()
        tick.main_queue.put(lambda: done.append("waiting job"))
        tick.tick_handler(0.016)  # the progress window's tick
        assert done == []
        assert listener.unreal._mcp_nested_last > 0  # health still says a window holds it
        done.append("import over")
        return {}

    tick.dispatch = importing
    tick.command_queue.put(("req_1_1", "import_asset", {}))
    tick.tick_handler(0.016)
    assert done[:2] == ["import over", "save"]
    tick.tick_handler(0.016)
    assert "waiting job" in done


@pytest.fixture
def pipeline(listener):
    steps: list = []
    in_memory = {"/P/Meshes/car.car", "/P/Meshes/car_wheel.car_wheel", "/P/Meshes/car/Materials/paint.paint", "/P/Meshes/tree.tree"}

    class Library:
        does_directory_exist = staticmethod(lambda path: path in ("/P/Meshes", "/P/Meshes/car"))
        save_asset = staticmethod(lambda path, only_if_is_dirty=True: steps.append(("save", path)) or not path.endswith("locked"))

        @staticmethod
        def list_assets(folder, recursive=True):
            found = ["/P/Meshes/car.car", "/P/Meshes/car_wheel.car_wheel", "/P/Meshes/car_door.car_door", "/P/Meshes/tree.tree"]
            return ["/P/Meshes/car/Materials/paint.paint"] if folder.endswith("/car") else found

    def run(tasks):
        steps.append(("import", tasks[0].save))
        tasks[0].imported_object_paths = listener.imported

    unreal = listener.unreal
    listener.imported = ["/P/Meshes/car.car", "/P/Meshes/car.car", "/P/Meshes/car_wheel.car_wheel"]
    unreal.EditorAssetLibrary = Library
    unreal.AssetImportTask = types.SimpleNamespace
    unreal.AssetEditorSubsystem = object
    unreal.find_object = lambda _outer, path: path if path in in_memory else None
    unreal.get_editor_subsystem = lambda _cls: types.SimpleNamespace(close_all_editors_for_asset=lambda asset: steps.append(("close", asset)))
    unreal.AssetToolsHelpers = types.SimpleNamespace(get_asset_tools=lambda: types.SimpleNamespace(import_asset_tasks=run))
    listener.stub("listener.project_paths", content_root=lambda: "/P/", import_destination_leaf=lambda _f: "Meshes",
                  pin_project_folder=lambda path, default_leaf="": path)
    return _registry(listener, "assets_pipeline"), steps


def test_an_import_closes_open_editors_first_and_saves_last(pipeline, tmp_path):
    module, steps = pipeline
    source = tmp_path / "car.fbx"
    source.write_bytes(b"x")
    out = module.import_asset(str(source), "/P/Meshes")
    assert steps == [
        ("close", "/P/Meshes/car.car"), ("close", "/P/Meshes/car_wheel.car_wheel"), ("close", "/P/Meshes/car/Materials/paint.paint"),
        ("import", False),
        ("save", "/P/Meshes/car"), ("save", "/P/Meshes/car_wheel"),
    ]
    assert out["count"] == 3 and "note" not in out and "not_saved" not in out
    steps.clear()
    module.import_asset(str(source), "/P/Meshes", replace_existing=False)
    assert steps[0] == ("import", False)  # nothing is replaced, so nothing is closed


def test_an_import_past_verse_errors_is_not_saved_and_says_so(pipeline, listener, tmp_path):
    module, steps = pipeline
    source = tmp_path / "car.fbx"
    source.write_bytes(b"x")
    out = module.import_asset(str(source), "/P/Meshes", save=False)
    assert not [s for s in steps if s[0] == "save"] and "not saved" in out["note"]
    listener.imported = ["/P/Meshes/locked.locked"]
    assert module.import_asset(str(source), "/P/Meshes")["not_saved"] == ["/P/Meshes/locked"]
    listener.imported = None
    assert module.import_asset(str(source), "/P/Meshes")["note"].startswith("UEFN imported nothing")


def test_an_editor_that_can_not_be_closed_never_stops_the_import(pipeline, listener, tmp_path):
    module, steps = pipeline
    source = tmp_path / "car.fbx"
    source.write_bytes(b"x")
    listener.unreal.get_editor_subsystem = lambda _cls: None
    assert module.import_asset(str(source), "/P/Meshes")["count"] == 3
    assert ("import", False) in steps


def test_names_folders_and_textures_beside_a_file_reach_uefn_as_they_are(pipeline, listener, tmp_path, monkeypatch):
    """Cleaned names made two files one asset, a renamed folder lost the old asset, and a copy
    of an FBX lost the pictures beside it: UEFN gets the person's own file and folder."""
    module, _steps = pipeline
    monkeypatch.delitem(sys.modules, "listener.project_paths")
    paths = importlib.import_module("listener.project_paths")
    monkeypatch.setattr(paths, "content_root", lambda: "/P/")
    monkeypatch.setattr(module, "pin_project_folder", paths.pin_project_folder)
    tasks: list = []

    def run(new):
        tasks.extend(new)
        name = Path(new[0].filename).stem  # UEFN names an asset after its file
        new[0].imported_object_paths = [f"{new[0].destination_path}/{name}.{name}"]

    listener.unreal.AssetToolsHelpers.get_asset_tools = lambda: types.SimpleNamespace(import_asset_tasks=run)
    folder = tmp_path / "my models"
    folder.mkdir()
    (folder / "holz.png").write_bytes(b"x")
    files = [folder / "椅子.fbx", folder / "机.fbx"]
    for file in files:
        file.write_bytes(b"x")
    made = [module.import_asset(str(file), "/P/3D")["imported"][0] for file in files]
    assert made == ["/P/3D/椅子.椅子", "/P/3D/机.机"]
    assert module.import_asset(str(files[0]), "/P/_Core/3D")["destination_path"] == "/P/_Core/3D"
    assert [task.filename for task in tasks] == [str(files[0]), str(files[1]), str(files[0])]
    assert not any(hasattr(task, "destination_name") for task in tasks)


class _Fields(dict):
    get_editor_property = dict.get
    set_editor_property = dict.__setitem__


@pytest.mark.parametrize("preset,shapes,flag,profile", [
    ("BlockAll", 1, "CTF_USE_DEFAULT", "BlockAll"),
    ("overlapall", 1, "CTF_USE_DEFAULT", "OverlapAll"),
    ("NoCollision", 0, "CTF_USE_DEFAULT", "NoCollision"),
    ("SimpleAsComplex", 1, "CTF_USE_SIMPLE_AS_COMPLEX", "Custom"),
    ("ComplexAsSimple", 0, "CTF_USE_COMPLEX_AS_SIMPLE", "Custom"),
])
def test_every_collision_preset_does_what_it_says(listener, preset, shapes, flag, profile):
    unreal = listener.unreal

    class StaticMesh(_Fields):
        shapes = 0

    class Subsystem:
        """The calls as UEFN has them: a wrong number of arguments fails here too."""

        get_simple_collision_count = staticmethod(lambda mesh: 0)
        get_convex_collision_count = staticmethod(lambda mesh: mesh.shapes)

        @staticmethod
        def add_simple_collisions(mesh, shape):
            assert shape == "hull"
            mesh.shapes += 1

        @staticmethod
        def remove_collisions(mesh):
            mesh.shapes = 0
            return True

    body = _Fields(collision_trace_flag="", default_instance=_Fields(collision_profile_name="Custom"))
    mesh = StaticMesh(body_setup=body)
    saved: list = []
    unreal.StaticMesh, unreal.StaticMeshEditorSubsystem = StaticMesh, Subsystem
    unreal.get_editor_subsystem = lambda _cls: Subsystem
    unreal.ScriptCollisionShapeType = types.SimpleNamespace(NDOP26="hull")
    unreal.CollisionTraceFlag = types.SimpleNamespace(**{n: n for n in ("CTF_USE_DEFAULT", "CTF_USE_SIMPLE_AS_COMPLEX", "CTF_USE_COMPLEX_AS_SIMPLE")})
    unreal.EditorAssetLibrary = types.SimpleNamespace(save_loaded_asset=saved.append)
    listener.stub("listener.asset_resolve", load_asset_resolved=lambda _path: (mesh, _path))
    module = _registry(listener, "modeling")
    for _ in range(2):  # a second time adds no second shape
        out = module.set_mesh_collision("/P/Meshes/car", preset)
        assert (out["simple_shapes"], out["collision_trace_flag"]) == (shapes, flag)
    assert body["default_instance"]["collision_profile_name"] == profile and len(saved) == 2
    with pytest.raises(ValueError, match="Unknown collision_preset 'Bouncy'. Use BlockAll"):
        module.set_mesh_collision("/P/Meshes/car", "Bouncy")


def test_a_particle_mesh_is_never_made_from_broken_sizes():
    import math
    import re

    source = (Path(__file__).resolve().parent / "registry" / "niagara.py").read_text(encoding="utf-8")
    space: dict = {"math": math}
    exec("from __future__ import annotations\n" + re.search(r"\ndef _sizes\(.*?(?=\n\ndef |\Z)", source, flags=re.S).group(0), space)
    assert space["_sizes"]("size", 1, "2.5") == [1.0, 2.5]
    for bad in (0, -5, float("nan"), float("inf"), "wide", None):
        with pytest.raises(ValueError, match="radius must be more than 0"):
            space["_sizes"]("radius", bad)

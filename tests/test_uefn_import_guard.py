"""Tests for UEFN 3D import crash prevention (Issue 3):

- Re-entrant Slate tick guard (_tick returns immediately when _mcp_dispatching is True)
- Pure-Python import_guard (NO unreal import): name/destination sanitization, GLB/glTF/FBX/OBJ
  pre-flight validation, ASCII staging + .mtl copy
- Hardened listener import_asset, http timeouts, project_paths USD extensions,
  modeling set_mesh_collision, niagara create_niagara_mesh
- glbops NaN/Inf refusal, DuckyTransform node name, rigged stretch refusal, texture cap
- uefn_popups lone-button rejection for import/interchange/fbx/cancel titles
- media.send_to_uefn empty/unsupported rejection
- project_files.import_external_entries atomic copy via os.replace
"""

from __future__ import annotations

import importlib.util
import json
import math
import os
import struct
import sys
import types
from pathlib import Path
from unittest import mock

import pytest

_ROOT = Path(__file__).resolve().parents[1]
_LISTENER_ROOT = _ROOT / "ducky_app" / "uefn_listener"
_IMPORT_GUARD_PATH = _LISTENER_ROOT / "listener" / "import_guard.py"


def _load_import_guard_standalone():
    """Import import_guard.py with 'unreal' guaranteed absent from sys.modules."""
    saved = sys.modules.pop("unreal", None)
    try:
        spec = importlib.util.spec_from_file_location("import_guard_standalone", _IMPORT_GUARD_PATH)
        assert spec and spec.loader
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        assert "unreal" not in sys.modules
        return mod
    finally:
        if saved is not None:
            sys.modules["unreal"] = saved


guard = _load_import_guard_standalone()


# --------------------------------------------------------------------------- GLB builder helper


def _pack_glb(gltf: dict, binary: bytes = b"", *, version: int = 2, magic: bytes = b"glTF") -> bytes:
    doc = json.dumps(gltf, separators=(",", ":")).encode("utf-8")
    doc += b" " * (-len(doc) % 4)
    body = bytes(binary) + b"\x00" * (-len(binary) % 4)
    chunks = struct.pack("<II", len(doc), 0x4E4F534A) + doc
    if body:
        chunks += struct.pack("<II", len(body), 0x004E4942) + body
    return magic + struct.pack("<II", version, 12 + len(chunks)) + chunks


def _minimal_triangle_glb(
    path: Path,
    *,
    verts: list[float] | None = None,
    indices: list[int] | None = None,
    index_comp_type: int = 5123,
    extra_gltf: dict | None = None,
    extra_bin: bytes = b"",
    pos_min: list | None = None,
    pos_max: list | None = None,
) -> Path:
    coords = verts if verts is not None else [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0]
    bin_buf = bytearray(struct.pack(f"<{len(coords)}f", *coords))
    pos_len = len(bin_buf)
    pos_count = len(coords) // 3

    buffer_views = [{"buffer": 0, "byteOffset": 0, "byteLength": pos_len}]
    pos_acc: dict = {
        "bufferView": 0,
        "componentType": 5126,
        "count": pos_count,
        "type": "VEC3",
    }
    if pos_min is not None:
        pos_acc["min"] = pos_min
    if pos_max is not None:
        pos_acc["max"] = pos_max
    accessors = [pos_acc]
    prim: dict = {"attributes": {"POSITION": 0}}

    if indices is not None:
        fmt_map = {5121: "B", 5123: "H", 5125: "I"}
        bin_buf.extend(b"\x00" * (-len(bin_buf) % 4))
        idx_off = len(bin_buf)
        idx_bytes = struct.pack(f"<{len(indices)}{fmt_map[index_comp_type]}", *indices)
        bin_buf.extend(idx_bytes)
        buffer_views.append({"buffer": 0, "byteOffset": idx_off, "byteLength": len(idx_bytes)})
        accessors.append({
            "bufferView": 1,
            "componentType": index_comp_type,
            "count": len(indices),
            "type": "SCALAR",
        })
        prim["indices"] = 1

    if extra_bin:
        bin_buf.extend(b"\x00" * (-len(bin_buf) % 4))
        bin_buf.extend(extra_bin)

    gltf: dict = {
        "asset": {"version": "2.0"},
        "scene": 0,
        "scenes": [{"nodes": [0]}],
        "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [prim]}],
        "accessors": accessors,
        "bufferViews": buffer_views,
        "buffers": [{"byteLength": len(bin_buf)}],
    }
    if extra_gltf:
        gltf.update(extra_gltf)
    path.write_bytes(_pack_glb(gltf, bytes(bin_buf)))
    return path


def _fake_png_bytes(width: int, height: int) -> bytes:
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + struct.pack(">I", 13) + b"IHDR" + ihdr + b"\x00\x00\x00\x00"


def _fake_jpeg_bytes(width: int, height: int) -> bytes:
    sof0_payload = struct.pack(">BHHB", 8, height, width, 3) + b"\x01\x11\x00\x02\x11\x00\x03\x11\x00"
    seg_len = len(sof0_payload) + 2
    return b"\xff\xd8\xff\xc0" + struct.pack(">H", seg_len) + sof0_payload + b"\xff\xd9"


# --------------------------------------------------------------------------- 1. tick.py re-entrant guard


def test_tick_returns_immediately_when_dispatching(monkeypatch):
    """During nested Slate ticks (e.g. import_asset_tasks progress bar), _tick must NOT
    invalidate caches, drain queues, flush saves, or trim render targets."""
    fake_unreal = types.ModuleType("unreal")
    fake_unreal._mcp_dispatching = True
    fake_unreal._mcp_last_tick_at = 0.0
    fake_unreal._mcp_nested_since = 0.0
    fake_unreal._mcp_nested_last = 0.0
    fake_unreal.log = fake_unreal.log_warning = fake_unreal.log_error = lambda *_a, **_k: None

    monkeypatch.setitem(sys.modules, "unreal", fake_unreal)
    for mod_name in [m for m in sys.modules if m == "listener" or m.startswith("listener.")]:
        monkeypatch.delitem(sys.modules, mod_name)
    monkeypatch.setattr(sys, "path", [str(_LISTENER_ROOT), *sys.path])

    import listener.tick as tick_mod

    called: list[str] = []
    monkeypatch.setattr(tick_mod.lookup, "invalidate", lambda: called.append("lookup.invalidate"))
    monkeypatch.setattr(tick_mod.scene_graph, "invalidate", lambda: called.append("scene_graph.invalidate"))
    monkeypatch.setattr(tick_mod, "_self_heal_stuck_inflight", lambda: called.append("_self_heal"))
    monkeypatch.setattr(tick_mod, "_refresh_project_cache", lambda: called.append("_refresh_project"))
    monkeypatch.setattr(tick_mod, "flush_pending_save", lambda: called.append("flush_pending_save"))
    monkeypatch.setattr(tick_mod.render_trim, "tick", lambda: called.append("render_trim.tick"))
    tick_mod.main_queue.put(lambda: called.append("main_queue"))
    tick_mod.command_queue.put(("req_1_1", "ping", {}))

    try:
        tick_mod._tick(0.016)
        assert called == []
        assert fake_unreal._mcp_last_tick_at > 0.0
        assert fake_unreal._mcp_nested_since > 0.0
        assert fake_unreal._mcp_nested_last == fake_unreal._mcp_last_tick_at
        assert not tick_mod.main_queue.empty()
        assert not tick_mod.command_queue.empty()
    finally:
        while not tick_mod.main_queue.empty():
            tick_mod.main_queue.get_nowait()
        while not tick_mod.command_queue.empty():
            tick_mod.command_queue.get_nowait()


# --------------------------------------------------------------------------- 2. import_guard tests


def test_sanitize_asset_name():
    assert guard.sanitize_asset_name("Épée médiévale (v2)!") == "Epee_medievale_v2"
    assert guard.sanitize_asset_name("123_robot") == "A_123_robot"
    assert guard.sanitize_asset_name("   ???   ") == "A_Asset"
    assert guard.sanitize_asset_name("a___b---c") == "a_b_c"
    assert len(guard.sanitize_asset_name("x" * 100, max_len=32)) == 32
    assert guard.sanitize_asset_name("SM_Hero_01") == "SM_Hero_01"


def test_sanitize_destination_preserves_guid_mount_and_trims_long_pkg():
    mount = "86ef2167-1111-2222-3333-444444444444"
    folder, name = guard.sanitize_destination(
        f"/{mount}/Modèles 3D/Épées (Hero)/",
        r"C:\Users\Léa\Desktop\Épée de feu (final).glb",
    )
    assert folder == f"/{mount}/Modeles_3D/Epees_Hero"
    assert name == "Epee_de_feu_final"

    long_folder = f"/{mount}/" + "/".join(["FolderSegmentName"] * 6)
    clean_folder, trimmed_name = guard.sanitize_destination(
        long_folder,
        "VeryLongAssetNameThatWouldExceedPackageLimit.fbx",
        max_pkg_len=160,
    )
    assert len(f"{clean_folder}/{trimmed_name}") <= 160
    assert trimmed_name

    too_long_folder = f"/{mount}/" + "/".join(["FolderSegmentName"] * 7)
    with pytest.raises(ValueError, match="too long"):
        guard.sanitize_destination(too_long_folder, "Mesh.fbx", max_pkg_len=160)


def test_inspect_rejects_missing_empty_and_unsupported(tmp_path):
    with pytest.raises(ValueError, match="not found"):
        guard.inspect_import_file(str(tmp_path / "nope.glb"))

    empty = tmp_path / "empty.glb"
    empty.write_bytes(b"")
    with pytest.raises(ValueError, match="empty"):
        guard.inspect_import_file(str(empty))

    for ext in (".blend", ".stl", ".ply", ".dae", ".zip", ".rar", ".7z", ".exe", ".dll", ".html", ".htm"):
        f = tmp_path / f"bad{ext}"
        f.write_bytes(b"hello world")
        with pytest.raises(ValueError):
            guard.inspect_import_file(str(f))

    png = tmp_path / "tex.png"
    png.write_bytes(_fake_png_bytes(64, 64))
    meta = guard.inspect_import_file(str(png))
    assert meta["is_3d"] is False


def test_inspect_glb_valid_and_failures(tmp_path, monkeypatch):
    ok_glb = _minimal_triangle_glb(tmp_path / "ok.glb", indices=[0, 1, 2])
    meta = guard.inspect_import_file(str(ok_glb))
    assert meta["is_3d"] is True
    assert meta["format"] == "glb"
    assert meta["triangles"] == 1

    # Bad magic & bad version & truncated chunk
    bad_magic = tmp_path / "bad_magic.glb"
    bad_magic.write_bytes(b"NOPE" + b"\x00" * 32)
    with pytest.raises(ValueError, match="magic"):
        guard.inspect_import_file(str(bad_magic))

    bad_ver = tmp_path / "v1.glb"
    bad_ver.write_bytes(_pack_glb({"asset": {"version": "1.0"}}, version=1))
    with pytest.raises(ValueError, match="version"):
        guard.inspect_import_file(str(bad_ver))

    trunc = tmp_path / "trunc.glb"
    trunc.write_bytes(b"glTF" + struct.pack("<II", 2, 100) + struct.pack("<II", 200, 0x4E4F534A) + b"{}")
    with pytest.raises(ValueError, match="Truncated|corrupt|beyond"):
        guard.inspect_import_file(str(trunc))

    # Crash-prone extensions
    for ext_name in (
        "KHR_draco_mesh_compression",
        "EXT_meshopt_compression",
        "KHR_texture_basisu",
        "EXT_texture_webp",
    ):
        draco = _minimal_triangle_glb(
            tmp_path / f"{ext_name}.glb",
            extra_gltf={"extensionsUsed": [ext_name]},
        )
        with pytest.raises(ValueError, match=ext_name):
            guard.inspect_import_file(str(draco))

    # No geometry
    empty_mesh = tmp_path / "nomesh.glb"
    empty_mesh.write_bytes(_pack_glb({"asset": {"version": "2.0"}, "meshes": []}))
    with pytest.raises(ValueError, match="no mesh geometry"):
        guard.inspect_import_file(str(empty_mesh))

    # NaN in vertex POSITION
    nan_verts = _minimal_triangle_glb(
        tmp_path / "nan_v.glb",
        verts=[0.0, float("nan"), 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
    )
    with pytest.raises(ValueError, match="NaN|non-finite|Non-finite"):
        guard.inspect_import_file(str(nan_verts))

    # Inf in node transform
    inf_node = _minimal_triangle_glb(
        tmp_path / "inf_node.glb",
        extra_gltf={"nodes": [{"mesh": 0, "translation": [0.0, float("inf"), 0.0]}]},
    )
    with pytest.raises(ValueError, match="non-finite"):
        guard.inspect_import_file(str(inf_node))

    # Out-of-range triangle index
    bad_idx = _minimal_triangle_glb(
        tmp_path / "bad_idx.glb",
        indices=[0, 1, 99],
        index_comp_type=5123,
    )
    with pytest.raises(ValueError, match="Out-of-range"):
        guard.inspect_import_file(str(bad_idx))

    # Skin joint out of bounds
    bad_skin = _minimal_triangle_glb(
        tmp_path / "bad_skin.glb",
        extra_gltf={"skins": [{"joints": [0, 5]}]},
    )
    with pytest.raises(ValueError, match="Skin\\[0\\]\\.joints"):
        guard.inspect_import_file(str(bad_skin))

    # NaN in skin inverseBindMatrices
    ibm_bytes = struct.pack("<16f", *([1.0] * 15 + [float("nan")]))
    nan_ibm_path = tmp_path / "nan_ibm.glb"
    base_coords = struct.pack("<9f", 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0)
    full_bin = base_coords + ibm_bytes
    nan_ibm_path.write_bytes(
        _pack_glb(
            {
                "asset": {"version": "2.0"},
                "nodes": [{"mesh": 0}],
                "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
                "skins": [{"joints": [0], "inverseBindMatrices": 1}],
                "accessors": [
                    {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"},
                    {"bufferView": 1, "componentType": 5126, "count": 1, "type": "MAT4"},
                ],
                "bufferViews": [
                    {"buffer": 0, "byteOffset": 0, "byteLength": len(base_coords)},
                    {"buffer": 0, "byteOffset": len(base_coords), "byteLength": len(ibm_bytes)},
                ],
                "buffers": [{"byteLength": len(full_bin)}],
            },
            full_bin,
        )
    )
    with pytest.raises(ValueError, match="inverseBindMatrices"):
        guard.inspect_import_file(str(nan_ibm_path))

    # Oversized PNG & JPEG embedded texture headers
    for img_name, img_bytes in (
        ("big_png.glb", _fake_png_bytes(8192, 2048)),
        ("big_jpg.glb", _fake_jpeg_bytes(2048, 8192)),
    ):
        p = tmp_path / img_name
        full = base_coords + img_bytes
        p.write_bytes(
            _pack_glb(
                {
                    "asset": {"version": "2.0"},
                    "nodes": [{"mesh": 0}],
                    "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
                    "images": [{"bufferView": 1, "mimeType": "image/png"}],
                    "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}],
                    "bufferViews": [
                        {"buffer": 0, "byteOffset": 0, "byteLength": len(base_coords)},
                        {"buffer": 0, "byteOffset": len(base_coords), "byteLength": len(img_bytes)},
                    ],
                    "buffers": [{"byteLength": len(full)}],
                },
                full,
            )
        )
        with pytest.raises(ValueError, match="8192"):
            guard.inspect_import_file(str(p))

    # Caps via env
    monkeypatch.setenv("UEFN_DUCKY_MAX_IMPORT_NODES", "1")
    too_many_nodes = _minimal_triangle_glb(
        tmp_path / "nodes.glb",
        extra_gltf={"nodes": [{"mesh": 0}, {}]},
    )
    with pytest.raises(ValueError, match="scene nodes"):
        guard.inspect_import_file(str(too_many_nodes))
    monkeypatch.delenv("UEFN_DUCKY_MAX_IMPORT_NODES")

    monkeypatch.setenv("UEFN_DUCKY_MAX_IMPORT_MATERIALS", "1")
    too_many_mats = _minimal_triangle_glb(
        tmp_path / "mats.glb",
        extra_gltf={"materials": [{"name": "m1"}, {"name": "m2"}]},
    )
    with pytest.raises(ValueError, match="materials"):
        guard.inspect_import_file(str(too_many_mats))


def test_inspect_gltf_external_uris(tmp_path):
    bin_path = tmp_path / "data.bin"
    coords = struct.pack("<9f", 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0)
    bin_path.write_bytes(coords)
    gltf_doc = {
        "asset": {"version": "2.0"},
        "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}],
        "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": len(coords)}],
        "buffers": [{"uri": "data.bin", "byteLength": len(coords)}],
    }
    gltf_path = tmp_path / "model.gltf"
    gltf_path.write_text(json.dumps(gltf_doc), encoding="utf-8")
    assert guard.inspect_import_file(str(gltf_path))["format"] == "gltf"

    # Missing external buffer fails
    bin_path.unlink()
    with pytest.raises(ValueError, match="Missing external"):
        guard.inspect_import_file(str(gltf_path))


def test_inspect_fbx_binary_and_ascii(tmp_path):
    # Valid binary FBX 7400
    ok_bin = tmp_path / "ok.fbx"
    ok_bin.write_bytes(b"Kaydara FBX Binary  \x00\x1a\x00" + struct.pack("<I", 7400) + b"\x00" * 16)
    meta = guard.inspect_import_file(str(ok_bin))
    assert meta["format"] == "fbx_binary" and meta["fbx_version"] == 7400

    # Truncated binary FBX (< 27 bytes)
    trunc = tmp_path / "trunc.fbx"
    trunc.write_bytes(b"Kaydara FBX Binary  \x00\x1a\x00\x01")
    with pytest.raises(ValueError, match="Truncated binary FBX"):
        guard.inspect_import_file(str(trunc))

    # Legacy binary FBX (< 7100)
    old = tmp_path / "old.fbx"
    old.write_bytes(b"Kaydara FBX Binary  \x00\x1a\x00" + struct.pack("<I", 6100) + b"\x00" * 8)
    with pytest.raises(ValueError, match="legacy binary FBX"):
        guard.inspect_import_file(str(old))

    # Valid ASCII FBX
    ok_ascii = tmp_path / "ascii.fbx"
    ok_ascii.write_text("; FBX 7.4.0\nFBXHeaderExtension: {\n  FBXVersion: 7400\n}\n", encoding="utf-8")
    assert guard.inspect_import_file(str(ok_ascii))["format"] == "fbx_ascii"

    # HTML masquerading as FBX
    html_fbx = tmp_path / "bad.fbx"
    html_fbx.write_text("<!DOCTYPE html><html><body>404</body></html>", encoding="utf-8")
    with pytest.raises(ValueError, match="HTML"):
        guard.inspect_import_file(str(html_fbx))

    # NUL-corrupt non-Kaydara FBX
    nul_fbx = tmp_path / "nul.fbx"
    nul_fbx.write_bytes(b"NOT_FBX\x00\x01\x02\x03")
    with pytest.raises(ValueError, match="NUL"):
        guard.inspect_import_file(str(nul_fbx))


def test_inspect_obj(tmp_path, monkeypatch):
    ok_obj = tmp_path / "tri.obj"
    ok_obj.write_text("v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n", encoding="utf-8")
    meta = guard.inspect_import_file(str(ok_obj))
    assert meta["format"] == "obj" and meta["vertices"] == 3 and meta["triangles"] == 1

    nan_obj = tmp_path / "nan.obj"
    nan_obj.write_text("v 0 nan 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n", encoding="utf-8")
    with pytest.raises(ValueError, match="Non-finite"):
        guard.inspect_import_file(str(nan_obj))

    no_face = tmp_path / "noface.obj"
    no_face.write_text("v 0 0 0\nv 1 0 0\n", encoding="utf-8")
    with pytest.raises(ValueError, match="no valid geometry"):
        guard.inspect_import_file(str(no_face))

    nul_obj = tmp_path / "nul.obj"
    nul_obj.write_bytes(b"v 0 0 0\x00\nf 1 2 3\n")
    with pytest.raises(ValueError, match="NUL"):
        guard.inspect_import_file(str(nul_obj))

    monkeypatch.setenv("UEFN_DUCKY_MAX_IMPORT_TRIS", "1")
    quad_obj = tmp_path / "quad.obj"
    quad_obj.write_text("v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nf 1 2 3 4\n", encoding="utf-8")
    with pytest.raises(ValueError, match="triangles"):
        guard.inspect_import_file(str(quad_obj))


def test_stage_source_file_non_ascii_and_obj_mtl(tmp_path):
    clean = tmp_path / "clean_mesh.glb"
    clean.write_bytes(b"dummy")
    if all(ord(c) < 128 and c not in " ()'\"[]{}#%&+,;=@^`~" for c in str(clean)) and len(str(clean)) <= 200:
        staged, td = guard.stage_source_file(str(clean), "clean_mesh")
        assert staged == str(clean) and td is None

    accent_dir = tmp_path / "Modèles 3D (test)"
    accent_dir.mkdir()
    obj_file = accent_dir / "épée.obj"
    mtl_file = accent_dir / "épée.mtl"
    obj_file.write_text("mtllib épée.mtl\nv 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n", encoding="utf-8")
    mtl_file.write_text("newmtl Steel\n", encoding="utf-8")

    staged, td = guard.stage_source_file(str(obj_file), "Epee")
    assert td is not None
    try:
        assert Path(staged).is_file()
        assert Path(staged).name == "Epee.obj"
        assert (Path(td) / "épée.mtl").is_file()
    finally:
        import shutil
        shutil.rmtree(td, ignore_errors=True)


# --------------------------------------------------------------------------- 3. Listener import_asset, http, modeling, niagara, project_paths


def test_listener_import_asset_hardened(tmp_path, monkeypatch):
    closed_assets: list = []
    saved_pkgs: list[str] = []
    created_tasks: list = []

    class FakeAssetImportTask:
        def __init__(self):
            self.filename = ""
            self.destination_path = ""
            self.destination_name = ""
            self.replace_existing = False
            self.automated = False
            self.save = True
            self.options = None
            self.imported_object_paths = []

    class FakeStaticMeshImportData:
        combine_meshes = False
        build_nanite = True
        auto_generate_collision = True

    class FakeFbxImportUI:
        def __init__(self):
            self.create_physics_asset = True
            self.static_mesh_import_data = FakeStaticMeshImportData()

    class FakeEditorAssetLibrary:
        @staticmethod
        def make_directory(_p):
            return True

        @staticmethod
        def does_asset_exist(_p):
            return True

        @staticmethod
        def load_asset(p):
            return f"EXISTING<{p}>"

        @staticmethod
        def save_asset(pkg, only_if_is_dirty=False):
            saved_pkgs.append(pkg)
            return True

    class FakeAssetEditorSubsystem:
        def close_all_editors_for_asset(self, asset):
            closed_assets.append(asset)

    class FakeAssetTools:
        def import_asset_tasks(self, tasks):
            for t in tasks:
                created_tasks.append(t)
                assert os.path.isfile(t.filename)
                t.imported_object_paths = [f"{t.destination_path}/{t.destination_name}.{t.destination_name}"]

    fake_unreal = types.ModuleType("unreal")
    fake_unreal.AssetImportTask = FakeAssetImportTask
    fake_unreal.FbxImportUI = FakeFbxImportUI
    fake_unreal.EditorAssetLibrary = FakeEditorAssetLibrary
    fake_unreal.AssetEditorSubsystem = FakeAssetEditorSubsystem
    fake_unreal.get_editor_subsystem = lambda cls: cls() if cls is FakeAssetEditorSubsystem else None
    fake_unreal.AssetToolsHelpers = types.SimpleNamespace(get_asset_tools=lambda: FakeAssetTools())

    monkeypatch.setitem(sys.modules, "unreal", fake_unreal)
    for mod_name in [m for m in sys.modules if m == "listener" or m.startswith("listener.")]:
        monkeypatch.delitem(sys.modules, mod_name)
    monkeypatch.setattr(sys, "path", [str(_LISTENER_ROOT), *sys.path])

    import listener.registry.assets_pipeline as ap
    import listener.project_paths as pp
    import listener.http as lhttp

    assert pp.import_destination_leaf("a.usdz") == "Meshes"
    assert pp.import_destination_leaf("a.usda") == "Meshes"
    assert pp.import_destination_leaf("a.usdc") == "Meshes"
    assert lhttp.command_timeout_sec("import_asset") == 180.0
    assert lhttp.command_timeout_sec("forge_import_skeletal") == 180.0
    assert lhttp.command_timeout_sec("execute_python") == 180.0
    assert lhttp.command_timeout_sec("ping") == 30.0

    monkeypatch.setattr(ap, "pin_project_folder", lambda folder, default_leaf="": "/MyIsland/Meshes/Épées (1)")
    monkeypatch.setattr(ap, "_verse_skip_active", lambda: False)

    accent_dir = tmp_path / "Modèles 3D"
    accent_dir.mkdir()
    fbx = accent_dir / "épée (hero).fbx"
    fbx.write_bytes(b"Kaydara FBX Binary  \x00\x1a\x00" + struct.pack("<I", 7400) + b"\x00" * 16)

    res = ap.import_asset(str(fbx), "/Game/Meshes", replace_existing=True)
    assert res["destination_path"] == "/MyIsland/Meshes/Epees_1"
    assert res["destination_name"] == "epee_hero"
    assert res["staged"] is True
    assert closed_assets == ["EXISTING</MyIsland/Meshes/Epees_1/epee_hero>"]
    assert saved_pkgs == ["/MyIsland/Meshes/Epees_1/epee_hero"]

    task = created_tasks[0]
    assert task.save is False
    assert task.automated is True
    assert task.destination_name == "epee_hero"
    assert task.options.create_physics_asset is False
    assert task.options.static_mesh_import_data.combine_meshes is True
    assert task.options.static_mesh_import_data.build_nanite is False
    assert task.options.static_mesh_import_data.auto_generate_collision is True
    # Temp staging dir cleaned up in finally
    assert not os.path.exists(task.filename)

    # When verse_skip_active is True, packages are NOT saved
    saved_pkgs.clear()
    monkeypatch.setattr(ap, "_verse_skip_active", lambda: True)
    res2 = ap.import_asset(str(fbx), "/Game/Meshes", replace_existing=False)
    assert res2["saved"] == []
    assert saved_pkgs == []


def test_modeling_set_mesh_collision_skips_convex_when_appropriate(monkeypatch):
    convex_calls: list = []

    class FakeBodySetup:
        def __init__(self):
            self.props = {}
            self.default_instance = types.SimpleNamespace(
                props={},
                set_editor_property=lambda k, v: self.default_instance.props.__setitem__(k, v),
            )

        def set_editor_property(self, k, v):
            self.props[k] = v

        def get_editor_property(self, k):
            if k == "default_instance":
                return self.default_instance
            return self.props.get(k)

    class FakeStaticMesh:
        def __init__(self, tris: int):
            self._tris = tris
            self.body_setup = FakeBodySetup()

        def get_num_triangles(self, _lod):
            return self._tris

        def get_editor_property(self, k):
            if k == "body_setup":
                return self.body_setup
            return None

    class FakeSub:
        def set_convex_decomposition_collisions(self, mesh, hull_count):
            convex_calls.append((mesh, hull_count))

    fake_unreal = types.ModuleType("unreal")
    fake_unreal.StaticMesh = FakeStaticMesh
    fake_unreal.CollisionTraceFlag = types.SimpleNamespace(
        CTF_USE_DEFAULT="CTF_USE_DEFAULT",
        CTF_USE_SIMPLE_AS_COMPLEX="CTF_USE_SIMPLE_AS_COMPLEX",
        CTF_USE_COMPLEX_AS_SIMPLE="CTF_USE_COMPLEX_AS_SIMPLE",
    )
    fake_unreal.StaticMeshEditorSubsystem = FakeSub
    fake_unreal.get_editor_subsystem = lambda _cls: FakeSub()
    fake_unreal.EditorAssetLibrary = types.SimpleNamespace(save_loaded_asset=lambda _m: True)

    monkeypatch.setitem(sys.modules, "unreal", fake_unreal)
    for mod_name in [m for m in sys.modules if m == "listener" or m.startswith("listener.")]:
        monkeypatch.delitem(sys.modules, mod_name)
    monkeypatch.setattr(sys, "path", [str(_LISTENER_ROOT), *sys.path])

    import listener.registry.modeling as modeling

    # Normal mesh with BlockAll -> runs convex decomposition
    mesh_ok = FakeStaticMesh(500)
    monkeypatch.setattr(modeling, "_load_static_mesh", lambda _p: mesh_ok)
    res = modeling.set_mesh_collision("/Proj/M", "BlockAll")
    assert "convex_skipped" not in res
    assert len(convex_calls) == 1
    assert mesh_ok.body_setup.props["collision_trace_flag"] == "CTF_USE_DEFAULT"

    # NoCollision -> skips convex decomposition
    convex_calls.clear()
    res_no = modeling.set_mesh_collision("/Proj/M", "NoCollision")
    assert res_no["convex_skipped"] == "preset_NoCollision"
    assert convex_calls == []

    # High-poly mesh (>100k tris) -> skips convex decomposition
    mesh_hi = FakeStaticMesh(150_000)
    monkeypatch.setattr(modeling, "_load_static_mesh", lambda _p: mesh_hi)
    res_hi = modeling.set_mesh_collision("/Proj/M", "BlockAll")
    assert "too_many_triangles" in res_hi["convex_skipped"]
    assert convex_calls == []

    # 0-triangle mesh -> skips convex decomposition
    mesh_zero = FakeStaticMesh(0)
    monkeypatch.setattr(modeling, "_load_static_mesh", lambda _p: mesh_zero)
    res_zero = modeling.set_mesh_collision("/Proj/M", "BlockAll")
    assert res_zero["convex_skipped"] == "zero_triangles"
    assert convex_calls == []

    # Unknown preset raises ValueError
    with pytest.raises(ValueError, match="Unknown collision_preset"):
        modeling.set_mesh_collision("/Proj/M", "BogusPreset")


def test_niagara_create_mesh_rejects_invalid_dimensions(monkeypatch):
    fake_unreal = types.ModuleType("unreal")
    monkeypatch.setitem(sys.modules, "unreal", fake_unreal)
    for mod_name in [m for m in sys.modules if m == "listener" or m.startswith("listener.")]:
        monkeypatch.delitem(sys.modules, mod_name)
    monkeypatch.setattr(sys, "path", [str(_LISTENER_ROOT), *sys.path])

    import listener.registry.niagara as niagara

    with pytest.raises(ValueError, match="radius"):
        niagara.create_niagara_mesh("SM_Orb", radius=0.0)
    with pytest.raises(ValueError, match="radius"):
        niagara.create_niagara_mesh("SM_Orb", radius=float("nan"))
    with pytest.raises(ValueError, match="height"):
        niagara.create_niagara_mesh("SM_Orb", height=-5.0)
    with pytest.raises(ValueError, match="size"):
        niagara.create_niagara_mesh("SM_Orb", size=[10.0, float("inf"), 10.0])
    with pytest.raises(ValueError, match="scale"):
        niagara.create_niagara_mesh("SM_Orb", scale=[1.0, 0.0, 1.0])


# --------------------------------------------------------------------------- 4. glbops, uefn_popups, media, project_files


def test_glbops_hardening_nan_wrapper_name_rigged_stretch_and_tex_cap(tmp_path, monkeypatch):
    from PIL import Image
    from backend.automations import glbops

    # Standard cube-ish triangle
    src = _minimal_triangle_glb(
        tmp_path / "tri.glb",
        verts=[0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 4.0, 6.0],
    )
    out = glbops.fit_box({"height": 2}, {"mesh": str(src)}, tmp_path / "fit")
    gltf, _ = glbops.read(out["outputs"]["mesh"]["path"])
    assert gltf["nodes"][-1]["name"] == "DuckyTransform"

    # Reject NaN in numeric input
    with pytest.raises(ValueError, match="finite"):
        glbops.fit_box({"height": float("nan")}, {"mesh": str(src)}, tmp_path / "nan")
    with pytest.raises(ValueError, match="finite"):
        glbops.rotate({"x": float("inf")}, {"mesh": str(src)}, tmp_path / "inf")

    # Reject NaN in write() via allow_nan=False
    with pytest.raises(ValueError):
        glbops.write({"asset": {"version": "2.0"}, "nodes": [{"translation": [float("nan"), 0, 0]}]}, b"", tmp_path / "bad.glb")

    # Rigged GLB refuses non-uniform stretch=True, allows uniform
    rigged = _minimal_triangle_glb(
        tmp_path / "rigged.glb",
        verts=[0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 4.0, 6.0],
        extra_gltf={"skins": [{"joints": [0]}]},
    )
    with pytest.raises(ValueError, match="rigged"):
        glbops.fit_box({"width": 4.0, "stretch": True}, {"mesh": str(rigged)}, tmp_path / "rig_stretch")
    ok_uniform = glbops.fit_box({"height": 2.0, "stretch": False}, {"mesh": str(rigged)}, tmp_path / "rig_uniform")
    assert ok_uniform["ok"] is True

    # apply_textures caps oversized images
    monkeypatch.setenv("UEFN_DUCKY_MAX_IMPORT_TEX_DIM", "64")
    big_img = tmp_path / "big.png"
    Image.new("RGB", (256, 128), (120, 80, 40)).save(big_img, "PNG")
    tex_out = glbops.apply_textures({}, {"mesh": str(src), "base_color": str(big_img)}, tmp_path / "tex")
    t_gltf, t_bin = glbops.read(tex_out["outputs"]["mesh"]["path"])
    bv = t_gltf["bufferViews"][t_gltf["images"][0]["bufferView"]]
    embedded = bytes(t_bin[bv["byteOffset"] : bv["byteOffset"] + bv["byteLength"]])
    dims = guard._parse_png_dimensions(embedded)
    assert dims == (64, 32)


def test_uefn_popups_rejects_import_interchange_fbx_cancel():
    from backend.tools.core import uefn_popups as popups

    btn = [{"primary": True}]
    base = {"hwnd": 1, "rect": {"width": 400, "height": 200}, "blocking": True, "enabled": True}
    for title in (
        "FBX Import Options",
        "Interchange Import Progress",
        "Import Asset",
        "Cancel Import?",
    ):
        assert popups.is_lone_button_popup({**base, "title": title}, btn) is False
    # Normal message box still allowed
    assert popups.is_lone_button_popup({**base, "title": "Unable to Refresh"}, btn) is True


def test_media_send_to_uefn_rejects_empty_and_unsupported(tmp_path, monkeypatch):
    from backend.automations import media

    called = []
    monkeypatch.setattr(media, "tool_fn", lambda name: (lambda **kw: called.append(kw) or '{"imported": []}') if name == "import_asset" else None)

    empty = tmp_path / "empty.glb"
    empty.write_bytes(b"")
    res_empty = media.send_to_uefn({}, {"file": str(empty)})
    assert res_empty["ok"] is False and "empty" in res_empty["error"].lower()
    assert called == []

    stl = tmp_path / "part.stl"
    stl.write_bytes(b"solid test\nendsolid\n")
    res_stl = media.send_to_uefn({}, {"file": str(stl)})
    assert res_stl["ok"] is False and ".stl" in res_stl["error"]
    assert called == []


def test_project_files_atomic_copy_leaves_no_tmp_files(tmp_path):
    from frontend.ui_web import project_files

    src = tmp_path / "model.glb"
    src.write_bytes(b"glTF-payload-12345")
    dst_dir = tmp_path / "Content"
    dst_dir.mkdir()
    dst = dst_dir / "model.glb"

    with mock.patch("frontend.ui_web.project_files.os.replace", wraps=os.replace) as spy_replace:
        project_files._atomic_copy_file(src, dst)
        assert spy_replace.call_count == 1
        tmp_arg, dst_arg = spy_replace.call_args[0]
        assert str(tmp_arg).endswith(".tmp")
        assert Path(dst_arg) == dst

    assert dst.read_bytes() == b"glTF-payload-12345"
    assert [p.name for p in dst_dir.iterdir()] == ["model.glb"]

"""The 3D steps answer as their Rust twins do: the same cases as the tests in `nodes/glb.rs`
and `runner/media.rs`."""

from __future__ import annotations

import struct

import pytest

from backend.automations import glbops, media


def _triangle(path, bones: int = 0) -> str:
    """One triangle from (0,0,0) to (2,4,6)."""
    gltf = {
        "asset": {"version": "2.0"}, "scene": 0, "scenes": [{"nodes": [0]}], "nodes": [{"mesh": 0}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}],
        "bufferViews": [{"buffer": 0, "byteLength": 36}], "buffers": [{"byteLength": 36}],
    }
    if bones:
        gltf["nodes"] += [{"name": f"bone{i}"} for i in range(bones)]
        gltf["skins"] = [{"joints": list(range(1, bones + 1))}]
    return str(glbops.write(gltf, struct.pack("<9f", 0, 0, 0, 2, 0, 0, 0, 4, 6), path))


def test_a_rigged_model_is_never_stretched_unevenly(tmp_path):
    plain, rigged = _triangle(tmp_path / "plain.glb"), _triangle(tmp_path / "rigged.glb", bones=300)

    def fit(mesh, **cfg):
        return glbops.fit_box(cfg, {"mesh": mesh}, tmp_path / "fit")["result"]["scale"]

    with pytest.raises(ValueError, match="has a skeleton.*Turn off Stretch"):
        fit(rigged, height=8, stretch=True)
    assert fit(plain, height=8, stretch=True) == [1, 2, 1]
    assert fit(rigged, height=8) == [2, 2, 2]
    assert fit(rigged, width=4, height=8, depth=12, stretch=True) == [2, 2, 2]  # even on every side


def test_the_new_root_has_no_space_in_its_name(tmp_path):
    out = glbops.set_origin({}, {"mesh": _triangle(tmp_path / "a.glb")}, tmp_path / "out")
    gltf, _ = glbops.read(out["outputs"]["mesh"]["path"])
    assert gltf["scenes"][0]["nodes"] == [1] and gltf["nodes"][1]["name"] == "DuckyTransform"


@pytest.mark.parametrize("size,fitted", [((8192, 100), (4096, 50)), ((3, 5000), (2, 4096)), ((1, 9000), (1, 4096)), ((4096, 7), (4096, 7))])
def test_a_texture_over_the_limit_is_made_smaller(size, fitted):
    from PIL import Image

    for mode in ("L", "LA", "RGB", "RGBA"):
        assert glbops._within_limit(Image.new(mode, size)).size == fitted


def test_a_kind_uefn_has_no_importer_for_is_named_before_anything_is_imported(tmp_path, monkeypatch):
    sent: list[str] = []
    monkeypatch.setattr(media, "tool_fn", lambda _name: lambda **args: sent.append(args["source_file"]) or {"ok": True})
    files = []
    for name in ("car.glb", "car.STL"):
        (tmp_path / name).write_bytes(b"x")
        files.append(str(tmp_path / name))
    out = media.send_to_uefn({}, {"file": files})
    assert out["ok"] is False and "UEFN can't import .stl files" in out["error"] and "car.STL" in out["error"]
    assert sent == []
    assert media.send_to_uefn({}, {"file": files[:1]})["ok"] is True and sent == files[:1]

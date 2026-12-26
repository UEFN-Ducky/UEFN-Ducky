"""Pure-Python pre-flight validator, name sanitizer, and ASCII path stager for UEFN asset imports.

Zero ``unreal`` imports so this module can be unit-tested standalone and reused
outside the editor (workflows, plugins, CLI checks).
"""

from __future__ import annotations

import array
import base64
import json
import math
import os
import re
import shutil
import struct
import sys
import tempfile
import unicodedata
from typing import Any
from urllib.parse import unquote

# Extensions UEFN cannot import (or that crash / stall the Interchange pipeline).
_REJECTED_3D_EXTS = frozenset({
    ".blend",
    ".stl",
    ".ply",
    ".dae",
    ".3ds",
    ".max",
    ".c4d",
    ".lwo",
    ".ma",
    ".mb",
})
_REJECTED_ARCHIVE_EXTS = frozenset({".zip", ".rar", ".7z", ".tar", ".gz"})
_REJECTED_EXEC_EXTS = frozenset({".exe", ".dll"})
_REJECTED_HTML_EXTS = frozenset({".html", ".htm"})

_SUPPORTED_3D_EXTS = frozenset({
    ".glb",
    ".gltf",
    ".fbx",
    ".obj",
    ".usd",
    ".usdz",
    ".usda",
    ".usdc",
})
_SINGLE_FILE_3D_EXTS = frozenset({".fbx", ".glb", ".obj", ".usdz"})

# glTF extensions known to crash or fail fatally inside UEFN's Interchange importer.
_CRASH_GLTF_EXTENSIONS = frozenset({
    "KHR_draco_mesh_compression",
    "EXT_meshopt_compression",
    "KHR_texture_basisu",
    "EXT_texture_webp",
})

_GLB_MAGIC = b"glTF"
_GLB_CHUNK_JSON = 0x4E4F534A
_GLB_CHUNK_BIN = 0x004E4942

_FBX_BINARY_MAGIC = b"Kaydara FBX Binary  \x00"
_FBX_MIN_VERSION = 7100

_COMP_SIZES = {
    5120: 1,  # BYTE
    5121: 1,  # UNSIGNED_BYTE
    5122: 2,  # SHORT
    5123: 2,  # UNSIGNED_SHORT
    5125: 4,  # UNSIGNED_INT
    5126: 4,  # FLOAT
}
_TYPE_COUNTS = {
    "SCALAR": 1,
    "VEC2": 2,
    "VEC3": 3,
    "VEC4": 4,
    "MAT2": 4,
    "MAT3": 9,
    "MAT4": 16,
}
_INDEX_ARRAY_CODES = {
    5121: "B",  # UNSIGNED_BYTE
    5123: "H",  # UNSIGNED_SHORT
    5125: "I",  # UNSIGNED_INT
}

_UNSAFE_PATH_CHARS = frozenset(" ()'\"[]{}#%&+,;=@^`~")
_HTML_HEAD_RE = re.compile(rb"^\s*(?:<!doctype\s+html|<html\b|<head\b|<body\b)", re.IGNORECASE)
_FBX_ASCII_VER_RE = re.compile(r"FBXVersion\s*:\s*(\d+)")
_OBJ_MTLLIB_RE = re.compile(r"^\s*mtllib\s+(.+?)\s*$", re.IGNORECASE)


def _env_int(name: str, default: int) -> int:
    raw = os.environ.get(name, "").strip()
    if raw:
        try:
            val = int(raw)
            if val > 0:
                return val
        except ValueError:
            pass
    return default


def _env_float(name: str, default: float) -> float:
    raw = os.environ.get(name, "").strip()
    if raw:
        try:
            val = float(raw)
            if math.isfinite(val) and val > 0:
                return val
        except ValueError:
            pass
    return default


# --------------------------------------------------------------------------- name & path sanitization


def sanitize_asset_name(raw: str, max_len: int = 64) -> str:
    """Convert an arbitrary string into a safe Unreal/UEFN ASCII asset identifier."""
    text = unicodedata.normalize("NFKD", str(raw or "")).encode("ascii", "ignore").decode("ascii")
    text = re.sub(r"[^A-Za-z0-9_]", "_", text)
    text = re.sub(r"_+", "_", text).strip("_")
    if not text:
        text = "A_Asset"
    elif text[0].isdigit():
        text = f"A_{text}"
    if max_len > 0 and len(text) > max_len:
        trimmed = text[:max_len].rstrip("_")
        text = trimmed or text[:max_len]
    return text


def sanitize_destination(
    destination_path: str,
    source_file: str,
    max_pkg_len: int = 160,
) -> tuple[str, str]:
    """Sanitize folder segments (preserving leading ``/MountPoint``) and derive a safe asset name.

    Returns ``(clean_destination_path, safe_destination_name)``.
    """
    raw_dir = str(destination_path or "").strip().replace("\\", "/")
    while raw_dir.endswith("/") and len(raw_dir) > 1:
        raw_dir = raw_dir[:-1]

    leading_slash = raw_dir.startswith("/")
    parts = [p for p in raw_dir.split("/") if p and p not in (".", "..")]

    if leading_slash and parts:
        # Preserve the mount point verbatim (UEFN root mounts may be GUIDs with hyphens).
        mount = parts[0]
        subfolders = [sanitize_asset_name(seg, max_len=64) for seg in parts[1:]]
        clean_folder = "/" + "/".join([mount, *subfolders])
    elif parts:
        subfolders = [sanitize_asset_name(seg, max_len=64) for seg in parts]
        clean_folder = "/".join(subfolders)
    else:
        clean_folder = "/" if leading_slash else ""

    stem = os.path.splitext(os.path.basename(str(source_file or "")))[0]
    dest_name = sanitize_asset_name(stem, max_len=64)

    if max_pkg_len > 0 and len(f"{clean_folder}/{dest_name}") > max_pkg_len:
        avail = max_pkg_len - len(clean_folder) - 1
        if avail < 1:
            raise ValueError(
                f"Destination folder path is too long ({len(clean_folder)} chars, limit {max_pkg_len}): {clean_folder}"
            )
        trimmed = dest_name[:avail].rstrip("_")
        dest_name = trimmed or dest_name[:avail]

    return clean_folder, dest_name


# --------------------------------------------------------------------------- image header dimensions


def _parse_png_dimensions(data: bytes | memoryview) -> tuple[int, int] | None:
    if len(data) < 24 or bytes(data[:8]) != b"\x89PNG\r\n\x1a\n":
        return None
    if bytes(data[12:16]) != b"IHDR":
        return None
    w, h = struct.unpack_from(">II", data, 16)
    return int(w), int(h)


def _parse_jpeg_dimensions(data: bytes | memoryview) -> tuple[int, int] | None:
    n = len(data)
    if n < 4 or data[0] != 0xFF or data[1] != 0xD8:
        return None
    i = 2
    while i + 1 < n:
        # Skip padding 0xFF bytes.
        while i < n and data[i] != 0xFF:
            i += 1
        while i < n and data[i] == 0xFF:
            i += 1
        if i >= n:
            break
        marker = data[i]
        i += 1
        # Standalone markers without length field.
        if marker in (0xD8, 0xD9, 0x01) or (0xD0 <= marker <= 0xD7):
            if marker == 0xD9:
                break
            continue
        if i + 2 > n:
            break
        seg_len = (data[i] << 8) | data[i + 1]
        if seg_len < 2 or i + seg_len > n:
            break
        # SOF0..SOF3, SOF5..SOF7, SOF9..SOF11, SOF13..SOF15
        if marker in (0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF):
            if seg_len >= 7:
                h, w = struct.unpack_from(">HH", data, i + 3)
                return int(w), int(h)
            return None
        i += seg_len
    return None


def _probe_image_dimensions(data: bytes | memoryview) -> tuple[int, int] | None:
    dims = _parse_png_dimensions(data)
    if dims is not None:
        return dims
    return _parse_jpeg_dimensions(data)


# --------------------------------------------------------------------------- glTF / GLB validation


def _check_finite_numbers(values: Any, label: str) -> None:
    if not isinstance(values, (list, tuple)):
        return
    for idx, v in enumerate(values):
        if isinstance(v, bool) or not isinstance(v, (int, float)) or not math.isfinite(float(v)):
            raise ValueError(f"Invalid non-finite number in {label}[{idx}]: {v!r}")


def _accessor_layout(
    gltf: dict[str, Any],
    acc_idx: Any,
    bin_len: int,
    *,
    label: str,
    require_buffer: bool = True,
) -> tuple[dict[str, Any], int, int, int, int]:
    """Validate accessor & bufferView bounds. Returns ``(acc, start, count, stride, elem_size)``."""
    accessors = gltf.get("accessors") or []
    if not isinstance(acc_idx, int) or isinstance(acc_idx, bool) or not (0 <= acc_idx < len(accessors)):
        raise ValueError(f"Invalid accessor index {acc_idx!r} for {label}")
    acc = accessors[acc_idx]
    if not isinstance(acc, dict):
        raise ValueError(f"Malformed accessor[{acc_idx}] for {label}")

    comp_type = acc.get("componentType")
    acc_type = acc.get("type")
    comp_size = _COMP_SIZES.get(comp_type)
    comp_count = _TYPE_COUNTS.get(acc_type)
    if comp_size is None or comp_count is None:
        raise ValueError(
            f"Unsupported accessor[{acc_idx}] format (componentType={comp_type!r}, type={acc_type!r}) for {label}"
        )
    count = acc.get("count")
    if not isinstance(count, int) or isinstance(count, bool) or count < 0:
        raise ValueError(f"Invalid accessor[{acc_idx}].count={count!r} for {label}")

    elem_size = comp_size * comp_count
    bv_idx = acc.get("bufferView")
    if bv_idx is None:
        if require_buffer and count > 0:
            raise ValueError(f"Accessor[{acc_idx}] for {label} is missing a bufferView")
        return acc, 0, count, elem_size, elem_size

    buffer_views = gltf.get("bufferViews") or []
    if not isinstance(bv_idx, int) or isinstance(bv_idx, bool) or not (0 <= bv_idx < len(buffer_views)):
        raise ValueError(f"Invalid bufferView index {bv_idx!r} on accessor[{acc_idx}] ({label})")
    bv = buffer_views[bv_idx]
    if not isinstance(bv, dict):
        raise ValueError(f"Malformed bufferView[{bv_idx}] for {label}")

    bv_offset = int(bv.get("byteOffset") or 0)
    bv_len = bv.get("byteLength")
    if not isinstance(bv_len, int) or isinstance(bv_len, bool) or bv_len < 0 or bv_offset < 0:
        raise ValueError(f"Invalid bufferView[{bv_idx}] offset/length ({bv_offset}/{bv_len}) for {label}")
    if bin_len >= 0 and bv_offset + bv_len > bin_len:
        raise ValueError(
            f"bufferView[{bv_idx}] ({bv_offset}..{bv_offset + bv_len}) exceeds BIN buffer size ({bin_len} bytes)"
        )

    acc_offset = int(acc.get("byteOffset") or 0)
    if acc_offset < 0:
        raise ValueError(f"Negative accessor[{acc_idx}].byteOffset ({acc_offset}) for {label}")
    stride = int(bv.get("byteStride") or 0) or elem_size
    if stride < elem_size:
        raise ValueError(
            f"bufferView[{bv_idx}].byteStride ({stride}) is smaller than element size ({elem_size}) for {label}"
        )
    if count > 0:
        required_in_view = acc_offset + (count - 1) * stride + elem_size
        if required_in_view > bv_len:
            raise ValueError(
                f"accessor[{acc_idx}] ({label}) needs {required_in_view} bytes but bufferView[{bv_idx}] has {bv_len}"
            )
        start = bv_offset + acc_offset
        if bin_len >= 0 and start + (count - 1) * stride + elem_size > bin_len:
            raise ValueError(
                f"accessor[{acc_idx}] ({label}) exceeds BIN chunk size ({bin_len} bytes)"
            )
        return acc, start, count, stride, elem_size
    return acc, bv_offset + acc_offset, 0, stride, elem_size


def _scan_floats_finite(
    bin_data: memoryview,
    start: int,
    count: int,
    stride: int,
    floats_per_elem: int,
    label: str,
) -> None:
    if count <= 0:
        return
    elem_bytes = floats_per_elem * 4
    if stride == elem_bytes:
        arr = array.array("f")
        arr.frombytes(bin_data[start : start + count * elem_bytes])
        if sys.byteorder != "little":
            arr.byteswap()
        if not all(map(math.isfinite, arr)):
            raise ValueError(f"Non-finite (NaN/Inf) float data detected in {label}")
    else:
        fmt = f"<{floats_per_elem}f"
        for i in range(count):
            vals = struct.unpack_from(fmt, bin_data, start + i * stride)
            for v in vals:
                if not math.isfinite(v):
                    raise ValueError(f"Non-finite (NaN/Inf) float data detected in {label} at element {i}")


def _scan_indices_in_range(
    bin_data: memoryview,
    start: int,
    count: int,
    stride: int,
    comp_type: int,
    pos_count: int,
    label: str,
) -> None:
    if count <= 0:
        return
    code = _INDEX_ARRAY_CODES.get(comp_type)
    if code is None:
        raise ValueError(f"Unsupported index componentType {comp_type!r} for {label}")
    elem_size = _COMP_SIZES[comp_type]
    if stride == elem_size:
        arr = array.array(code)
        arr.frombytes(bin_data[start : start + count * elem_size])
        if sys.byteorder != "little" and elem_size > 1:
            arr.byteswap()
        if max(arr) >= pos_count:
            raise ValueError(
                f"Out-of-range triangle index ({max(arr)} >= {pos_count} vertices) in {label}"
            )
    else:
        fmt = f"<{code}"
        for i in range(count):
            idx = struct.unpack_from(fmt, bin_data, start + i * stride)[0]
            if idx >= pos_count:
                raise ValueError(
                    f"Out-of-range triangle index ({idx} >= {pos_count} vertices) in {label} at {i}"
                )


def _validate_gltf_doc(
    gltf: dict[str, Any],
    bin_data: memoryview | None,
    *,
    fmt: str,
    size_bytes: int,
    base_dir: str | None = None,
) -> dict[str, Any]:
    if not isinstance(gltf, dict):
        raise ValueError(f"Malformed {fmt.upper()}: root JSON must be an object.")

    asset = gltf.get("asset")
    if isinstance(asset, dict):
        ver = str(asset.get("version") or "").strip()
        if ver and not ver.startswith("2."):
            raise ValueError(f"Unsupported glTF asset version {ver!r}; only glTF 2.x is supported.")

    # Reject crash-prone UEFN Interchange extensions.
    used = set(gltf.get("extensionsUsed") or []) | set(gltf.get("extensionsRequired") or [])
    blocked = sorted(ext for ext in used if ext in _CRASH_GLTF_EXTENSIONS)
    if blocked:
        raise ValueError(
            f"Unsupported glTF extension(s) that crash UEFN Interchange: {', '.join(blocked)}. "
            "Re-export uncompressed glTF/GLB with PNG/JPEG textures (e.g. from Blender)."
        )

    max_tris = _env_int("UEFN_DUCKY_MAX_IMPORT_TRIS", 500_000)
    max_nodes = _env_int("UEFN_DUCKY_MAX_IMPORT_NODES", 250)
    max_materials = _env_int("UEFN_DUCKY_MAX_IMPORT_MATERIALS", 64)
    max_tex_dim = _env_int("UEFN_DUCKY_MAX_IMPORT_TEX_DIM", 4096)

    nodes = gltf.get("nodes") or []
    materials = gltf.get("materials") or []
    skins = gltf.get("skins") or []
    meshes = gltf.get("meshes") or []
    images = gltf.get("images") or []

    if not isinstance(nodes, list):
        raise ValueError("Malformed glTF: 'nodes' must be a list.")
    if not isinstance(materials, list):
        raise ValueError("Malformed glTF: 'materials' must be a list.")
    if not isinstance(skins, list):
        raise ValueError("Malformed glTF: 'skins' must be a list.")
    if not isinstance(meshes, list):
        raise ValueError("Malformed glTF: 'meshes' must be a list.")

    if len(nodes) > max_nodes:
        raise ValueError(
            f"3D model has {len(nodes)} scene nodes (limit {max_nodes}; set UEFN_DUCKY_MAX_IMPORT_NODES to override). "
            "Merge static sub-meshes before importing into UEFN."
        )
    if len(materials) > max_materials:
        raise ValueError(
            f"3D model has {len(materials)} materials (limit {max_materials}; set UEFN_DUCKY_MAX_IMPORT_MATERIALS to override). "
            "Bake/atlas materials before importing into UEFN."
        )

    # Validate node transforms for NaN/Inf.
    for n_idx, node in enumerate(nodes):
        if not isinstance(node, dict):
            continue
        for field in ("translation", "rotation", "scale", "matrix"):
            if field in node and node[field] is not None:
                _check_finite_numbers(node[field], f"nodes[{n_idx}].{field}")

    bin_len = len(bin_data) if bin_data is not None else -1

    # Validate skins: joint indices in range + finite inverseBindMatrices.
    for s_idx, skin in enumerate(skins):
        if not isinstance(skin, dict):
            continue
        joints = skin.get("joints") or []
        for j_pos, joint in enumerate(joints):
            if not isinstance(joint, int) or isinstance(joint, bool) or not (0 <= joint < len(nodes)):
                raise ValueError(
                    f"Skin[{s_idx}].joints[{j_pos}] references invalid node index {joint!r} (node count: {len(nodes)})"
                )
        skel = skin.get("skeleton")
        if skel is not None:
            if not isinstance(skel, int) or isinstance(skel, bool) or not (0 <= skel < len(nodes)):
                raise ValueError(
                    f"Skin[{s_idx}].skeleton references invalid node index {skel!r} (node count: {len(nodes)})"
                )
        ibm = skin.get("inverseBindMatrices")
        if ibm is not None:
            acc, start, count, stride, _elem = _accessor_layout(
                gltf, ibm, bin_len, label=f"skins[{s_idx}].inverseBindMatrices", require_buffer=(bin_data is not None)
            )
            if acc.get("componentType") != 5126 or acc.get("type") != "MAT4":
                raise ValueError(f"skins[{s_idx}].inverseBindMatrices must be FLOAT MAT4")
            if bin_data is not None and acc.get("bufferView") is not None:
                _scan_floats_finite(bin_data, start, count, stride, 16, f"skins[{s_idx}].inverseBindMatrices")

    # Validate meshes, primitives, accessors, vertex positions, and triangle indices.
    total_tris = 0
    valid_pos_prims = 0
    for m_idx, mesh in enumerate(meshes):
        if not isinstance(mesh, dict):
            continue
        prims = mesh.get("primitives") or []
        for p_idx, prim in enumerate(prims):
            if not isinstance(prim, dict):
                continue
            attrs = prim.get("attributes") or {}
            if not isinstance(attrs, dict):
                continue
            pos_idx = attrs.get("POSITION")
            pos_count = 0
            for attr_name, acc_idx in attrs.items():
                acc, start, count, stride, _elem = _accessor_layout(
                    gltf,
                    acc_idx,
                    bin_len,
                    label=f"meshes[{m_idx}].primitives[{p_idx}].attributes.{attr_name}",
                    require_buffer=(bin_data is not None),
                )
                if attr_name == "POSITION":
                    if acc.get("componentType") != 5126 or acc.get("type") != "VEC3":
                        raise ValueError(
                            f"meshes[{m_idx}].primitives[{p_idx}] POSITION must be FLOAT VEC3"
                        )
                    if count > 0:
                        valid_pos_prims += 1
                    pos_count = count
                    if "min" in acc and acc["min"] is not None:
                        _check_finite_numbers(acc["min"], f"meshes[{m_idx}].primitives[{p_idx}].POSITION.min")
                    if "max" in acc and acc["max"] is not None:
                        _check_finite_numbers(acc["max"], f"meshes[{m_idx}].primitives[{p_idx}].POSITION.max")
                    if bin_data is not None and acc.get("bufferView") is not None:
                        _scan_floats_finite(
                            bin_data, start, count, stride, 3, f"meshes[{m_idx}].primitives[{p_idx}].POSITION"
                        )

            indices_idx = prim.get("indices")
            mode = prim.get("mode", 4)
            if indices_idx is not None:
                idx_acc, idx_start, idx_count, idx_stride, _elem = _accessor_layout(
                    gltf,
                    indices_idx,
                    bin_len,
                    label=f"meshes[{m_idx}].primitives[{p_idx}].indices",
                    require_buffer=(bin_data is not None),
                )
                if pos_idx is not None and bin_data is not None and idx_acc.get("bufferView") is not None:
                    _scan_indices_in_range(
                        bin_data,
                        idx_start,
                        idx_count,
                        idx_stride,
                        int(idx_acc["componentType"]),
                        pos_count,
                        f"meshes[{m_idx}].primitives[{p_idx}].indices",
                    )
                prim_verts = idx_count
            else:
                prim_verts = pos_count

            if mode == 4:  # TRIANGLES
                total_tris += prim_verts // 3
            elif mode in (5, 6):  # TRIANGLE_STRIP / TRIANGLE_FAN
                total_tris += max(0, prim_verts - 2)

    if valid_pos_prims == 0:
        raise ValueError(
            "3D model contains no mesh geometry (no primitive with a non-empty POSITION attribute)."
        )
    if total_tris > max_tris:
        raise ValueError(
            f"3D model has {total_tris:,} triangles (limit {max_tris:,}; set UEFN_DUCKY_MAX_IMPORT_TRIS to override). "
            "Decimate/remesh before importing into UEFN."
        )

    # Validate embedded / external image dimensions (header-only, no full decode).
    buffer_views = gltf.get("bufferViews") or []
    for i_idx, img in enumerate(images):
        if not isinstance(img, dict):
            continue
        raw_header: bytes | memoryview | None = None
        if img.get("bufferView") is not None:
            bv_idx = img["bufferView"]
            if not isinstance(bv_idx, int) or isinstance(bv_idx, bool) or not (0 <= bv_idx < len(buffer_views)):
                raise ValueError(f"images[{i_idx}] references invalid bufferView {bv_idx!r}")
            bv = buffer_views[bv_idx]
            bv_off = int(bv.get("byteOffset") or 0)
            bv_len = int(bv.get("byteLength") or 0)
            if bv_off < 0 or bv_len < 0 or (bin_len >= 0 and bv_off + bv_len > bin_len):
                raise ValueError(f"images[{i_idx}] bufferView[{bv_idx}] exceeds BIN buffer bounds")
            if bin_data is not None:
                raw_header = bin_data[bv_off : bv_off + min(bv_len, 65536)]
        else:
            uri = str(img.get("uri") or "").strip()
            if uri.startswith("data:"):
                parts = uri.split(",", 1)
                if len(parts) == 2:
                    try:
                        # Decode only enough prefix for PNG/JPEG header probing.
                        b64_chunk = parts[1][:87384]
                        pad = (-len(b64_chunk)) % 4
                        raw_header = base64.b64decode(b64_chunk + ("=" * pad), validate=False)
                    except Exception:
                        raw_header = None
            elif uri and base_dir and not uri.lower().startswith(("http://", "https://")):
                img_path = os.path.join(base_dir, unquote(uri))
                if os.path.isfile(img_path):
                    try:
                        with open(img_path, "rb") as fh:
                            raw_header = fh.read(65536)
                    except OSError:
                        raw_header = None

        if raw_header:
            dims = _probe_image_dimensions(raw_header)
            if dims is not None:
                w, h = dims
                if w > max_tex_dim or h > max_tex_dim:
                    raise ValueError(
                        f"Embedded texture images[{i_idx}] is {w}x{h} (limit {max_tex_dim}px; "
                        "set UEFN_DUCKY_MAX_IMPORT_TEX_DIM to override). Downscale textures before importing."
                    )

    return {
        "is_3d": True,
        "format": fmt,
        "size_bytes": size_bytes,
        "triangles": total_tris,
        "nodes": len(nodes),
        "materials": len(materials),
        "skins": len(skins),
        "textures": len(images),
        "warnings": [],
    }


def _inspect_glb(source_file: str, size_bytes: int) -> dict[str, Any]:
    with open(source_file, "rb") as fh:
        data = fh.read()
    if len(data) < 20:
        raise ValueError(f"Truncated GLB file ({len(data)} bytes): {os.path.basename(source_file)}")
    if data[:4] != _GLB_MAGIC:
        raise ValueError(f"Invalid GLB header magic (expected 'glTF'): {os.path.basename(source_file)}")
    _magic, version, declared_len = struct.unpack_from("<III", data, 0)
    if version != 2:
        raise ValueError(
            f"Unsupported GLB version {version} (only glTF 2.0 is supported): {os.path.basename(source_file)}"
        )
    if declared_len < 20 or declared_len > len(data):
        raise ValueError(
            f"Truncated or corrupt GLB file (header declares {declared_len} bytes, file has {len(data)}): "
            f"{os.path.basename(source_file)}"
        )

    gltf: dict[str, Any] | None = None
    bin_view: memoryview | None = None
    mv = memoryview(data)
    at = 12
    while at < declared_len:
        if at + 8 > declared_len:
            raise ValueError(f"Truncated GLB chunk header at offset {at}: {os.path.basename(source_file)}")
        chunk_len, chunk_type = struct.unpack_from("<II", data, at)
        chunk_start = at + 8
        chunk_end = chunk_start + chunk_len
        if chunk_end > declared_len:
            raise ValueError(
                f"GLB chunk at offset {at} declares {chunk_len} bytes beyond file end ({declared_len}): "
                f"{os.path.basename(source_file)}"
            )
        if chunk_type == _GLB_CHUNK_JSON and gltf is None:
            try:
                gltf = json.loads(data[chunk_start:chunk_end].decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise ValueError(f"Corrupt GLB JSON chunk: {exc}") from exc
        elif chunk_type == _GLB_CHUNK_BIN and bin_view is None:
            bin_view = mv[chunk_start:chunk_end]
        at = chunk_end

    if gltf is None:
        raise ValueError(f"GLB file has no JSON chunk: {os.path.basename(source_file)}")

    return _validate_gltf_doc(
        gltf,
        bin_view if bin_view is not None else memoryview(b""),
        fmt="glb",
        size_bytes=size_bytes,
        base_dir=os.path.dirname(source_file),
    )


def _inspect_gltf(source_file: str, size_bytes: int, max_bytes: int) -> dict[str, Any]:
    try:
        with open(source_file, "r", encoding="utf-8") as fh:
            gltf = json.load(fh)
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ValueError(f"Invalid glTF JSON in {os.path.basename(source_file)}: {exc}") from exc
    if not isinstance(gltf, dict):
        raise ValueError(f"Malformed glTF root in {os.path.basename(source_file)}")

    asset = gltf.get("asset")
    ver = str(asset.get("version") or "").strip() if isinstance(asset, dict) else ""
    if not ver.startswith("2."):
        raise ValueError(
            f"Unsupported or missing glTF asset.version ({ver!r}); only glTF 2.x is supported."
        )

    base_dir = os.path.dirname(os.path.abspath(source_file))
    # Verify external relative buffer & image URIs exist on disk.
    for section in ("buffers", "images"):
        for idx, entry in enumerate(gltf.get(section) or []):
            if not isinstance(entry, dict):
                continue
            uri = str(entry.get("uri") or "").strip()
            if not uri or uri.startswith("data:") or uri.lower().startswith(("http://", "https://")):
                continue
            ref_path = os.path.join(base_dir, unquote(uri))
            if not os.path.isfile(ref_path):
                raise ValueError(
                    f"Missing external glTF {section[:-1]} file referenced by {section}[{idx}].uri={uri!r} "
                    f"(expected at {ref_path}). Copy sidecar files or export as a self-contained .glb."
                )

    # Load buffer 0 when local and small enough so geometry/indices/NaNs are validated too.
    bin_view: memoryview | None = None
    buffers = gltf.get("buffers") or []
    if len(buffers) == 1 and isinstance(buffers[0], dict):
        uri = str(buffers[0].get("uri") or "").strip()
        if uri.startswith("data:") and "," in uri:
            try:
                raw_bin = base64.b64decode(uri.split(",", 1)[1])
                bin_view = memoryview(raw_bin)
            except Exception:
                bin_view = None
        elif uri and not uri.lower().startswith(("http://", "https://")):
            ref_path = os.path.join(base_dir, unquote(uri))
            if os.path.isfile(ref_path) and os.path.getsize(ref_path) <= max_bytes:
                with open(ref_path, "rb") as fh:
                    bin_view = memoryview(fh.read())

    return _validate_gltf_doc(
        gltf,
        bin_view,
        fmt="gltf",
        size_bytes=size_bytes,
        base_dir=base_dir,
    )


# --------------------------------------------------------------------------- FBX / OBJ / USD validation


def _inspect_fbx(source_file: str, size_bytes: int) -> dict[str, Any]:
    with open(source_file, "rb") as fh:
        head = fh.read(8192)
    if head.startswith(_FBX_BINARY_MAGIC):
        if size_bytes < 27 or len(head) < 27:
            raise ValueError(
                f"Truncated binary FBX file ({size_bytes} bytes < 27-byte header): {os.path.basename(source_file)}"
            )
        version = struct.unpack_from("<I", head, 23)[0]
        if version < _FBX_MIN_VERSION:
            raise ValueError(
                f"Unsupported legacy binary FBX version {version} (< {_FBX_MIN_VERSION} / FBX 2011): "
                f"{os.path.basename(source_file)}. Re-export as FBX 2014+ or GLB."
            )
        return {
            "is_3d": True,
            "format": "fbx_binary",
            "fbx_version": int(version),
            "size_bytes": size_bytes,
            "triangles": 0,
            "warnings": [],
        }

    # ASCII FBX
    if b"\x00" in head:
        raise ValueError(
            f"Corrupt FBX file (contains NUL bytes but does not have a valid Kaydara FBX Binary header): "
            f"{os.path.basename(source_file)}"
        )
    if _HTML_HEAD_RE.match(head):
        raise ValueError(
            f"{os.path.basename(source_file)} contains HTML instead of FBX 3D data (likely a failed download)."
        )
    text_head = head.decode("latin-1")
    if "FBXHeaderExtension" not in text_head and "FBXVersion" not in text_head:
        raise ValueError(
            f"Invalid ASCII FBX file (missing FBXHeaderExtension / FBXVersion in header): "
            f"{os.path.basename(source_file)}"
        )
    version = 0
    m = _FBX_ASCII_VER_RE.search(text_head)
    if m:
        version = int(m.group(1))
        if version < _FBX_MIN_VERSION:
            raise ValueError(
                f"Unsupported legacy ASCII FBX version {version} (< {_FBX_MIN_VERSION}): "
                f"{os.path.basename(source_file)}. Re-export as FBX 2014+ or GLB."
            )
    return {
        "is_3d": True,
        "format": "fbx_ascii",
        "fbx_version": version,
        "size_bytes": size_bytes,
        "triangles": 0,
        "warnings": [],
    }


def _inspect_obj(source_file: str, size_bytes: int) -> dict[str, Any]:
    max_tris = _env_int("UEFN_DUCKY_MAX_IMPORT_TRIS", 500_000)
    vertices = 0
    faces = 0
    triangles = 0
    checked_head = False

    with open(source_file, "rb") as fh:
        for line_no, raw_line in enumerate(fh, start=1):
            if b"\x00" in raw_line:
                raise ValueError(
                    f"Corrupt OBJ file (contains NUL bytes on line {line_no}): {os.path.basename(source_file)}"
                )
            if not checked_head:
                checked_head = True
                if _HTML_HEAD_RE.match(raw_line):
                    raise ValueError(
                        f"{os.path.basename(source_file)} contains HTML instead of Wavefront OBJ data."
                    )
            stripped = raw_line.lstrip()
            if stripped.startswith(b"v ") or stripped.startswith(b"v\t"):
                parts = stripped.split()
                if len(parts) < 4:
                    raise ValueError(f"Malformed OBJ vertex on line {line_no}: {os.path.basename(source_file)}")
                for coord_raw in parts[1:4]:
                    try:
                        val = float(coord_raw)
                    except ValueError as exc:
                        raise ValueError(
                            f"Non-numeric OBJ vertex coordinate on line {line_no}: {coord_raw!r}"
                        ) from exc
                    if not math.isfinite(val):
                        raise ValueError(
                            f"Non-finite (NaN/Inf) OBJ vertex coordinate on line {line_no}: {os.path.basename(source_file)}"
                        )
                vertices += 1
            elif stripped.startswith(b"f ") or stripped.startswith(b"f\t"):
                parts = stripped.split()
                v_cnt = len(parts) - 1
                if v_cnt >= 3:
                    faces += 1
                    triangles += v_cnt - 2
                    if triangles > max_tris:
                        raise ValueError(
                            f"OBJ file exceeds {max_tris:,} triangles (set UEFN_DUCKY_MAX_IMPORT_TRIS to override). "
                            "Decimate before importing into UEFN."
                        )

    if vertices == 0 or faces == 0:
        raise ValueError(
            f"OBJ file has no valid geometry ({vertices} vertices, {faces} faces): {os.path.basename(source_file)}"
        )
    return {
        "is_3d": True,
        "format": "obj",
        "size_bytes": size_bytes,
        "vertices": vertices,
        "faces": faces,
        "triangles": triangles,
        "warnings": [],
    }


def _inspect_usd(source_file: str, ext: str, size_bytes: int) -> dict[str, Any]:
    with open(source_file, "rb") as fh:
        head = fh.read(64)
    if ext == ".usdz" and not head.startswith(b"PK"):
        raise ValueError(f"Invalid USDZ archive header: {os.path.basename(source_file)}")
    if ext == ".usdc" and not head.startswith(b"PXR-USDC"):
        raise ValueError(f"Invalid USDC crate header: {os.path.basename(source_file)}")
    if ext == ".usda" and b"\x00" in head:
        raise ValueError(f"Corrupt USDA text file (contains NUL bytes): {os.path.basename(source_file)}")
    return {
        "is_3d": True,
        "format": ext.lstrip("."),
        "size_bytes": size_bytes,
        "triangles": 0,
        "warnings": [],
    }


# --------------------------------------------------------------------------- public entry points


def inspect_import_file(source_file: str) -> dict[str, Any]:
    """Validate an import file before passing it to UEFN's C++ importer.

    Raises ``ValueError`` with an actionable message if the file is missing, empty,
    unsupported, corrupt, contains NaN/Inf geometry/transforms, or exceeds safety caps.
    """
    if not source_file or not os.path.isfile(source_file):
        raise ValueError(f"Source file not found: {source_file}")
    size_bytes = os.path.getsize(source_file)
    if size_bytes <= 0:
        raise ValueError(f"Source file is empty (0 bytes): {os.path.basename(source_file)}")

    ext = os.path.splitext(source_file)[1].lower()
    if ext in _REJECTED_3D_EXTS:
        raise ValueError(
            f"UEFN cannot import {ext} files directly ({os.path.basename(source_file)}). "
            "Export or convert to .glb or .fbx first."
        )
    if ext in _REJECTED_ARCHIVE_EXTS:
        raise ValueError(
            f"Cannot import archive {ext} ({os.path.basename(source_file)}) directly into UEFN. "
            "Extract the archive first and import the 3D/texture file inside."
        )
    if ext in _REJECTED_EXEC_EXTS:
        raise ValueError(
            f"Cannot import executable/binary {ext} ({os.path.basename(source_file)}) into UEFN."
        )
    if ext in _REJECTED_HTML_EXTS:
        raise ValueError(
            f"Cannot import HTML page {ext} ({os.path.basename(source_file)}) into UEFN "
            "(check whether a download link returned an error page)."
        )

    if ext not in _SUPPORTED_3D_EXTS:
        return {
            "is_3d": False,
            "ext": ext,
            "size_bytes": size_bytes,
            "warnings": [],
        }

    max_mb = _env_float("UEFN_DUCKY_MAX_IMPORT_MB", 150.0)
    max_bytes = int(max_mb * 1024 * 1024)
    if size_bytes > max_bytes:
        raise ValueError(
            f"3D model {os.path.basename(source_file)} is {size_bytes / (1024 * 1024):.1f} MB "
            f"(limit {max_mb:g} MB; set UEFN_DUCKY_MAX_IMPORT_MB to override). "
            "Optimize or decimate the model before importing into UEFN."
        )

    if ext == ".glb":
        return _inspect_glb(source_file, size_bytes)
    if ext == ".gltf":
        return _inspect_gltf(source_file, size_bytes, max_bytes)
    if ext == ".fbx":
        return _inspect_fbx(source_file, size_bytes)
    if ext == ".obj":
        return _inspect_obj(source_file, size_bytes)
    return _inspect_usd(source_file, ext, size_bytes)


def _needs_staging(source_file: str) -> bool:
    if len(source_file) > 200:
        return True
    for ch in source_file:
        if ord(ch) >= 128 or ch in _UNSAFE_PATH_CHARS:
            return True
    return False


def _copy_obj_sidecar_mtls(source_file: str, temp_dir: str) -> None:
    src_dir = os.path.dirname(source_file)
    orig_stem = os.path.splitext(os.path.basename(source_file))[0]
    copied: set[str] = set()

    default_mtl = os.path.join(src_dir, f"{orig_stem}.mtl")
    if os.path.isfile(default_mtl):
        shutil.copy2(default_mtl, os.path.join(temp_dir, os.path.basename(default_mtl)))
        copied.add(os.path.normcase(os.path.abspath(default_mtl)))

    try:
        with open(source_file, "r", encoding="utf-8", errors="ignore") as fh:
            for idx, line in enumerate(fh):
                if idx > 200:
                    break
                m = _OBJ_MTLLIB_RE.match(line)
                if not m:
                    continue
                mtl_rel = m.group(1).strip().strip('"').strip("'")
                if not mtl_rel:
                    continue
                candidate = os.path.join(src_dir, mtl_rel)
                if os.path.isfile(candidate):
                    key = os.path.normcase(os.path.abspath(candidate))
                    if key not in copied:
                        shutil.copy2(candidate, os.path.join(temp_dir, os.path.basename(candidate)))
                        copied.add(key)
    except OSError:
        pass


def stage_source_file(source_file: str, safe_name: str) -> tuple[str, str | None]:
    """Copy a single-file 3D model to a short ASCII temp path when its source path is unsafe.

    Returns ``(path_to_import, temp_dir_or_none)``. Caller must remove ``temp_dir`` in ``finally``.
    """
    ext = os.path.splitext(source_file)[1].lower()
    if ext not in _SINGLE_FILE_3D_EXTS or not _needs_staging(source_file):
        return source_file, None

    clean_name = sanitize_asset_name(safe_name, max_len=64)
    temp_dir = tempfile.mkdtemp(prefix="dky_imp_")
    staged_path = os.path.join(temp_dir, f"{clean_name}{ext}")
    try:
        shutil.copy2(source_file, staged_path)
        if ext == ".obj":
            _copy_obj_sidecar_mtls(source_file, temp_dir)
    except Exception:
        shutil.rmtree(temp_dir, ignore_errors=True)
        raise
    return staged_path, temp_dir

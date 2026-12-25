"""Modeling registry tools: static mesh LODs, collision, Nanite."""

from __future__ import annotations

import unreal

from listener.dispatch import register


def _load_static_mesh(asset_path: str) -> unreal.StaticMesh:
    from listener.asset_resolve import load_asset_resolved

    mesh, _ = load_asset_resolved(asset_path)
    if mesh is None:
        raise ValueError(f"Static mesh not found: {asset_path}")
    if not isinstance(mesh, unreal.StaticMesh):
        raise ValueError(f"Not a StaticMesh (got {type(mesh).__name__}): {asset_path}")
    return mesh


def get_static_mesh_info(asset_path: str) -> dict:
    """Get LOD and collision summary for a static mesh asset."""
    mesh = _load_static_mesh(asset_path)
    info = {"asset_path": asset_path, "name": mesh.get_name(), "path": mesh.get_path_name()}
    try:
        sub = unreal.get_editor_subsystem(unreal.StaticMeshEditorSubsystem)
        if sub is not None:
            info["lod_count"] = sub.get_lod_count(mesh)
            info["has_nanite"] = bool(mesh.get_editor_property("nanite_settings")) if hasattr(mesh, "get_editor_property") else None
    except Exception as e:
        info["subsystem_error"] = str(e)
    try:
        body_setup = mesh.get_editor_property("body_setup")
        if body_setup is not None:
            info["collision_trace_flag"] = str(body_setup.get_editor_property("collision_trace_flag"))
    except Exception:
        pass
    return info


_COLLISION_PRESETS = {
    "blockall": ("CTF_USE_DEFAULT", "BlockAll", True),
    "nocollision": ("CTF_USE_SIMPLE_AS_COMPLEX", "NoCollision", False),
    "overlapall": ("CTF_USE_DEFAULT", "OverlapAll", True),
    "simpleascomplex": ("CTF_USE_SIMPLE_AS_COMPLEX", None, True),
    "complexassimple": ("CTF_USE_COMPLEX_AS_SIMPLE", None, False),
}
_MAX_CONVEX_TRIS = 100_000


def _mesh_triangle_count(mesh: unreal.StaticMesh, sub) -> int | None:
    for fn in (
        lambda: mesh.get_num_triangles(0),
        lambda: sub.get_number_triangles(mesh, 0) if sub is not None else None,
    ):
        try:
            val = fn()
            if val is not None:
                return int(val)
        except Exception:
            continue
    return None


def set_mesh_collision(asset_path: str, collision_preset: str = "BlockAll") -> dict:
    """Set simplified collision preset on a static mesh."""
    mesh = _load_static_mesh(asset_path)
    raw = str(collision_preset or "BlockAll").strip()
    key = raw.lower()
    mapped = _COLLISION_PRESETS.get(key)
    trace_flag = None
    profile_name = None
    wants_convex = True
    if mapped is not None:
        flag_name, profile_name, wants_convex = mapped
        trace_flag = getattr(unreal.CollisionTraceFlag, flag_name, None)
    else:
        trace_flag = getattr(unreal.CollisionTraceFlag, raw, None)
        if trace_flag is None:
            valid = ["BlockAll", "NoCollision", "OverlapAll", "SimpleAsComplex", "ComplexAsSimple"]
            raise ValueError(f"Unknown collision_preset {collision_preset!r}. Use one of {valid}")
        if "complex_as_simple" in key:
            wants_convex = False

    sub = unreal.get_editor_subsystem(unreal.StaticMeshEditorSubsystem)
    if sub is None:
        raise RuntimeError("StaticMeshEditorSubsystem unavailable")

    tri_count = _mesh_triangle_count(mesh, sub)
    convex_skipped = None
    if not wants_convex:
        convex_skipped = f"preset_{raw}"
    elif tri_count is not None and tri_count == 0:
        convex_skipped = "zero_triangles"
    elif tri_count is not None and tri_count > _MAX_CONVEX_TRIS:
        convex_skipped = f"too_many_triangles ({tri_count} > {_MAX_CONVEX_TRIS})"
    else:
        try:
            sub.set_convex_decomposition_collisions(mesh, 1)
        except Exception:
            pass

    try:
        body_setup = mesh.get_editor_property("body_setup")
        if body_setup is not None:
            if trace_flag is not None:
                body_setup.set_editor_property("collision_trace_flag", trace_flag)
            if profile_name is not None:
                try:
                    default_inst = body_setup.get_editor_property("default_instance")
                    if default_inst is not None:
                        default_inst.set_editor_property("collision_profile_name", profile_name)
                except Exception:
                    pass
    except Exception as e:
        raise RuntimeError(f"Failed to set collision: {e}") from e
    unreal.EditorAssetLibrary.save_loaded_asset(mesh)
    result = {"asset_path": asset_path, "collision_preset": raw}
    if convex_skipped is not None:
        result["convex_skipped"] = convex_skipped
    if tri_count is not None:
        result["triangles"] = tri_count
    return result


register("get_static_mesh_info")(get_static_mesh_info)
register("set_mesh_collision")(set_mesh_collision)

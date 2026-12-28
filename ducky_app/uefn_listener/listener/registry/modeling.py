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


# preset (any case) -> what a hit is tested against, and the collision profile (None: kept).
_COLLISION_PRESETS = {
    "blockall": ("CTF_USE_DEFAULT", "BlockAll"),
    "overlapall": ("CTF_USE_DEFAULT", "OverlapAll"),
    "nocollision": ("CTF_USE_DEFAULT", "NoCollision"),
    "simpleascomplex": ("CTF_USE_SIMPLE_AS_COMPLEX", None),
    "complexassimple": ("CTF_USE_COMPLEX_AS_SIMPLE", None),
}


def set_mesh_collision(asset_path: str, collision_preset: str = "BlockAll") -> dict:
    """Set a static mesh's collision: BlockAll, OverlapAll, NoCollision, SimpleAsComplex or
    ComplexAsSimple. A mesh with no simple shape gets one around it when the preset needs it;
    shapes it already has are kept."""
    key = str(collision_preset or "BlockAll").strip().lower()
    if key not in _COLLISION_PRESETS:
        raise ValueError(
            f"Unknown collision_preset {collision_preset!r}. "
            "Use BlockAll, OverlapAll, NoCollision, SimpleAsComplex or ComplexAsSimple."
        )
    flag, profile = _COLLISION_PRESETS[key]
    mesh = _load_static_mesh(asset_path)
    sub = unreal.get_editor_subsystem(unreal.StaticMeshEditorSubsystem)
    if sub is None:
        raise RuntimeError("StaticMeshEditorSubsystem unavailable")
    if key == "nocollision":
        sub.remove_collisions(mesh)
    elif key != "complexassimple" and not sub.get_simple_collision_count(mesh) + sub.get_convex_collision_count(mesh):
        # A 26-sided hull is made at once, also for millions of triangles; a convex
        # decomposition would hold the editor for minutes.
        shapes = getattr(unreal, "ScriptCollisionShapeType", None) or unreal.ScriptingCollisionShapeType
        sub.add_simple_collisions(mesh, shapes.NDOP26)
    body_setup = mesh.get_editor_property("body_setup")
    if body_setup is None:
        raise RuntimeError(f"{asset_path} has no collision data to change")
    body_setup.set_editor_property("collision_trace_flag", getattr(unreal.CollisionTraceFlag, flag))
    if profile:
        body = body_setup.get_editor_property("default_instance")
        body.set_editor_property("collision_profile_name", profile)
        body_setup.set_editor_property("default_instance", body)
    unreal.EditorAssetLibrary.save_loaded_asset(mesh)
    return {
        "asset_path": asset_path,
        "collision_preset": collision_preset,
        "collision_trace_flag": str(body_setup.get_editor_property("collision_trace_flag")),
        "simple_shapes": sub.get_simple_collision_count(mesh) + sub.get_convex_collision_count(mesh),
    }


register("get_static_mesh_info")(get_static_mesh_info)
register("set_mesh_collision")(set_mesh_collision)

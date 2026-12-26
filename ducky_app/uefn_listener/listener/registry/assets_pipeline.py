"""Asset pipeline registry tools: import/export, dependencies, folders, saving."""

from __future__ import annotations

import json
import os
import shutil

import unreal

from listener.dispatch import register
from listener.import_guard import inspect_import_file, sanitize_destination, stage_source_file
from listener.project_paths import content_root, import_destination_leaf, pin_project_folder


def _asset_registry():
    return unreal.AssetRegistryHelpers.get_asset_registry()


def _package_name(asset_path: str) -> str:
    # Strip an "Object'Pkg.Object'" wrapper or ".Object" suffix to a package name.
    p = asset_path
    if "." in p and p.rsplit("/", 1)[-1].count(".") >= 1:
        p = p.split(".")[0]
    return p


def create_folder(path: str) -> dict:
    """Create a content folder under the active project (never invent /Game/...)."""
    if not (path or "").strip():
        raise ValueError(
            "path required — e.g. /MyProject/Materials/City from get_project_info().content_root "
            "(never /Game/... for new island assets)"
        )
    path = pin_project_folder(path, default_leaf="Materials")
    ok = unreal.EditorAssetLibrary.make_directory(path)
    return {"path": path, "created": bool(ok)}

def _set_opt(obj, prop: str, value) -> None:
    try:
        if hasattr(obj, prop):
            setattr(obj, prop, value)
            return
    except Exception:
        pass
    try:
        if hasattr(obj, "set_editor_property"):
            obj.set_editor_property(prop, value)
    except Exception:
        pass


def _verse_skip_active() -> bool:
    """True when UEFN skipped Verse errors on open so saving packages must be avoided."""
    try:
        from backend.tools.core.uefn_popups import verse_skip_active

        return bool(verse_skip_active())
    except Exception:
        pass
    try:
        base = os.environ.get("LOCALAPPDATA") or os.environ.get("APPDATA") or os.path.expanduser("~")
        skip_path = os.path.join(base, "UEFN-Ducky", "uefn_verse_skip.json")
        with open(skip_path, "r", encoding="utf-8") as fh:
            data = json.load(fh)
        pids = {int(p) for p in (data.get("uefn_pids") or [])}
        return not pids or os.getpid() in pids
    except Exception:
        return False


def _configure_fbx_options(meta: dict):
    fbx_cls = getattr(unreal, "FbxImportUI", None)
    if fbx_cls is None:
        return None
    try:
        opts = fbx_cls()
    except Exception:
        return None
    _set_opt(opts, "create_physics_asset", False)
    sm_data = getattr(opts, "static_mesh_import_data", None)
    if sm_data is None and hasattr(opts, "get_editor_property"):
        try:
            sm_data = opts.get_editor_property("static_mesh_import_data")
        except Exception:
            sm_data = None
    if sm_data is not None:
        _set_opt(sm_data, "combine_meshes", True)
        _set_opt(sm_data, "build_nanite", False)
        _set_opt(sm_data, "auto_generate_collision", int(meta.get("triangles") or 0) <= 100_000)
    return opts


def import_asset(source_file: str, destination_path: str, replace_existing: bool = True) -> dict:
    """Import a file (fbx/glb/png/wav/...) into a content path under the active project."""
    meta = inspect_import_file(source_file)
    destination_path = pin_project_folder(
        destination_path, default_leaf=import_destination_leaf(source_file)
    )
    destination_path, dest_name = sanitize_destination(destination_path, source_file)
    unreal.EditorAssetLibrary.make_directory(destination_path)

    if replace_existing:
        try:
            existing_path = f"{destination_path}/{dest_name}"
            if unreal.EditorAssetLibrary.does_asset_exist(existing_path):
                existing = unreal.EditorAssetLibrary.load_asset(existing_path)
                aes_cls = getattr(unreal, "AssetEditorSubsystem", None)
                if existing is not None and aes_cls is not None:
                    aes = unreal.get_editor_subsystem(aes_cls)
                    if aes is not None and hasattr(aes, "close_all_editors_for_asset"):
                        aes.close_all_editors_for_asset(existing)
        except Exception:
            pass

    staged_path, temp_dir = stage_source_file(source_file, dest_name)
    try:
        task = unreal.AssetImportTask()
        task.filename = staged_path
        task.destination_path = destination_path
        task.destination_name = dest_name
        task.replace_existing = bool(replace_existing)
        task.automated = True
        task.save = False
        if os.path.splitext(source_file)[1].lower() == ".fbx":
            fbx_opts = _configure_fbx_options(meta)
            if fbx_opts is not None:
                task.options = fbx_opts
        asset_tools = unreal.AssetToolsHelpers.get_asset_tools()
        asset_tools.import_asset_tasks([task])
        imported = [str(p) for p in (task.imported_object_paths or [])]
    finally:
        if temp_dir:
            shutil.rmtree(temp_dir, ignore_errors=True)

    saved: list[str] = []
    if imported and not _verse_skip_active():
        seen_pkgs: set[str] = set()
        for obj_path in imported:
            pkg = _package_name(obj_path)
            if not pkg or pkg in seen_pkgs:
                continue
            seen_pkgs.add(pkg)
            try:
                if unreal.EditorAssetLibrary.save_asset(pkg, only_if_is_dirty=False):
                    saved.append(pkg)
            except Exception:
                pass

    out = {
        "source_file": source_file,
        "destination_path": destination_path,
        "destination_name": dest_name,
        "imported": imported,
        "saved": saved,
        "count": len(imported),
    }
    if temp_dir is not None:
        out["staged"] = True
    return out

def export_asset(asset_path: str, output_directory: str) -> dict:
    """Export an asset to a directory on disk."""
    asset = unreal.EditorAssetLibrary.load_asset(asset_path)
    if asset is None:
        raise ValueError(f"Asset not found: {asset_path}")
    asset_tools = unreal.AssetToolsHelpers.get_asset_tools()
    asset_tools.export_assets([asset_path], output_directory)
    return {"asset_path": asset_path, "output_directory": output_directory}

def get_dependencies(asset_path: str) -> dict:
    """List package dependencies of an asset (what it references)."""
    pkg = _package_name(asset_path)
    deps = _asset_registry().get_dependencies(pkg, unreal.AssetRegistryDependencyOptions())
    names = [str(d) for d in (deps or [])]
    return {"asset_path": asset_path, "dependencies": names, "count": len(names)}


def get_referencers(asset_path: str) -> dict:
    """List packages that reference an asset (what depends on it)."""
    pkg = _package_name(asset_path)
    refs = _asset_registry().get_referencers(pkg, unreal.AssetRegistryDependencyOptions())
    names = [str(r) for r in (refs or [])]
    return {"asset_path": asset_path, "referencers": names, "count": len(names)}


def _text_list(values) -> list[str]:
    import re

    out: list[str] = []
    for value in values or []:
        try:
            text = str(value)
        except Exception:
            text = repr(value)
        text = text.strip()
        if not text:
            continue
        # UEFN validator Text often arrives as LOCGEN_FORMAT / INVTEXT blobs.
        inv = re.findall(r'INVTEXT\("((?:\\.|[^"\\])*)"\)', text)
        if inv:
            # Prefer the human sentence over the validator class name token.
            candidates = [s.encode("utf-8").decode("unicode_escape") for s in inv]
            preferred = [s for s in candidates if " " in s or "/" in s]
            text = preferred[-1] if preferred else candidates[0]
        out.append(text)
    return out


def _validation_result_name(result) -> str:
    name = getattr(result, "name", None)
    if isinstance(name, str) and name:
        return name
    return str(result)


def validate_uefn_asset(asset_path: str, usecase: str = "MANUAL") -> dict:
    """Run UEFN's registered asset validators (publish/cook blockers) on one asset.

    Prefer this over inferring blockers from ``get_dependencies`` alone — a
    ``/Script/NiagaraEditor`` dependency is supporting evidence, not proof of
    Custom HLSL or other disallowed graph content.
    """
    path = (asset_path or "").strip()
    if not path:
        raise ValueError("asset_path is required")
    if not unreal.EditorAssetLibrary.does_asset_exist(path):
        # 36 failures in 30 days, many of them a folder path answered "Asset not found".
        if unreal.EditorAssetLibrary.does_directory_exist(path):
            raise ValueError(f"{path} is a folder: validate one asset at a time. "
                             f"list_assets(directory={path!r}) lists the assets in it.")
        raise ValueError(f"Asset not found: {path}")

    sub_cls = getattr(unreal, "EditorValidatorSubsystem", None)
    if sub_cls is None:
        raise ValueError("EditorValidatorSubsystem is not exposed in this UEFN build")
    sub = unreal.get_editor_subsystem(sub_cls)
    if sub is None:
        raise ValueError("EditorValidatorSubsystem is unavailable")

    usecase_enum = getattr(unreal, "DataValidationUsecase", None)
    if usecase_enum is None:
        raise ValueError("DataValidationUsecase is not exposed in this UEFN build")
    usecase_name = (usecase or "MANUAL").strip().upper() or "MANUAL"
    usecase_value = getattr(usecase_enum, usecase_name, None)
    if usecase_value is None:
        available = sorted(
            n for n in dir(usecase_enum) if n and n[0].isupper() and not n.startswith("_")
        )
        raise ValueError(f"Unknown usecase: {usecase!r}. Use one of {available}")

    asset_data = unreal.EditorAssetLibrary.find_asset_data(path)
    if asset_data is None:
        raise ValueError(f"AssetData not found: {path}")

    result, errors, warnings = sub.is_asset_valid(asset_data, usecase_value)
    result_name = _validation_result_name(result)
    valid_enum = getattr(unreal, "DataValidationResult", None)
    valid = bool(valid_enum is not None and result == valid_enum.VALID)
    invalid = bool(valid_enum is not None and result == valid_enum.INVALID)
    error_texts = _text_list(errors)
    warning_texts = _text_list(warnings)
    return {
        "asset_path": path,
        "usecase": usecase_name,
        "result": result_name,
        "valid": valid,
        "invalid": invalid,
        "ok": valid and not error_texts,
        "errors": error_texts,
        "warnings": warning_texts,
        "error_count": len(error_texts),
        "warning_count": len(warning_texts),
        "note": (
            "Authoritative UEFN validator output. get_dependencies is supporting evidence only "
            "(/Script/NiagaraEditor alone does not prove NiagaraNodeCustomHlsl)."
        ),
    }


def _project_directory(directory: str = "", *, default_leaf: str = "") -> str:
    """Pin save/fixup directories to content_root; retarget invented ``/Game/...``."""
    d = (directory or "").strip()
    if not d or d in ("/Game", "/Game/"):
        root = (content_root() or "").rstrip("/")
        if not root:
            raise RuntimeError("No project content_root — open an island project first")
        return f"{root}/{default_leaf}".rstrip("/") if default_leaf else root
    return pin_project_folder(d, default_leaf=default_leaf or "Content")


def fixup_redirectors(directory: str = "") -> dict:
    """Resolve ObjectRedirector assets under a directory (defaults to project content_root).

    Prefer a method that exists on this UEFN Python build (`getattr`); fall back to
    the Content Browser console command. Never delete leftover redirectors.
    """
    d = _project_directory(directory)
    if not d.endswith("/"):
        d = d + "/"
    ar = _asset_registry()
    filt = unreal.ARFilter(
        package_paths=[d],
        recursive_paths=True,
        class_names=["ObjectRedirector"],
    )
    found = list(ar.get_assets(filt) or [])
    if not found:
        return {"directory": d, "found": 0, "fixed": 0, "method": "none"}
    redirectors = []
    for data in found:
        obj = unreal.AssetRegistryHelpers.get_asset(data)
        if obj is not None:
            redirectors.append(obj)

    def _try_call(owner, name: str, *args) -> bool:
        fn = getattr(owner, name, None)
        if not callable(fn):
            return False
        fn(*args)
        return True

    method = None
    last_error = None
    try:
        asset_tools = unreal.AssetToolsHelpers.get_asset_tools()
        if redirectors and _try_call(asset_tools, "fixup_redirectors", redirectors):
            method = "asset_tools"
    except Exception as exc:
        last_error = str(exc)
    if method is None:
        try:
            eas = unreal.get_editor_subsystem(unreal.EditorAssetSubsystem)
            if eas is not None:
                if _try_call(eas, "fixup_redirectors", d) or _try_call(eas, "fixup_redirectors"):
                    method = "editor_asset_subsystem"
        except Exception as exc:
            last_error = str(exc)
    if method is None:
        world = None
        try:
            world = unreal.EditorLevelLibrary.get_editor_world()
        except Exception:
            world = None
        try:
            unreal.SystemLibrary.execute_console_command(world, "FixupRedirectors")
            method = "console"
        except Exception as exc:
            last_error = str(exc)
    if method is None:
        return {
            "directory": d,
            "found": len(found),
            "fixed": 0,
            "error": last_error or "no redirector API on this UEFN Python build",
            "hint": "Content Browser: right-click the folder → Fix Up Redirectors in Folder. Never delete leftover redirectors.",
        }
    return {
        "directory": d,
        "found": len(found),
        "fixed": len(found),
        "method": method,
    }


def save_directory(directory: str = "", only_if_dirty: bool = True) -> dict:
    """Save all assets under a content directory (defaults to project content_root)."""
    d = _project_directory(directory)
    ok = unreal.EditorAssetLibrary.save_directory(d, only_if_is_dirty=bool(only_if_dirty), recursive=True)
    return {"directory": d, "saved": bool(ok)}


register("create_folder")(create_folder)
register("import_asset")(import_asset)
register("export_asset")(export_asset)
register("get_dependencies")(get_dependencies)
register("get_referencers")(get_referencers)
register("validate_uefn_asset")(validate_uefn_asset)
register("fixup_redirectors")(fixup_redirectors)
register("save_directory")(save_directory)

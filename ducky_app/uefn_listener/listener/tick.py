"""Slate post-tick: drain main-thread jobs and MCP command queue."""

import queue
import time
import traceback

import unreal

from listener import ducky_capture, lookup
from listener.config import (
    COMMAND_TIMINGS_RING,
    PROJECT_CACHE_REFRESH_SEC,
    STALE_CLEANUP_SEC,
    STUCK_INFLIGHT_SEC,
    heavy_tick_limit,
    should_stop_tick_drain,
    tick_batch_limit,
    tick_budget_ms,
)
from listener.registry import scene_graph


# One editor transaction per call — batching several per frame freezes the Details panel.
# Any command that mutates the editor or does heavy reflection belongs here.
# Mutable so Store plugin listener modules can call ``register_heavy(name)``.
_HEAVY_COMMANDS: set[str] = set(
    {
        # Verse
        "get_verse_editables",
        "list_verse_property_hashes",
        "wire_verse_device_ref",
        "wire_verse_device_array",
        "wire_verse_prop_assets",
        "set_verse_editable",
        "wire_player_spawners",
        "patch_verse_array_entry",
        "resize_verse_array_field",
        "set_verse_texture_icon",
        "set_currency_config_entries",
        # Actors / level
        "spawn_actor",
        "delete_actors",
        "duplicate_actor",
        "set_actor_transform",
        "set_actor_properties",
        "set_actor_label",
        "set_actor_folder",
        "set_actor_tags",
        "attach_actor",
        "snap_actor_to_ground",
        "snap_actor_to_grid",
        "align_actors",
        "distribute_actors",
        "save_current_level",
        "save_all_dirty",
        "revision_check_in",
        "revision_sync",
        # Heavy reads — registry / full level scans (never share a tick with other work)
        "search_assets",
        "list_assets",
        "get_all_actors",
        # Creative
        "set_device_settings",
        "set_creative_device_fields",
        # Materials / Niagara / data / assets
        "create_material",
        "create_material_instance",
        "duplicate_material",
        "connect_material_nodes",
        "disconnect_material_nodes",
        "connect_material_output",
        "set_material_instance_scalar",
        "set_material_instance_vector",
        "set_material_instance_texture",
        "recompile_material",
        "assign_material_to_mesh",
        "add_material_expression",
        "delete_material_expression",
        "clear_material_expressions",
        "set_material_expression_property",
        "set_material_flags",
        "layout_material_expressions",
        "create_niagara_system",
        "create_niagara_mesh",
        "add_niagara_emitter",
        "add_niagara_module",
        "add_niagara_renderer",
        "set_niagara_module_parameter",
        "finalize_niagara_system",
        "set_niagara_component_parameter",
        "control_niagara_actor",
        "create_widget_blueprint",
        "add_widget_to_tree",
        "remove_widget_from_tree",
        "set_widget_property",
        "add_widget_binding",
        "remove_widget_binding",
        "get_widget_blueprint_info",
        "build_widget_tree",
        "set_widget_slot",
        "set_named_slot_content",
        "create_widget_animation",
        "bind_widget_animation",
        "add_animation_keys",
        "add_verse_field",
        "bind_verse_field",
        "bind_widget_event",
        "fill_data_table_from_json",
        "fill_data_table_from_csv",
        "create_data_table",
        "rename_asset",
        "delete_asset",
        "delete_project_folder",
        "delete_directory",
        "duplicate_asset",
        "save_asset",
        "import_asset",
        "export_asset",
        "fixup_redirectors",
        "save_directory",
        "create_folder",
        # Animation / PCG / editor
        "create_ik_rig_asset",
        "create_ik_retargeter_asset",
        "set_retarget_root",
        "add_retarget_chains",
        "remove_retarget_chains",
        "auto_map_retarget_chains",
        "retarget_animation",
        "retarget_animation_pipeline",
        "add_skeleton_socket",
        "remove_skeleton_socket",
        "pcg_generate",
        "terrain_generate",
        "terrain_remove_generated",
        "foliage_scatter",
        "foliage_clear_generated",
        "landscape_sculpt",
        "area_create",
        "blockout_layout",
        "list_scene_component_classes",
        "exec_console_command",
        "take_high_res_screenshot",
        "play_in_editor",
        "move_player_pawn",
        "stop_pie",
        "set_object_property",
        "set_viewport_camera",
        "execute_python",
        "reload_listener",
        # Walks the level; bracketing an opaque command runs it twice.
        "actor_state_snapshot",
        # Internal: the change journal's undo of a creation.
        "ducky_revert_creation",
    }
)


def register_heavy(name: str) -> None:
    """Opt a command into the heavy-command throttle (for plugin-shipped handlers)."""
    cmd = (name or "").strip()
    if cmd:
        _HEAVY_COMMANDS.add(cmd)


from listener import memory_ledger, render_trim
from listener.dispatch import dispatch
from listener.logutil import log_msg
from listener.save_coalesce import flush_pending_save
from listener.state import accept_lock, command_queue, main_queue, metrics, response_events, responses, responses_lock
from listener.traffic import TRAFFIC


def _clear_in_flight() -> None:
    with accept_lock:
        unreal._mcp_in_flight = False
        unreal._mcp_in_flight_since = 0.0
        unreal._mcp_dispatching = False
        unreal._mcp_current_command = ""


def _note_nested_tick(now: float) -> None:
    """This tick runs while a command is still inside dispatch(): the editor ticks Slate from
    a nested loop, so that command opened a window that waits for an answer. Nov 13 2026:
    create_physics_asset_for_mesh sat 7 minutes behind a "Message" [OK] box while health
    said only "busy" and named the command before it."""
    if not float(getattr(unreal, "_mcp_nested_since", 0.0) or 0.0):
        unreal._mcp_nested_since = now
    unreal._mcp_nested_last = now


def _refresh_project_cache() -> None:
    """Stamp project identity for GET health — runs on the game thread only."""
    now = time.time()
    cache = getattr(unreal, "_mcp_project_cache", None) or {}
    age = now - float(cache.get("at", 0.0) or 0.0)
    # Full refresh every PROJECT_CACHE_REFRESH_SEC; if still empty, retry sooner (5s).
    ttl = PROJECT_CACHE_REFRESH_SEC if cache.get("project_name") else 5.0
    if age < ttl:
        return
    from listener.project_paths import island_directory, mount_from_world

    # project_name is the island's content mount (its root plugin name — a GUID for
    # some islands), empty for a non-island world (hub, unsaved level). island_dir is
    # the island's folder on disk, so the panel can match by path when the mount is
    # not the folder name. project_dir stays what it always was: the engine's own
    # FortniteGame project, kept for old clients.
    project_name = mount_from_world()
    content_root = f"/{project_name}/" if project_name else ""
    project_dir = ""
    try:
        project_dir = str(unreal.Paths.project_dir())
    except Exception:
        pass
    island_dir = island_directory()
    unreal._mcp_project_cache = {
        "at": now,
        "project_name": project_name,
        "project_dir": project_dir,
        "content_root": content_root,
        "island_dir": island_dir,
    }


def _self_heal_stuck_inflight() -> None:
    """Clear orphaned in_flight after HTTP client timeout (command finished or never ran).

    Never clears while ``_mcp_dispatching`` is true — that means the editor is still
    inside dispatch() and clearing would let another heavy command pile on.
    """
    with accept_lock:
        if not unreal._mcp_in_flight:
            return
        if getattr(unreal, "_mcp_dispatching", False):
            return
        if command_queue.qsize() > 0:
            return
        since = float(getattr(unreal, "_mcp_in_flight_since", 0.0) or 0.0)
        if since <= 0.0:
            return
        age = time.time() - since
        if age < STUCK_INFLIGHT_SEC:
            return
        unreal._mcp_in_flight = False
        unreal._mcp_in_flight_since = 0.0
    log_msg(f"Self-heal: cleared stuck in_flight after {age:.0f}s (no dispatch, empty queue)", "warning")
    metrics["last_error"] = f"self_heal_cleared_inflight_after_{int(age)}s"


def _read_mem() -> int:
    try:
        return int(memory_ledger.read_bytes() or 0)
    except Exception:
        return 0


def tick_handler(delta_time: float) -> None:
    """Every editor frame. Timed into listener.traffic (handler ms and the frame gap)."""
    started = time.time()
    t0 = time.perf_counter()
    try:
        _tick(delta_time)
    finally:
        TRAFFIC.record_tick(started, (time.perf_counter() - t0) * 1000.0)


def _tick(delta_time: float) -> None:
    # Heartbeat for zero-cost GET health (status polls must never POST ping).
    unreal._mcp_last_tick_at = time.time()
    if getattr(unreal, "_mcp_dispatching", False):
        # Slate ticks re-entrantly while a command (e.g. import_asset_tasks slow task
        # progress bar or modal dialog) is still on the C++ call stack. Never invalidate
        # caches, drain queues, flush saves, or trim render targets re-entrantly.
        _note_nested_tick(unreal._mcp_last_tick_at)
        return
    lookup.invalidate()
    scene_graph.invalidate()
    _self_heal_stuck_inflight()
    _refresh_project_cache()

    while not main_queue.empty():
        try:
            fn = main_queue.get_nowait()
            fn()
        except queue.Empty:
            break
        except Exception as e:
            log_msg(f"Main-thread task error: {e}", "error")

    processed = 0
    heavy_processed = 0
    trim_baseline = 0
    batch_limit = tick_batch_limit()
    heavy_limit = heavy_tick_limit()
    budget_ms = float(tick_budget_ms())
    tick_t0 = time.perf_counter()
    while not command_queue.empty():
        elapsed_ms = (time.perf_counter() - tick_t0) * 1000.0
        if should_stop_tick_drain(
            processed=processed,
            batch_limit=batch_limit,
            elapsed_ms=elapsed_ms,
            budget_ms=budget_ms,
        ):
            break
        try:
            req_id, command, params = command_queue.get_nowait()
        except queue.Empty:
            break

        if command in _HEAVY_COMMANDS and heavy_processed >= heavy_limit:
            command_queue.put((req_id, command, params))
            break

        t0 = time.time()
        mem_before = _read_mem()
        cap = None
        unreal._mcp_current_command = command
        unreal._mcp_nested_since = 0.0
        unreal._mcp_dispatching = True
        try:
            # Read the state this command is about to overwrite, so the host can
            # show what changed and offer a revert. Never raises, never blocks.
            cap = ducky_capture.before(command, params)
            result = dispatch(command, params)
            response = {"success": True, "result": result}
            sidecar = ducky_capture.after(command, params, result, cap, ok=True)
            if sidecar:
                # Additive sibling of result: every existing reader looks only at
                # success/error/traceback/result, so old hosts ignore it.
                response["_ducky"] = sidecar
        except Exception as e:
            log_msg(f"Command '{command}' failed: {e}", "error")
            response = {"success": False, "error": str(e), "traceback": traceback.format_exc()}
            sidecar = ducky_capture.after(command, params, None, cap, ok=False)
            if sidecar:
                response["_ducky"] = sidecar
            metrics["total_errors"] += 1
            metrics["last_error"] = str(e)
        finally:
            unreal._mcp_dispatching = False
            unreal._mcp_nested_since = 0.0

        try:
            memory_ledger.record(metrics, command, mem_before, _read_mem())
        except Exception:
            pass
        elapsed_ms = (time.time() - t0) * 1000
        response["ms"] = round(elapsed_ms, 2)  # the host subtracts it from its own wait: the queue time
        metrics["total_requests"] += 1
        metrics["last_request_at"] = time.time()
        metrics["last_command"] = command
        metrics["response_times_ms"].append(elapsed_ms)
        if len(metrics["response_times_ms"]) > 100:
            metrics["response_times_ms"].pop(0)
        timings = metrics.setdefault("command_timings", [])
        timings.append({"name": command, "ms": round(elapsed_ms, 2), "ts": time.time()})
        if len(timings) > COMMAND_TIMINGS_RING:
            del timings[: len(timings) - COMMAND_TIMINGS_RING]

        ev = None
        with responses_lock:
            responses[req_id] = response
            ev = response_events.pop(req_id, None)
        if ev is not None:
            ev.set()
        # Own the clear under accept_lock so a POST cannot race between clear and accept.
        _clear_in_flight()
        if command in _HEAVY_COMMANDS:
            heavy_processed += 1
            if mem_before > 0 and (not trim_baseline or mem_before < trim_baseline):
                trim_baseline = mem_before
        processed += 1

    flush_pending_save()
    if heavy_processed:
        # Heavy commands render off-screen (captures, thumbnails, material
        # previews); a non-realtime viewport would otherwise never let the
        # render-target pool release what they allocated.
        render_trim.request_trim(baseline=trim_baseline or None)
    render_trim.tick()
    try:
        memory_ledger.settle(metrics)
    except Exception:
        pass

    now = time.time()
    with responses_lock:
        stale = [k for k in responses if float(k.split("_")[2]) / 1e9 < now - STALE_CLEANUP_SEC]
        for k in stale:
            del responses[k]

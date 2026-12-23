"""The panel methods of the Store, plugin data, scopes, spaces, team copies and live editing
that need the plugin host's own state (loaded plugins, scope claims, the spaces provider, the
sync scheduler, live groups). The Rust backend sends them here as the sidecar's
``panel_method`` op: ``{"method", "args"}``, ``args`` by the parameter names below.

They are the app's ``PanelApiStoreMixin`` methods as they were, minus ``self``: a push to
the windows is :func:`emit` (the sidecar sends it as an event line).
"""

from __future__ import annotations

import functools
import threading
from typing import Any, Callable

from frontend.ui_web.reply_etag import encode_reply as _encode_reply
from frontend.ui_web.reply_etag import reply_etag


def _no_push(_event: dict[str, Any]) -> None:
    pass


# The sidecar sets this to its event line at start; tests read what was pushed.
emit: Callable[[dict[str, Any]], None] = _no_push


def _push(event: dict[str, Any]) -> None:
    emit(event)


def _scope_synced(result: dict[str, Any]) -> None:
    from backend.uefn_plugins.sync_scheduler import synced_event

    _push(synced_event(result))


# --- the Store: install, update, remove, enable

def duckyos_store_download(slug: str, version: str = "", is_update: bool = False) -> dict[str, Any]:
    from frontend.duckyos_account import DuckyOSAccountError, store_download_and_install

    try:
        result = store_download_and_install(
            str(slug or ""),
            version=str(version or "").strip() or None,
            replace=True,
            is_update=bool(is_update),
            replace_old=True,  # the person clicked Install/Update
        )
        if result.get("ok") and result.get("kind") == "plugin":
            _push({"type": "uefn_plugins_changed"})
        return result
    except DuckyOSAccountError as exc:
        return {"ok": False, "error": exc.message, "code": exc.code}
    except Exception as exc:
        return {"ok": False, "error": str(exc), "code": "error"}


def update_installed_plugins() -> dict[str, Any]:
    """Newer Store versions of the installed plugins and skills, nobody clicking Update:
    ``{ok, updated, errors}``. The backend asks for it at start and every six hours
    (``plugins/updates.rs``)."""
    from frontend.duckyos_account import auto_apply_store_updates

    result = auto_apply_store_updates(force=True)
    if result.get("updated"):
        _push({"type": "uefn_plugins_changed"})
    return result


EMPTY_CONTRIBUTIONS: dict[str, Any] = {
    "settings_tabs": [],
    "settings_sections": [],
    "dock_panels": [],
    "editor_kinds": [],
    "header_buttons": [],
    "header_menus": [],
    "ui_panels": [],
    "chat_references": [],
    "sounds": [],
    "hooks": [],
    "automations_nodes": [],
    "automations_triggers": [],
    "agent_tools": {},
    "enabled_ids": [],
}


def get_uefn_plugin_contributions() -> dict[str, Any]:
    try:
        from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded_async, plugins_ready, plugins_ui_ready
        from backend.uefn_plugins.plugin_host.ui_registry import get_contributions, get_ui_contributions

        # Never wait here. UI contributions (plugin.json) land before the slow register().
        if plugins_ready():
            return {"ok": True, **get_contributions()}
        ensure_plugins_loaded_async(on_done=lambda: _push({"type": "uefn_plugins_changed"}))
        if plugins_ui_ready():
            return {"ok": True, **get_ui_contributions()}
        return {"ok": False, "error": "plugins_loading", **EMPTY_CONTRIBUTIONS}
    except Exception as exc:
        return {"ok": False, "error": str(exc), **EMPTY_CONTRIBUTIONS}


def set_uefn_plugin_enabled(plugin_id: str, enabled: bool, trust_local: bool = False) -> dict[str, Any]:
    try:
        from backend.uefn_plugins.store import set_uefn_plugin_enabled as set_enabled

        result = set_enabled(str(plugin_id or ""), bool(enabled), trust_local=bool(trust_local))
        if result.get("ok") and enabled:
            try:  # it joins the copy the app is on (scopes.active_scope)
                from backend.uefn_plugins.scopes import active_scope

                active_scope(str(plugin_id or ""))
            except Exception:  # noqa: BLE001 — its first data call does it too
                pass
        _push({"type": "uefn_plugins_changed"})
        return result
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


def get_uefn_plugin_secret_labels(plugin_id: str) -> dict[str, Any]:
    try:
        from backend.uefn_plugins.store import get_uefn_plugin_secret_labels as labels

        return labels(str(plugin_id or ""))
    except Exception as exc:
        return {"ok": False, "error": str(exc), "labels": [], "secret_keys": []}


def set_uefn_plugin_secret(plugin_id: str, key: str, value: str) -> dict[str, Any]:
    """Store an encrypted secret declared in the plugin's ``secret_keys`` (never another key)."""
    from backend.agent.secrets import set_key
    from backend.uefn_plugins.store import load_plugin_manifest, normalize_plugin_id

    try:
        pid = normalize_plugin_id(str(plugin_id or ""))
    except ValueError as exc:
        return {"ok": False, "error": str(exc)}
    manifest = load_plugin_manifest(pid)
    if manifest is None:
        return {"ok": False, "error": f"UEFN plugin not found: {pid}"}
    raw = manifest.get("secret_keys") if isinstance(manifest.get("secret_keys"), list) else []
    allowed = {str(k).strip() for k in raw if str(k).strip()}
    k = str(key or "").strip()
    if k not in allowed:
        return {"ok": False, "error": f"Key {k!r} is not declared in {pid} secret_keys"}
    if k.lower() in {"duckyos_account"}:  # the DuckyOS device key is never a plugin's
        return {"ok": False, "error": f"Key {k!r} is a reserved app credential and cannot be set by a plugin"}
    try:
        set_key(k, str(value or ""))
    except Exception as exc:  # noqa: BLE001 — the panel answers with it
        return {"ok": False, "error": f"Could not save key: {exc}"}
    _push({"type": "uefn_plugins_changed"})
    return {"ok": True, "plugin_id": pid, "key": k, "set": bool(str(value or "").strip())}


def set_uefn_plugin_allowed_models(plugin_id: str, models: list | None = None) -> dict[str, Any]:
    """Save the person's Allowed models list for a plugin's sensitive tools."""
    from backend.uefn_plugins.model_gate import set_allowed_models
    from backend.uefn_plugins.store import normalize_plugin_id

    try:
        pid = normalize_plugin_id(str(plugin_id or ""))
        saved = set_allowed_models(pid, list(models or []))
    except (ValueError, OSError) as exc:
        return {"ok": False, "error": str(exc)}
    _push({"type": "uefn_plugins_changed"})
    return {"ok": True, "plugin_id": pid, "models": saved}


def test_uefn_plugin_secret(plugin_id: str, key: str, value: str = "") -> dict[str, Any]:
    """Settings → Test: the plugin's secret test against its vendor API."""
    from backend.uefn_plugins.plugin_host.services import run_secret_test

    return run_secret_test(str(plugin_id or ""), str(key or ""), str(value or ""))


def media_makers(kind: str = "") -> dict[str, Any]:
    """Settings → Default models: this host's ``{id, label, ready}`` makers of ``kind``."""
    from backend.uefn_plugins.plugin_host.services import media_makers as rows

    return {"rows": rows(str(kind or ""))}


def update_agent_plugin(agent: str) -> dict[str, Any]:
    """The permissions pop-up's Update (Rust ``panel_methods::update_agent_plugin``): the
    Store's newest copy of the plugin that adds ``agent``; a refusal is ``{ok: False, error}``."""
    from backend.tools.panel.permission_prompt import update_agent_plugin as update

    try:
        out = update(str(agent or ""))
    except ValueError as exc:
        return {"ok": False, "error": str(exc)}
    _push({"type": "uefn_plugins_changed"})
    return out


def coding_agent_permission_info(agent_id: str) -> dict[str, Any]:
    """What the permissions pop-up needs of a plugin agent this host registered (Rust
    ``panel_chats::permissions``): ``{label, modes, plugin, agents_that_ask}``; ``{}`` here
    when another host has it.
    ponytail: an agent no host registers answers ``{}`` everywhere, so Rust refuses where
    Python showed "edits without asking"; ask the shared host for a fallback if that matters."""
    from backend.agent.coding_agents.base import coding_agent_label
    from backend.tools.panel import permission_prompt as prompt

    aid = str(agent_id or "").strip().lower().replace("-", "_")
    if not prompt._agent_registration(aid):
        return {}
    return {"label": coding_agent_label(aid), "modes": list(prompt._agent_modes(aid)),
            "plugin": prompt._agent_plugin(aid), "agents_that_ask": prompt._agents_that_ask()}


def uninstall_uefn_plugin(plugin_id: str, erase_data: bool = False) -> dict[str, Any]:
    try:
        from backend.uefn_plugins.store import uninstall_uefn_plugin as uninstall

        result = uninstall(str(plugin_id or ""), erase_data=bool(erase_data))
        _push({"type": "uefn_plugins_changed"})
        return result
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


def install_uefn_plugin_bytes(b64: str, source: str = "local") -> dict[str, Any]:
    """Sideload a plugin zip (base64). Never contains secrets. ``source`` is ignored: a caller
    that claimed "store" or "bundled" skipped the signature and the person's enable step, so a
    sideload is always local (a Store install has its own signed path)."""
    import base64

    del source
    try:
        from backend.uefn_plugins.store import import_plugin_from_bytes

        raw = base64.b64decode(str(b64 or ""))
        result = import_plugin_from_bytes(raw, source="local", replace=True)
        if result.get("ok"):
            _push({"type": "uefn_plugins_changed"})
        return result
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


def reload_uefn_plugin(plugin_id: str) -> dict[str, Any]:
    """The agents' tool server installed a new copy of a plugin: load it here too."""
    from backend.uefn_plugins.plugin_host.lifecycle import reload_single_plugin

    try:
        reload_single_plugin(str(plugin_id or ""))
    except Exception as exc:
        return {"ok": False, "error": str(exc)}
    return {"ok": True}


# --- a plugin's cache, prefs and data service

def plugin_cache_get(plugin_id: str, key: str) -> dict[str, Any]:
    from frontend.ui_web.plugin_host_api import cache_get

    try:
        return {"ok": True, "data": cache_get(str(plugin_id or ""), str(key or ""))}
    except Exception as exc:
        return {"ok": False, "error": str(exc), "data": {}}


def plugin_cache_set(plugin_id: str, key: str, data: dict | None = None) -> dict[str, Any]:
    from frontend.ui_web.plugin_host_api import cache_set

    try:
        cache_set(str(plugin_id or ""), str(key or ""), dict(data or {}))
        return {"ok": True}
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


def plugin_cache_clear(plugin_id: str, key: str = "") -> dict[str, Any]:
    from frontend.ui_web.plugin_host_api import cache_clear

    try:
        return cache_clear(str(plugin_id or ""), str(key or ""))
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


def plugin_prefs_get_all() -> dict[str, Any]:
    from frontend.ui_web.plugin_host_api import prefs_all_get

    try:
        return {"ok": True, "prefs": prefs_all_get()}
    except Exception as exc:
        return {"ok": False, "error": str(exc), "prefs": {}}


def plugin_prefs_set(plugin_id: str, prefs: dict | None = None) -> dict[str, Any]:
    from frontend.ui_web.plugin_host_api import prefs_plugin_set

    try:
        return prefs_plugin_set(str(plugin_id or ""), dict(prefs or {}))
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


def plugin_cache_where(plugin_id: str = "", every: bool = False) -> dict[str, Any]:
    """Where a plugin's cache + prefs rows are (``plugin_host_api._where``), for the Rust
    backend that reads and seals them (``plugins/host_cache.rs``): the account, the scope,
    and ``closed`` when access to that space was lost. ``every``: the Local scope, and in
    ``moved`` each plugin whose prefs come from another one (``_scoped_prefs``).
    ``db: False`` on the files rollback: the caller sends the call here instead."""
    from frontend.ui_web import plugin_host_api as host

    try:
        if not host._use_db():
            return {"ok": True, "db": False}
        if every:
            from backend.store.repos import plugin_data as data
            from backend.uefn_plugins.scopes import sandboxed_plugins

            mine = host._mine()
            moved: dict[str, Any] = {}
            for pid in set(data.links(mine["account"])) | sandboxed_plugins():
                where, closed = host._where(pid)
                if where["scope"] != mine["scope"]:
                    moved[pid] = {"scope": where["scope"], "closed": closed}
            return {"ok": True, "db": True, **mine, "closed": False, "moved": moved}
        where, closed = host._where(host._safe_plugin_id(str(plugin_id or "")))
        return {"ok": True, "db": True, **where, "closed": closed}
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


def rtc_reply(request_id: str, result: Any = None) -> bool:
    """The window answered a live-editing request (Rust ``live/rtc.rs`` sends it here)."""
    from backend.uefn_plugins import rtc

    return rtc.bridge().reply(str(request_id or ""), result)


def rtc_event(peer: str, kind: str, payload: Any = None) -> None:
    """News from one of the window's peer connections (``message`` / ``state``)."""
    from backend.uefn_plugins import rtc

    rtc.bridge().event(str(peer or ""), str(kind or ""), payload)


def auto_storage_after_nested_tool(server_id: str, tool: str, result: Any = None, since: float = 0.0) -> dict[str, Any]:
    """A nested MCP server's tool answered: keep the files it made (``auto_storage``), for the
    Rust nested-MCP client. Copies in the background; answers at once."""
    from backend.uefn_plugins.plugin_host.auto_storage import after_nested_tool

    def _run() -> dict[str, Any]:
        after_nested_tool(str(server_id or ""), str(tool or ""), result, float(since or 0.0))
        return {"ok": True}

    return _caught(_run)


def plugin_tts_work(plugin_id: str, text: str = "", voice_id: str = "") -> dict[str, Any]:
    """One TTS job's work (the plugin's synthesizer); the job itself is Rust's (``host_llm.rs``)."""
    from backend.uefn_plugins.plugin_host.llm import tts_work

    return _caught(tts_work, plugin_id, text, voice_id)


def plugin_tts_voices_work(plugin_id: str) -> dict[str, Any]:
    from backend.uefn_plugins.plugin_host.llm import tts_voices_work

    return _caught(tts_voices_work, plugin_id)


def plugin_translate_batch_work(language: str, strings: Any = None, model: str = "") -> dict[str, Any]:
    from backend.uefn_plugins.plugin_host.llm import translate_batch_work

    return _caught(translate_batch_work, language, strings, model)


def plugin_data(plugin_id: str, op: str, params: dict | None = None) -> dict[str, Any]:
    from backend.uefn_plugins.scopes import LockedOut, ReadOnlyScope, panel_call

    try:
        return panel_call(str(plugin_id or ""), str(op or ""), dict(params or {}))
    except LockedOut as exc:
        return {"ok": False, "error": str(exc), "code": "locked", "lock": dict(exc.lock)}
    except ReadOnlyScope as exc:
        return {"ok": False, "error": str(exc), "code": "read_only"}
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


# --- live editing on a team copy (backend.uefn_plugins.live)

def plugin_live_join(plugin_id: str, room: str = "") -> dict[str, Any]:
    from backend.uefn_plugins import live

    pid, room = str(plugin_id or ""), str(room or "")
    out = live.join(pid, room)
    team = live.team_of(pid)
    if out.get("ok") and team is not None and (not room or room.startswith(live.HOST_PREFIX)):
        live.remember_team(*team, room or live.START)
    return out


def plugin_live_leave(plugin_id: str) -> dict[str, Any]:
    from backend.uefn_plugins import live

    return live.leave_live(str(plugin_id or ""))


def live_overview() -> dict[str, Any]:
    from backend.uefn_plugins import live

    try:
        return live.overview()
    except Exception as exc:
        return {"ok": False, "on": False, "teams": [], "error": str(exc)}


def live_team_join(account: str = "", space: str = "", room: str = "") -> dict[str, Any]:
    from backend.uefn_plugins import live

    account, space, room = str(account or ""), str(space or ""), str(room or "")
    out = live.join_team(account, space, room)
    if out.get("ok"):
        live.remember_team(account, space, room or live.START)
    return out


def live_team_invite(account: str = "", space: str = "", device: str = "") -> dict[str, Any]:
    from backend.uefn_plugins import live

    try:
        return live.invite(str(account or ""), str(space or ""), str(device or ""))
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


def live_team_leave(account: str = "", space: str = "") -> dict[str, Any]:
    from backend.uefn_plugins import live

    return live.leave_team(str(account or ""), str(space or ""))


def plugin_live_send(plugin_id: str, topic: str, data: object = None, to: str = "", fast: bool = False) -> dict[str, Any]:
    from backend.uefn_plugins import live

    return live.send(str(plugin_id or ""), str(topic or ""), data, to=str(to or ""), fast=bool(fast))


def plugin_live_hold(plugin_id: str, anchor: str, on: bool = True, t: float = 0.0, view: str = "") -> dict[str, Any]:
    from backend.uefn_plugins import live

    return live.hold(str(plugin_id or ""), str(anchor or ""), bool(on), t, str(view or ""))


def plugin_live_holds(plugin_id: str) -> dict[str, Any]:
    from backend.uefn_plugins import live

    return {"ok": True, "holds": live.holds_now(str(plugin_id or ""))}


def plugin_live_set_my_state(plugin_id: str, state: object = None) -> dict[str, Any]:
    from backend.uefn_plugins import live

    return live.set_my_state(str(plugin_id or ""), state)


def plugin_live_share(plugin_id: str, key: str, value: object = None) -> dict[str, Any]:
    from backend.uefn_plugins import live

    return live.share(str(plugin_id or ""), str(key or ""), value)


def plugin_live_shared(plugin_id: str) -> dict[str, Any]:
    from backend.uefn_plugins import live

    return {"ok": True, "values": live.shared(str(plugin_id or ""))}


def plugin_live_member_states(plugin_id: str) -> dict[str, Any]:
    from backend.uefn_plugins import live

    return {"ok": True, "states": live.member_states(str(plugin_id or ""))}


def plugin_live_status(plugin_id: str) -> dict[str, Any]:
    from backend.uefn_plugins import live

    return live.status(str(plugin_id or ""))


# --- scopes and spaces: the scope bar, the Team modal, the drawer

# How long a scope switch waits for the round that sends the old space's queued changes.
SWITCH_SEND_TIMEOUT_S = 30.0

# Retry and Drop my change wait while a space's data is reset on the server.
RESET_FIRST = "This space's data was reset on the server. Choose Upload my copy or Clear my copy first."


def _folder_offer(plugin: str, space: str) -> bool:
    try:
        from backend.uefn_plugins import team_folders

        return any(o["space"] == space for o in team_folders.offers(plugin))
    except Exception:  # noqa: BLE001 — no offer then
        return False


def _send_before_leaving(plugin: str, leaving: dict[str, Any], target: str) -> int | None:
    """A switch away from a shared space sends that copy's queued changes first, up to
    :data:`SWITCH_SEND_TIMEOUT_S`. Returns how many are still queued there; None when there
    was nothing to send or nothing could send it."""
    from backend.store.repos import plugin_data as repo
    from backend.uefn_plugins.spaces import has_provider
    from backend.uefn_plugins.sync_scheduler import SLOW_STATES, run_round

    account, space = leaving["account"], leaving["id"]
    if leaving["kind"] != "shared" or space == target or leaving["state"] in SLOW_STATES or not has_provider():
        return None
    if not repo.count_dirty(account, space, plugin):
        return None
    worker = threading.Thread(target=run_round, args=(account, space), kwargs={"force": True},
                              name="plugin-scope-send", daemon=True)
    worker.start()
    worker.join(SWITCH_SEND_TIMEOUT_S)
    return repo.count_dirty(account, space, plugin)


def _shared_scope_of(plugin: str) -> dict[str, Any]:
    from backend.store.repos import plugin_data as repo
    from backend.uefn_plugins.scopes import active_scope

    scope = active_scope(plugin)
    if scope["kind"] != "shared":
        raise ValueError("This plugin's data isn't shared.")
    if repo.sync_get(scope["account"], scope["id"])["state"] == "reset":
        raise ValueError(RESET_FIRST)
    return scope


def _retry_held(plugin: str, key: str) -> dict[str, Any]:
    """Refused and blocked changes go back in the queue: all of them, blocked folder units
    too; or only ``key``'s, with the rows blocked in the same write group, or the blocked
    folder unit ``key`` names (``<folder>/<unit>``)."""
    from backend.store.repos import folder_files
    from backend.store.repos import plugin_data as repo
    from backend.store.repos import space_vcs

    scope = _shared_scope_of(plugin)
    account, space = scope["account"], scope["id"]

    def group_of(row: dict[str, Any]) -> str:
        r = space_vcs.row(None, account, space, plugin, row["kind"], row["key"])
        return str(r["group_id"] or "") if r and row["sync_state"] == "blocked" else ""

    held = [row for row in repo.state_items(account, space, plugin, limit=10_000)
            if row["sync_state"] in ("refused", "blocked")]
    groups = {group_of(row) for row in held if row["key"] == key} - {""} if key else set()
    retried = 0
    for row in held:
        if not key or row["key"] == key or (groups and group_of(row) in groups):
            retried += repo.set_state(account, space, plugin, row["kind"], row["key"], "")
    if not key:
        retried += folder_files.requeue_blocked(account, space, plugin)
    elif not retried and "/" in key:
        folder_id, unit = key.split("/", 1)
        retried = folder_files.requeue_blocked(account, space, plugin, folder_id, unit)
    if key and not retried:
        return {"ok": False, "error": "That change isn't waiting to be sent again."}
    return {"ok": True, "retried": retried}


def _drop_change(plugin: str, kind: str, key: str) -> dict[str, Any]:
    from backend.store.repos import plugin_data as repo
    from backend.uefn_plugins import scopes

    scope = _shared_scope_of(plugin)
    account, space = scope["account"], scope["id"]
    if kind not in ("doc", "asset"):
        raise ValueError("invalid item kind")
    row = repo.get(account, space, plugin, kind, key)
    gone = {"ok": False, "error": "That change was already sent or dropped."}
    if not row or not row["dirty"] or row["sync_state"] not in ("refused", "blocked"):
        return gone
    target = scopes.asset_file(scope, plugin, key) if kind == "asset" else None
    if not repo.drop_held(account, space, plugin, kind, key, expect=row, target_path=target):
        return gone
    return {"ok": True, "dropped": 1}


def plugin_scope_status(plugin_id: str) -> dict[str, Any]:
    from backend.uefn_plugins.spaces import scope_status

    try:
        return scope_status(str(plugin_id or ""))
    except Exception as exc:
        return {"ok": False, "visible": False, "error": str(exc)}


def plugin_scope_choices() -> dict[str, Any]:
    from backend.uefn_plugins.spaces import scope_choices

    try:
        return scope_choices("data")
    except Exception as exc:
        return {"ok": False, "choices": [], "error": str(exc)}


def plugin_team_overview(space: str = "", etag: str = "") -> dict[str, Any]:
    """The Team modal: one team copy and every plugin on it; ``etag`` as ``plugin_call``'s."""
    from backend.uefn_plugins.spaces import team_overview

    try:
        out = team_overview(str(space or ""))
    except Exception as exc:
        return {"ok": False, "current": "personal", "label": "Local", "plugins": [], "error": str(exc)}
    if not isinstance(out, dict) or out.get("ok") is False:
        return out
    encoded = _encode_reply(out)
    if not encoded:
        return out
    tag = reply_etag(encoded)
    if etag and str(etag) == tag:
        return {"ok": True, "unchanged": True, "etag": tag}
    return {**out, "etag": tag}


def plugin_scope_set_all(scope_id: str) -> dict[str, Any]:
    out, _each = _switch_everything(str(scope_id or ""))
    return out


def _switch_everything(target: str) -> tuple[dict[str, Any], dict[str, dict[str, Any]]]:
    from backend.store.repos import folder_files
    from backend.store.repos import plugin_data as repo
    from backend.uefn_plugins import scopes
    from backend.uefn_plugins.store import get_enabled_plugin_ids
    from backend.uefn_plugins.team_folders import plugin_folders

    if not target:
        return {"ok": False, "error": "Pick Local or a team."}, {}
    account = scopes.account_id()
    if account == scopes.LOCAL and target != scopes.PERSONAL:
        return {"ok": False, "error": "Sign in to share a plugin's data"}, {}
    scopes.set_app_copy(target)  # first: what the plugins read meanwhile follows it
    linked = repo.links(account) if account != scopes.LOCAL else {}
    candidates = sorted(set(get_enabled_plugin_ids()) | set(scopes.CORE_DATA) | set(linked))
    switched: list[str] = []
    pending: list[dict[str, Any]] = []
    errors: list[dict[str, str]] = []
    each: dict[str, dict[str, Any]] = {}
    for pid in candidates:
        try:
            if repo.link_get(account, pid) == target:
                continue
            if target != scopes.PERSONAL and not scopes.sharing_allowed(pid):
                continue
        except Exception:  # noqa: BLE001 — a plugin that can't say is left alone
            continue
        out = each[pid] = _scope_set_one(pid, target, None)
        if out.get("needs") == "first_share":
            pending.append({"plugin": pid, **{k: out[k] for k in ("units", "note", "team") if k in out}})
            for folder in plugin_folders(pid):  # its bar offers "Copy Local into <team>"
                folder_files.copy_put(account, target, pid, folder.id, "", offer=1)
        elif out.get("ok") is False:
            errors.append({"plugin": pid, "error": str(out.get("error") or "")})
        else:
            switched.append(pid)
    return {"ok": not errors, "switched": switched, "pending": pending, "errors": errors}, each


def plugin_scope_set(plugin_id: str, scope_id: str, options: dict | None = None) -> dict[str, Any]:
    """Keep a plugin's data in Local or one shared space (the app's ``plugin_scope_set``:
    a pick of another copy than the app's is the app-wide switch)."""
    from backend.uefn_plugins import scopes
    from backend.uefn_plugins.spaces import scope_status

    pid = str(plugin_id or "")
    target = str(scope_id or "")
    if target and target != scopes.app_copy() and scopes.account_id() != scopes.LOCAL:
        summary, each = _switch_everything(target)
        if summary.get("error"):
            return summary
        own = each.get(pid) or {**scope_status(pid), "ok": True}
        return {**own, "switchedAll": summary.get("switched", []), "pendingAll": summary.get("pending", [])}
    return _scope_set_one(pid, target, options)


def _scope_set_one(pid: str, target: str, options: dict | None) -> dict[str, Any]:
    from backend.uefn_plugins.scopes import active_scope
    from backend.uefn_plugins.spaces import link_scope, switch_folders, sync_active

    opts = dict(options or {}) if isinstance(options, dict) else {}
    first_share = opts.get("firstShare") if isinstance(opts.get("firstShare"), dict) else None
    if first_share is None and any(k in opts for k in ("units", "start_empty", "startEmpty", "pick")):
        first_share = opts
    try:
        leaving = active_scope(pid)
        before = leaving["id"]
        unsent = _send_before_leaving(pid, leaving, target)
        folders = switch_folders(pid, target, first_share=first_share) \
            if before != target or first_share or _folder_offer(pid, target) else None
        if folders is not None and not folders.get("ok"):
            return {**folders, "ok": False}
        out = link_scope(pid, target)
    except Exception as exc:
        return {"ok": False, "error": str(exc)}
    try:
        from backend.uefn_plugins import live

        live.scope_switched(pid)  # out of the old team's live group now
    except Exception:  # noqa: BLE001 — its next status read leaves it
        pass
    if unsent is not None:
        out = {**out, "unsent": unsent, "unsentLabel": str(leaving["label"])}
    _push({"type": "plugin_scope_changed", "plugins": [pid], "status": True})
    sync_active(pid, force=True, on_done=_scope_synced)
    if out.get("scope", {}).get("spaceId", "") == ("" if before == "personal" else before) and not (
            folders and folders.get("changed")):
        return out  # same copy as before: nothing to restart

    def _restart() -> None:
        # Backend state belongs to the old copy: unload and register again.
        try:
            from backend.uefn_plugins.plugin_host.lifecycle import reload_single_plugin

            reload_single_plugin(pid)
        except Exception:
            pass
        _push({"type": "plugin_scope_changed", "plugins": [pid], "switched": True})

    threading.Thread(target=_restart, name="plugin-scope-restart", daemon=True).start()
    return out


def plugin_scope_sync(plugin_id: str, force: bool = False) -> dict[str, Any]:
    from backend.uefn_plugins.spaces import sync_active

    try:
        return sync_active(str(plugin_id or ""), force=bool(force), on_done=_scope_synced)
    except Exception as exc:
        return {"ok": False, "error": str(exc)}


def plugin_scope_retry(plugin_id: str, key: str = "") -> dict[str, Any]:
    from backend.uefn_plugins.spaces import sync_active

    pid = str(plugin_id or "")
    try:
        out = _retry_held(pid, str(key or ""))
    except Exception as exc:
        return {"ok": False, "error": str(exc)}
    if out.get("ok"):
        _push({"type": "plugin_scope_changed", "plugins": [pid], "status": True})
        sync_active(pid, force=True, on_done=_scope_synced)
    return out


def plugin_scope_drop(plugin_id: str, kind: str, key: str) -> dict[str, Any]:
    from backend.uefn_plugins.spaces import sync_active

    pid = str(plugin_id or "")
    try:
        out = _drop_change(pid, str(kind or ""), str(key or ""))
    except Exception as exc:
        return {"ok": False, "error": str(exc)}
    if not out.get("ok"):
        return out
    _push({"type": "plugin_scope_changed", "plugins": [pid]})
    sync_active(pid, force=True, on_done=_scope_synced)
    return out


def space_reset_settle(space_id: str, action: str) -> dict[str, Any]:
    """Upload my copy (``upload``) or Clear my copy (``clear``) of a space reset on the
    server, then a round; after a clear its plugins restart on the copy pulled again."""
    from backend.uefn_plugins.scopes import account_id
    from backend.uefn_plugins.spaces import WORKFLOW_DOCS, settle_reset, sync_space

    space = str(space_id or "")
    try:
        out = settle_reset(space, str(action or ""))
    except Exception as exc:
        return {"ok": False, "error": str(exc)}
    if not out.get("ok"):
        return out
    plugins = sorted(out.pop("plugins", []))
    _push({"type": "plugin_scope_changed", "plugins": plugins})
    if WORKFLOW_DOCS in plugins:
        _push({"type": "graphs_changed"})
    sync_space(account_id(), space, force=True, on_done=_scope_synced)
    if "cleared" not in out:
        return out

    def _restart() -> None:
        from backend.store.repos import plugin_data as repo

        linked = sorted(p for p, s in repo.links(account_id()).items() if s == space)
        for pid in linked:
            try:
                from backend.uefn_plugins.plugin_host.lifecycle import reload_single_plugin

                reload_single_plugin(pid)
            except Exception:
                pass
        _push({"type": "plugin_scope_changed", "plugins": linked, "switched": True})

    threading.Thread(target=_restart, name="space-reset-restart", daemon=True).start()
    return out


def plugin_scope_activity(plugin_id: str) -> dict[str, Any]:
    from backend.uefn_plugins.scopes import active_scope
    from backend.uefn_plugins.spaces import scope_status
    from backend.uefn_plugins.sync_scheduler import wake

    pid = str(plugin_id or "")
    try:
        scope = active_scope(pid)
        if scope["kind"] == "shared":
            wake(scope["account"], scope["id"])
        return scope_status(pid)
    except Exception as exc:
        return {"ok": False, "visible": False, "error": str(exc)}


def _team_call(plugin_id: str, fn: Any, *args: Any, **kwargs: Any) -> dict[str, Any]:
    pid = str(plugin_id or "")
    try:
        out = fn(pid, *args, **kwargs)
    except (ValueError, PermissionError) as exc:
        return {"ok": False, "error": str(exc)}
    except Exception as exc:
        return {"ok": False, "error": f"{type(exc).__name__}: {exc}"}
    out = dict(out or {})
    out.setdefault("ok", not out.get("error"))
    return out


def plugin_scope_lock(plugin_id: str, unit: str, name: str = "") -> dict[str, Any]:
    from backend.uefn_plugins.spaces import team_lock

    return _team_call(plugin_id, team_lock, str(unit or ""), "acquire", name=str(name or ""))


def plugin_scope_unlock(plugin_id: str, unit: str) -> dict[str, Any]:
    from backend.uefn_plugins.spaces import team_lock

    return _team_call(plugin_id, team_lock, str(unit or ""), "release")


def plugin_scope_break(plugin_id: str, unit: str) -> dict[str, Any]:
    from backend.uefn_plugins.spaces import team_lock

    return _team_call(plugin_id, team_lock, str(unit or ""), "break")


def plugin_scope_ask(plugin_id: str, unit: str) -> dict[str, Any]:
    from backend.uefn_plugins.spaces import team_lock

    return _team_call(plugin_id, team_lock, str(unit or ""), "ask")


def plugin_scope_resolve(plugin_id: str, kind: str, key: str, choice: str) -> dict[str, Any]:
    from backend.uefn_plugins.spaces import team_resolve

    return _team_call(plugin_id, team_resolve, str(kind or ""), str(key or ""), str(choice or ""))


def plugin_scope_restore(plugin_id: str, request: dict | None = None) -> dict[str, Any]:
    from backend.uefn_plugins.spaces import team_restore

    req = dict(request or {})
    to_seq = req.get("toSeq")
    return _team_call(plugin_id, team_restore, items=list(req.get("items") or []) or None,
                      to_seq=int(to_seq) if to_seq is not None else None,
                      undo_seq=int(req.get("undoSeq") or 0) or None, message=str(req.get("message") or ""))


def plugin_scope_history(plugin_id: str, request: dict | None = None) -> dict[str, Any]:
    from backend.uefn_plugins.spaces import team_history

    req = dict(request or {})
    return _team_call(plugin_id, team_history, kind=str(req.get("kind") or ""), key=str(req.get("key") or ""),
                      before=int(req.get("before") or 0) or None, limit=int(req.get("limit") or 50))


def plugin_scope_mode(plugin_id: str, mode: str) -> dict[str, Any]:
    from backend.uefn_plugins.spaces import team_mode

    out = _team_call(plugin_id, team_mode, str(mode or ""))
    if out.get("ok"):
        _push({"type": "plugin_scope_changed", "plugins": [str(plugin_id or "")], "status": True})
    return out


def plugin_scope_push(plugin_id: str, message: str = "") -> dict[str, Any]:
    from backend.uefn_plugins.spaces import team_sync

    return _team_call(plugin_id, team_sync, push=True, message=str(message or ""), on_done=_scope_synced)


def plugin_scope_pull(plugin_id: str, kind: str = "", key: str = "") -> dict[str, Any]:
    from backend.uefn_plugins.spaces import team_sync

    return _team_call(plugin_id, team_sync, pull=True, kind=str(kind or ""), key=str(key or ""),
                      on_done=_scope_synced)


def plugin_scope_save_unsent(plugin_id: str, action: str = "save") -> dict[str, Any]:
    from backend.uefn_plugins.spaces import save_unsent

    return _team_call(plugin_id, save_unsent, str(action or "save"))


def plugin_data_copy_to_space(plugin_id: str, space_id: str) -> dict[str, Any]:
    from backend.uefn_plugins.scopes import ReadOnlyScope, copy_local_into
    from backend.uefn_plugins.spaces import sync_active

    pid = str(plugin_id or "")
    try:
        out = copy_local_into(pid, str(space_id or ""))
    except (ReadOnlyScope, ValueError) as exc:
        return {"ok": False, "error": str(exc)}
    _push({"type": "plugin_scope_changed", "plugins": [pid]})
    sync_active(pid, force=True, on_done=_scope_synced)
    return out


def plugin_data_open_web(plugin_id: str) -> dict[str, Any]:
    from backend.uefn_plugins.scopes import active_scope
    from backend.uefn_plugins.spaces import provider

    pid = str(plugin_id or "")
    scope = active_scope(pid)
    if scope["kind"] != "shared":
        return {"ok": False, "error": "This plugin's data isn't shared."}
    return provider().open_web(space_id=scope["id"], plugin=pid, page="plugins")


# --- the agents' ducky_plugin_* tools (Rust plugins/ai_drafts.rs): the parts that run
# plugin Python (lint, py_compile, PIL, installs, the plugin test, its error log)

def _caught(fn: Callable[..., dict[str, Any]], *args: Any, **kwargs: Any) -> dict[str, Any]:
    try:
        return fn(*args, **kwargs)
    except Exception as exc:  # noqa: BLE001 — the tool answers with it
        return {"ok": False, "error": str(exc)}


def ai_plugin_validate(plugin_id: str) -> dict[str, Any]:
    from backend.tools.panel.panel_ai_plugins import validate_ai_plugin

    return _caught(validate_ai_plugin, str(plugin_id or ""))


def ai_plugin_install(plugin_id: str) -> dict[str, Any]:
    from backend.tools.panel.panel_ai_plugins import install_ai_plugin

    result = _caught(install_ai_plugin, str(plugin_id or ""))
    if result.get("ok"):
        _push({"type": "uefn_plugins_changed"})
    return result


def ai_plugin_set_icon(plugin_id: str, image_path: str) -> dict[str, Any]:
    from backend.tools.panel.panel_ai_plugins import set_ai_plugin_icon

    return _caught(set_ai_plugin_icon, str(plugin_id or ""), str(image_path or ""))


def ai_plugin_vendor(draft: str, package: str, version: str, files: list | None = None) -> dict[str, Any]:
    """``draft``: the draft folder the Rust tool already found."""
    from pathlib import Path

    from backend.uefn_plugins.plugin_host.vendor import vendor_npm

    return _caught(vendor_npm, Path(str(draft or "")), str(package or ""), str(version or ""), files)


def ai_plugin_release_check(plugin_id: str, repo: str = "", zip_path: str = "", run_id: str = "") -> dict[str, Any]:
    from backend.tools.panel.panel_ai_plugins import release_check

    return _caught(release_check, str(plugin_id or ""), repo=str(repo or ""), zip_path=str(zip_path or ""),
                   run_id=str(run_id or ""))


def ai_plugin_api_markdown() -> dict[str, Any]:
    from backend.tools.panel.panel_ai_plugins import plugin_api_markdown

    return _caught(lambda: {"ok": True, "markdown": plugin_api_markdown()})


def ai_plugin_note_creator(plugin_id: str, group_id: str) -> dict[str, Any]:
    """``note_draft_creator`` for the caller's swarm group (the sidecar has no caller)."""
    from backend.uefn_plugins import store

    def note() -> dict[str, Any]:
        data = store._swarm_trust()
        data["drafts"][store.normalize_plugin_id(str(plugin_id or ""))] = str(group_id or "")
        store._save_swarm_trust(data)
        return {"ok": True}

    return _caught(note) if str(group_id or "").strip() else {"ok": True}


def ai_plugin_test(plugin_id: str, repo: str = "") -> dict[str, Any]:
    from backend.tools.panel.panel_plugin_check import test_plugin

    return _caught(test_plugin, str(plugin_id or ""), repo=str(repo or ""))


def ai_plugin_errors(plugin_id: str, since: float = 0, limit: int = 50) -> dict[str, Any]:
    from backend.tools.panel.panel_plugin_check import plugin_errors

    return _caught(plugin_errors, str(plugin_id or ""), since=float(since or 0), limit=int(limit or 50))


def ai_plugin_find_repo(plugin: str) -> dict[str, Any]:
    from backend.tools.panel.panel_automations import resolve_plugin_repo

    return _caught(resolve_plugin_repo, str(plugin or ""))


def ai_plugin_data_scope(plugin_id: str, scope: str = "") -> dict[str, Any]:
    """Before a switch: the plugin's scope summary (no ``scope``), or the copy to switch to
    and its label for the Yes/No card (``{ok, scope_id, label}``). The Rust tool asks, then
    calls :func:`plugin_scope_set`."""
    from backend.tools.panel.panel_plugin_data import team_summary
    from backend.uefn_plugins import scopes
    from backend.uefn_plugins.spaces import provider

    pid = str(plugin_id or "").strip()
    if not scopes.valid_plugin_id(pid):
        return {"ok": False, "error": f"invalid plugin id: {plugin_id!r}"}
    want = str(scope or "").strip()
    if not want:
        try:
            return {"ok": True, **team_summary(pid)}
        except Exception as exc:  # noqa: BLE001 — the scope alone still answers
            return {"ok": True, "scope": scopes.scope_view(scopes.active_scope(pid)), "note": f"status unavailable: {exc}"}
    scope_id = scopes.PERSONAL if want.lower() in ("local", "personal") else want
    if scope_id != scopes.PERSONAL and not scopes.sharing_allowed(pid):
        return {"ok": False, "error": f"'{pid}' keeps its data on this PC only. It can't be shared."}
    label = "Local" if scope_id == scopes.PERSONAL else f"{provider().kind_label} {want}"
    return {"ok": True, "scope_id": scope_id, "label": label}


def ai_plugin_team_status(plugin_id: str) -> dict[str, Any]:
    """``ducky_team_status``'s answer for a valid id (the Rust tool checks it first)."""
    from backend.tools.panel.panel_plugin_data import team_summary

    pid = str(plugin_id or "").strip()
    try:
        return {"ok": True, "plugin": pid, **team_summary(pid)}
    except Exception as exc:  # noqa: BLE001 — the tool answers with it
        return {"ok": False, "error": str(exc)}


def ai_plugin_team_lock(plugin_id: str, unit: str, action: str = "acquire") -> dict[str, Any]:
    """``ducky_team_lock``'s answer: ``spaces.team_lock`` as it is, a refusal as ``{ok, error}``."""
    from backend.uefn_plugins.spaces import team_lock

    try:
        return team_lock(str(plugin_id or "").strip(), str(unit or ""), str(action or ""))
    except (ValueError, PermissionError) as exc:
        return {"ok": False, "error": str(exc)}


# The agents' ducky_mcp_* tools (Rust plugins/mcp_tools.rs): nested MCP servers live in
# backend.mcp_plugins (store + client pool), which only Python has yet.
MCP_TOOLS = frozenset({
    "ducky_mcp_list_plugins", "ducky_mcp_list_tools", "ducky_mcp_set_plugin", "ducky_mcp_test_server",
    "ducky_mcp_upsert_server", "ducky_mcp_remove_server", "ducky_mcp_apply", "ducky_mcp_validate",
})


def mcp_tool(name: str, args: dict | None = None) -> dict[str, Any]:
    import json

    from backend.tools.panel import panel_mcp

    tool = str(name or "")
    if tool not in MCP_TOOLS:
        return {"ok": False, "error": f"not an MCP settings tool: {tool!r}"}
    try:
        out = json.loads(getattr(panel_mcp, tool)(**dict(args or {})))
    except Exception as exc:  # noqa: BLE001 — the tool answers with it
        return {"ok": False, "error": str(exc)}
    return out if isinstance(out, dict) else {"ok": True, "result": out}


# --- the agents' ducky_storage_*, ducky_find and ducky_generate_image (Rust
# plugins/general_tools.rs): General storage, the find index and the picture makers.

def general_storage_list(folder: str = "", query: str = "") -> dict[str, Any]:
    from backend.uefn_plugins import general_storage as gs

    def listed() -> dict[str, Any]:
        rows = gs.items(str(folder or ""), str(query or ""))
        return {"ok": True, "scope": gs.where(), "count": len(rows), "items": rows[:500]}

    return _caught(listed)


def general_storage_get(id: str = "", name: str = "", folder: str = "", with_data: bool = False) -> dict[str, Any]:
    """``{ok, item, scope}``; with ``with_data`` a file's bytes come as ``item.data_b64``
    (by name its bytes are read by its id, as the Python tool did). The Rust tool saves them."""
    import base64

    from backend.uefn_plugins import general_storage as gs

    def got() -> dict[str, Any]:
        item = gs.get(id, with_data=bool(with_data)) if id else gs.find(name, folder)
        if item is None:
            return {"ok": False, "error": "Nothing in General storage by that id or name."}
        if with_data and item.get("kind") == "file" and item.get("data") is None and not id:
            item = gs.get(item["id"], with_data=True) or item
        data = item.pop("data", None)
        if with_data and item.get("kind") == "file" and isinstance(data, (bytes, bytearray)):
            item["data_b64"] = base64.b64encode(bytes(data)).decode("ascii")
        return {"ok": True, "item": item, "scope": gs.where()}

    return _caught(got)


def general_storage_put(name: str = "", folder: str = "", text: str = "", json_value: str = "", source_path: str = "",
                        b64: str = "") -> dict[str, Any]:
    import base64
    import json
    from pathlib import Path

    from backend.uefn_plugins import general_storage as gs

    def put() -> dict[str, Any]:
        if source_path:
            src = Path(source_path).expanduser()
            if not src.is_file():
                return {"ok": False, "error": f"No file at {source_path}."}
            return gs.put_file(name or src.name, src.read_bytes(), folder=folder, by="ducky")
        if b64:
            return gs.put_file(name, base64.b64decode(b64, validate=True), folder=folder, by="ducky")
        if json_value:
            return gs.put_value(name, json.loads(json_value), folder=folder, by="ducky")
        return gs.put_value(name, text, folder=folder, by="ducky")

    return _caught(put)


def general_storage_delete(id: str = "") -> dict[str, Any]:
    from backend.uefn_plugins import general_storage as gs

    return _caught(gs.delete, str(id or ""))


def ducky_find_items(query: str = "", plugin: str = "", limit: int = 10) -> dict[str, Any]:
    """``backend.search.find``: only what the person can open."""
    from backend.search.find import find

    return find(str(query or ""), plugin=str(plugin or ""), limit=int(limit or 10))


def generate_image(prompt: str, confirm_spend: bool = False, backend: str = "", size: str = "",
                   conv_id: str = "") -> dict[str, Any]:
    """``ducky_generate_image`` for the calling chat ``conv_id`` (the sidecar has no caller):
    ``{ok, path, media_url, backend, maker, cost}``, ``{ok, made: False, ask_person}`` when the
    person picks the maker first, or ``{ok: False, error}`` with the refusal."""
    import tempfile
    import time
    from pathlib import Path

    from backend.automations import media
    from frontend.ui_web import generated_images as gen

    text = str(prompt or "").strip()
    pick = str(backend or "").strip()
    chat = str(conv_id or "").strip()
    if not text:
        return {"ok": False, "error": "Say what the picture shows (prompt)."}
    try:
        try:
            row = media.pick_backend("image.generate", pick, ask=True)
        except media.MakerChoice as choice:
            return {"ok": True, "made": False, "ask_person": str(choice)}
        if not media.is_ready(row):
            return {"ok": False, "error": f"No picture maker is set up here yet. {media.why_not(row, media.plugin_label(row))}"}
        own_key = bool(row.get("node"))
        if confirm_spend and not own_key and pick not in (row["id"], row.get("plugin_id")):
            return {"ok": False, "error": (
                f"Nothing was charged. The default maker here is {row['label']} ({media.plugin_label(row)}), "
                f"{media.cost_text(row)} a picture. Tell the person that maker and price, ask, then call "
                f"again with backend=\"{row['id']}\" and confirm_spend=true.")}
        cfg: dict[str, Any] = {"backend": row["id"], "spend": bool(confirm_spend) or own_key}
        if size:
            cfg["gateway_config"] = {row["id"]: {"size": str(size)}}
        started = time.time()
        with tempfile.TemporaryDirectory(prefix="ducky-image-") as folder:
            step = media.run_media("image.generate", cfg, {"prompt": text}, Path(folder))
            if not step.get("ok"):
                if step.get("gate") and not confirm_spend:
                    return {"ok": False, "error": f"{row['label']} costs {media.cost_text(row)} a picture. Ask the person, "
                                                  "then call again with confirm_spend=true."}
                return {"ok": False, "error": str(step.get("error") or "No picture came back.")}
            made = Path(step["outputs"]["image"]["path"])
            # A plugin tool already keeps its pictures for the chat that called it; never twice.
            kept = next((r for r in gen.list_generated_images()
                         if chat and r.get("conv_id") == chat and float(r.get("created") or 0) >= started), None)
            if kept is None:
                kept = gen.save_generated_image(made.read_bytes(), prompt=text, gateway=row["id"],
                                                filename=made.name, mime=gen._mime_for(made), conv_id=chat)
    except Exception as exc:  # noqa: BLE001 — the tool answers with it
        return {"ok": False, "error": str(exc)}
    return {"ok": True, "path": str(kept["path"]).replace("\\", "/"), "media_url": str(kept.get("media_url") or ""),
            "backend": row["label"], "maker": row.get("plugin"), "cost": media.cost_text(row)}


def tick_plugin_checks(files: list | None = None) -> dict[str, Any]:
    """The Rust tick gate's plugin checks on these full paths: ``{ok, issues}``."""
    from backend.uefn_plugins.plugin_host.tick_checks import plugin_issues

    return _caught(lambda: {"ok": True, "issues": plugin_issues(str(f) for f in (files or []))})


# --- models, keys, coding agents and gateway accounts (Rust's port_models::FORWARDED)

@functools.cache
def _app() -> Any:
    """The app's settings mixin, run here: its pushes go to :func:`emit`."""
    import frontend.ui_web.panel_api as pa  # it imports the settings mixin last
    from frontend.ui_web.panel_api_settings import PanelApiSettingsMixin
    from frontend.ui_web.panel_api_store import PanelApiStoreMixin

    class App(PanelApiSettingsMixin):
        _coding_agent_reload_tried: set[str] = set()
        ensure_starter_llm_gateways = PanelApiStoreMixin.ensure_starter_llm_gateways
        _notify_plugins_ready = pa.PanelApi._notify_plugins_ready

        def _push_panel(self, event: dict[str, Any]) -> None:
            _push(event)

    return App()


def _on_app(name: str) -> Callable[..., Any]:
    def run(**args: Any) -> Any:
        return getattr(_app(), name)(**args)

    run.__name__ = run.__qualname__ = name
    return run


for _name in (
    "detect_coding_agent_cli", "coding_agent_login", "coding_agent_login_submit", "coding_agent_login_status",
    "coding_agent_login_cancel", "coding_agent_logout", "gateway_account_usage", "get_gateway_usage",
    "get_models", "get_models_catalog", "gateway_account_status", "logout_gateway_account",
    "ensure_starter_llm_gateways", "get_key_status", "has_any_api_key", "test_key", "list_coding_agents",
):
    globals()[_name] = _on_app(_name)


def gateway_login_statuses(provider: str, ids: list | None = None) -> dict[str, Any]:
    """``list_gateway_accounts``' login rows: ``{statuses: {id: status | None}}``."""
    from backend.agent import accounts

    return {"statuses": accounts.login_statuses(str(provider or ""), [str(i) for i in ids or ()])}


def gateway_account_login(provider: str, account: str) -> dict[str, Any]:
    """The plugin's sign-in for one account: ``{ok, browser?, message?, code_modal?, argv?, env?}``."""
    from backend.agent import accounts
    from frontend.ui_web.panel_api_settings import accounts_call

    return accounts_call(lambda p: accounts.account_login(p, account), provider)


def gateway_default_logout(provider: str, kind: str = "") -> dict[str, Any]:
    """Removing ``default``: a login row signs its CLI out of its own folder (remove_account)."""
    from backend.agent import accounts

    p = str(provider or "")
    if (kind or accounts._default_kind(p)) != "login":
        return {"ok": True, "logged_out": False}
    fn = accounts._agent_reg(p).get("account_logout")
    try:
        if callable(fn):
            fn(None)
    except Exception as exc:  # noqa: BLE001 - the row is gone; its files stay
        return {"ok": False, "error": str(exc)}
    return {"ok": True, "logged_out": callable(fn)}


# --- shared-space writes the Rust backend makes itself (workflows): the team engine's side

def _space_scope(space_id: str) -> dict[str, Any]:
    from backend.uefn_plugins import scopes

    sid = str(space_id or "")
    if not scopes.valid_space_id(sid):
        raise ValueError(f"unknown workflow owner: {sid}")
    return scopes.shared_scope(scopes.account_id(), sid)


def space_write_begin(space_id: str, plugin: str, kind: str, key: str, name: str = "", message: str = "",
                      actor: str = "user", ducky: str = "") -> dict[str, Any]:
    """Before the backend writes one item of a shared space: the team checks (someone else's
    lock, a paused space, a lock the item needs) and the write group it goes in.
    ``{ok, group}``: the group id, None on the older sync (no groups or presence there);
    ``{ok: False, error}`` when the write is refused."""
    import uuid

    from backend.store.repos import space_vcs
    from backend.uefn_plugins import scopes

    try:
        group = scopes._team_write(_space_scope(space_id), str(plugin), str(kind), str(key), str(name or ""))
        if group == "":  # the new sync, no group open in this call: one for this write
            group = uuid.uuid4().hex
            space_vcs.group_open(group, str(plugin), actor=actor if actor in ("user", "agent") else "user",
                                 ducky=str(ducky or "")[:80], message=str(message or "")[:200])
    except (PermissionError, ValueError) as exc:
        return {"ok": False, "error": str(exc)}
    return {"ok": True, "group": group}


def space_write_end(space_id: str, plugin: str, kind: str, key: str, group: str | None = None,
                    actor: str = "user", ducky: str = "", wrote: bool = True) -> dict[str, Any]:
    """After the write :func:`space_write_begin` allowed (``wrote``: it landed): presence
    says who edits the item, its group closes, and the space's sync wakes to send it."""
    from backend.store.repos import space_vcs
    from backend.uefn_plugins import sync_scheduler

    scope = _space_scope(space_id)
    if group is not None and wrote:
        space_vcs.activity_note(scope["account"], scope["id"], str(plugin), f"{kind}:{key}",
                                actor=actor if actor in ("user", "agent") else "user", ducky=str(ducky or "")[:80])
    if group:
        space_vcs.group_close(str(group))
    sync_scheduler.wake(scope["account"], scope["id"])
    return {"ok": True}


def workflow_spaces(refresh: bool = False) -> dict[str, Any]:
    """What the spaces provider says about workflow owners (``refresh``: it asks the service
    which spaces the account has first, recording labels and editors): whether spaces are
    on, its labels, why each space's workflows can't be changed here ('' when they can),
    and what a reset space's copy holds here."""
    from backend.store.repos import workflows as runtime
    from backend.uefn_plugins import scopes
    from backend.uefn_plugins.spaces import provider, space_contents

    p = provider()
    if refresh:
        try:
            p.refresh_workflow_spaces()
        except Exception:  # noqa: BLE001 - the list still shows what this PC knows
            pass
    account = scopes.account_id()
    refusals: dict[str, str] = {}
    reset: dict[str, list[str]] = {}
    for sid in runtime.synced_spaces(account) if account != scopes.LOCAL else []:
        if not scopes.valid_space_id(sid):
            continue
        scope = scopes.shared_scope(account, sid)
        refusals[sid] = str(p.workflow_edit_refusal(account, sid, scope["label"]) or "")
        if scope["state"] == "reset":
            reset[sid] = space_contents(account, sid)
    return {"ok": True, "enabled": bool(p.enabled()), "kindLabel": p.kind_label, "pausedLabel": p.paused_label,
            "refusals": refusals, "resetContents": reset}


def space_sync_round(space_id: str, force: bool = False) -> dict[str, Any]:
    """One sync round of a shared space now: ``{ok, changed, skipped, error}``."""
    from backend.uefn_plugins.sync_scheduler import run_round

    scope = _space_scope(space_id)
    out = run_round(scope["account"], scope["id"], force=bool(force)) or {}
    return {"ok": True, "changed": bool(out.get("changed")), "skipped": bool(out.get("skipped")),
            "error": str(out.get("error") or "")}


METHODS: dict[str, Callable[..., dict[str, Any]]] = {
    name: fn for name, fn in globals().items()
    if callable(fn) and not name.startswith("_") and getattr(fn, "__module__", "") == __name__
    and name not in ("emit", "call")
}


def call(req: dict[str, Any]) -> dict[str, Any]:
    """The sidecar's ``panel_method`` op: ``METHODS[method](**args)``."""
    name = str(req.get("method") or "")
    fn = METHODS.get(name)
    if fn is None:
        raise ValueError(f"unknown panel method: {name!r}")
    args = req.get("args") if isinstance(req.get("args"), dict) else {}
    return fn(**args)

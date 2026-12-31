"""PyWebView JS API — thin pass-through to existing frontend modules."""

from __future__ import annotations

import functools
import json
import logging
import os
import sys
import threading
import time
from dataclasses import replace
from pathlib import Path
from typing import Any

from frontend import __version__
from frontend.agent_models import PROVIDER_LABELS
from backend.agent.providers import all_providers
from frontend.ducky_assets import (
    custom_duckies_dir,
    default_bundled_style,
    delete_custom_ducky,
    list_ducky_catalog as _list_ducky_catalog,
    save_custom_ducky_png,
)
from frontend.verse_template_assets import (
    delete_custom_verse_template,
    get_custom_verse_template,
    list_custom_verse_templates,
    save_custom_verse_template,
)
from frontend.agent_profiles import (
    BLANK_PROFILE_ID,
    archive_agent_profile,
    delete_agent_profile,
    duplicate_agent_profile,
    list_agent_profiles,
    list_archived_agent_profiles,
    list_bundled_agent_profile_templates,
    save_agent_profile,
    save_agent_profile_override,
    unarchive_agent_profile,
)
from frontend.archive_folder import is_archive_folder_id
from frontend.ui_web.chats.conversations import (
    apply_ducky_config,
    create_conversation,
    delete_conversation,
    ensure_conversation_file_path,
    iter_conversations_by_project,
    list_all_conversation_metadata,
    list_conversations,
    list_conversations_for_file,
    load_conversation,
    move_conversation,
    remap_conversation_file_paths,
    set_conversation_ducky_style,
    set_conversation_enabled_skills,
    set_conversation_skill_selection,
)
from frontend.ui_web.chats.folders import (
    apply_sidebar_layout,
    create_folder,
    delete_folder,
    folder_subtree_ids,
    load_folders,
    rename_folder,
)
from frontend.ui_web.chats.groups import (
    adopt_group_project,
    conversation_descendant_ids,
    ensure_group_folder_hubs,
    group_hub_ids_in,
)
from frontend.ui_web.chats.saves import save_conversation
from frontend.deploy import deploy_listener, resolve_uefn_project_root
from frontend.error_log import (
    clear_activity,
    clear_errors as clear_error_log,
    format_entries,
    read_activity,
    read_errors,
    record_activity,
    record_error,
    trim as trim_errors,
)
from frontend.ide_paths import IdeKind, path_for_ide
from frontend.merge import merge_uefn_into_config
from frontend.mcp_block import build_uefn_server_block
from frontend.appearance_builtin_profiles import (
    DEFAULT_APPEARANCE_PROFILE_ID,
    apply_built_in_appearance,
    is_built_in_appearance_profile,
)
from frontend.settings import (
    PANEL_LISTENER_PORT,
    UEFN_LISTENER_PORT,
    PanelSettings,
    apply_workspace_env,
    default_app_data_dir,
)
from frontend.skill_deploy import sync_skill_for_ide, sync_skill_on_mcp_update
from frontend.stdio_probe import probe_stdio_mcp
from frontend.ui_web.agent_turns.push import notify_chats_changed
from frontend.ui_web.agent_turns.routing import run_message
from frontend.ui_web.agent_turns.state import cancel_agent, list_running_agents, wait_for_idle
from frontend.ui_web.project_files import (
    content_entry_exists,
    content_entry_needs_uefn_delete,
    content_package_rel,
    copy_project_entry,
    create_project_file,
    create_project_folder,
    create_project_verse_file,
    delete_project_entry,
    fingerprint_project_dirs,
    import_external_entries,
    list_project_files,
    list_project_file_paths,
    list_workspace_roots,
    move_project_entry,
    open_project_file,
    read_project_file,
    restore_trashed_entry,
    stat_project_file,
    rename_project_entry,
    write_external_file,
    EXT_PATH_PREFIX,
)
from frontend.ui_web.file_kinds import classify_project_file
from frontend.ui_web.chat_rows import _messages_to_ui, _tool_result_text
from frontend.ui_web.project_switch import (
    get_panel_project_info,
    list_panel_projects,
    normalize_project_path as _normalize_project_path,
    switch_panel_project,
)
from frontend.ui_web.workspace_search import replace_workspace as _replace_workspace
from frontend.ui_web.workspace_search import search_workspace as _search_workspace
from frontend.ui_web.verse_editor.api import shared_verse_editor

# Names the PanelApi mixins (panel_api_*.py) and tests reach through this module as _pa.<name>
# (one place to monkeypatch them, the stdlib ones included); declared so they read as re-exports.
__all__ = [
    "adopt_group_project", "apply_ducky_config", "apply_sidebar_layout", "apply_workspace_env",
    "archive_agent_profile", "BLANK_PROFILE_ID", "build_uefn_server_block", "cancel_agent",
    "classify_project_file", "clear_activity", "clear_error_log", "content_entry_exists",
    "content_entry_needs_uefn_delete", "content_package_rel", "conversation_descendant_ids",
    "copy_project_entry", "create_conversation", "create_folder", "create_project_file",
    "create_project_folder", "create_project_verse_file", "custom_duckies_dir", "default_bundled_style",
    "delete_agent_profile", "delete_conversation", "delete_custom_ducky", "delete_custom_verse_template",
    "delete_folder", "delete_project_entry", "deploy_listener", "duplicate_agent_profile",
    "ensure_conversation_file_path", "ensure_group_folder_hubs", "EXT_PATH_PREFIX",
    "fingerprint_project_dirs", "folder_subtree_ids", "format_entries", "get_custom_verse_template",
    "get_panel_project_info", "group_hub_ids_in", "IdeKind", "import_external_entries",
    "is_archive_folder_id", "iter_conversations_by_project", "list_agent_profiles",
    "list_all_conversation_metadata", "list_archived_agent_profiles", "list_bundled_agent_profile_templates",
    "list_conversations", "list_conversations_for_file", "list_custom_verse_templates", "_list_ducky_catalog",
    "list_panel_projects", "list_project_file_paths", "list_project_files", "list_running_agents",
    "list_workspace_roots", "load_conversation", "load_folders", "logging", "merge_uefn_into_config",
    "_messages_to_ui", "move_conversation", "move_project_entry", "_normalize_project_path",
    "notify_chats_changed", "open_project_file", "Path", "path_for_ide", "probe_stdio_mcp", "read_activity",
    "read_errors", "read_project_file", "remap_conversation_file_paths", "rename_folder",
    "rename_project_entry", "replace", "_replace_workspace", "resolve_uefn_project_root",
    "restore_trashed_entry", "run_message", "save_agent_profile", "save_agent_profile_override",
    "save_conversation", "save_custom_ducky_png", "save_custom_verse_template", "_search_workspace",
    "set_conversation_ducky_style", "set_conversation_enabled_skills", "set_conversation_skill_selection",
    "stat_project_file", "switch_panel_project", "sync_skill_for_ide", "sync_skill_on_mcp_update", "sys",
    "_tool_result_text", "unarchive_agent_profile", "wait_for_idle", "write_external_file",
]

_MAX_LOG = 2500
_log_history: list[str] = []
_model_cache: dict[str, list[Any]] = {}
_MODELS_CACHE_FILE = "models_cache.json"
_models_refresh_lock = threading.Lock()
_models_refresh_inflight = False
_models_refresh_again = False
_models_refresh_started_at = 0.0  # time.monotonic() of the last warm; 0 = none yet
# A warm asks every gateway for its list; callers that fire on their own schedule rather
# than on a change (a new panel object, an empty picker) wait this long between them.
_MODELS_REFRESH_MIN_INTERVAL_S = 600.0
_models_booted = False
_models_updated_hook: Any = None


def _notify_models_updated() -> None:
    hook = _models_updated_hook
    if not callable(hook):
        return
    try:
        hook()
    except Exception:
        pass


def _models_fingerprint() -> str:
    """What the picker would show, cheaply: provider → model reprs (all fields)."""
    return repr(sorted((prov, [repr(m) for m in models]) for prov, models in list(_model_cache.items())))


def serialize_model_rows(provider: str, models: list[Any]) -> list[dict[str, Any]]:
    """JS-facing model rows from an in-memory cache. Never hits provider APIs."""
    from backend.uefn_plugins.plugin_host.gateways import provider_visible
    from frontend.agent_models import provider_label

    prov = (provider or "").strip().lower()
    if not provider_visible(prov):  # last session's disk cache must not list a hidden gateway either
        return []
    label = provider_label(prov) or PROVIDER_LABELS.get(prov, prov.title())
    rows: list[dict[str, Any]] = []
    from backend.agent.thinking_effort import ensure_thinking_menu
    from backend.uefn_plugins.plugin_host.gateways import provider_option

    # Old ids the gateway renamed (model_aliases), so a chat saved with one still shows the name.
    renamed = dict(provider_option(prov, "model_aliases") or {})
    for m in models:
        menu = ensure_thinking_menu(getattr(m, "thinking_menu", None))
        supports = True if menu else getattr(m, "supports_thinking_effort", None)
        rows.append(
            {
                "provider": label,
                "provider_key": prov,
                "id": m.id,
                "aliases": [old for old, new in renamed.items() if new == m.id],
                "name": m.display_name or m.id,
                "supports_vision": m.supports_vision,
                "supports_tools": m.supports_tools,
                "supports_web_search": m.supports_web_search,
                "context_limit": m.context_limit or 0,
                "price_in": m.price_in,
                "price_out": m.price_out,
                "is_local": m.is_local,
                "supports_thinking_effort": supports,
                "thinking_menu": menu,
            }
        )
    return rows


def cached_api_model_ids() -> dict[str, set[str]]:
    """Provider → model ids from the in-memory catalog. Empty until disk/warm fills it."""
    out: dict[str, set[str]] = {}
    for provider, models in list(_model_cache.items()):
        ids = {(item.id if hasattr(item, "id") else str(item)).strip() for item in models}
        ids.discard("")
        if ids:
            out[provider] = ids
    return out


def kick_model_refresh() -> None:
    """Fetch provider catalogs on a worker. Safe to call from the pywebview thread.

    A kick that arrives while a warm is already running is kept and run once
    after it. Boot warms before plugins register; the enable/key-save kick
    must not be dropped.
    """
    global _models_refresh_inflight, _models_refresh_again
    with _models_refresh_lock:
        if _models_refresh_inflight:
            _models_refresh_again = True
            return
        _models_refresh_inflight = True
        _models_refresh_again = False

    def _run() -> None:
        global _models_refresh_inflight, _models_refresh_again, _models_refresh_started_at
        try:
            while True:
                with _models_refresh_lock:
                    _models_refresh_started_at = time.monotonic()
                before = _models_fingerprint()
                try:
                    _warm_model_cache()
                except Exception:
                    pass
                # Only a real change is news. The picker re-reads on models_updated, and an
                # unchanged warm announcing itself looped forever (~3.5 catalog reads a
                # second, 105 KB each, through the WebView bridge).
                if _models_fingerprint() != before:
                    _notify_models_updated()
                with _models_refresh_lock:
                    if not _models_refresh_again:
                        _models_refresh_inflight = False
                        break
                    _models_refresh_again = False
        except Exception:
            with _models_refresh_lock:
                _models_refresh_inflight = False
                _models_refresh_again = False

    threading.Thread(target=_run, daemon=True, name="refresh-models").start()


def kick_model_refresh_if_stale() -> None:
    """Kick a warm only when none ran in the last ``_MODELS_REFRESH_MIN_INTERVAL_S``.

    For kicks that are not news (boot, a picker that found no models). Key saves,
    Store enables and plugins-ready call ``kick_model_refresh`` and always warm.
    """
    with _models_refresh_lock:
        last = _models_refresh_started_at
    if last and time.monotonic() - last < _MODELS_REFRESH_MIN_INTERVAL_S:
        return
    kick_model_refresh()


def _models_boot_once() -> bool:
    """True for the first caller in this process: it seeds the catalog from disk and warms."""
    global _models_booted
    with _models_refresh_lock:
        if _models_booted:
            return False
        _models_booted = True
        return True


def _seed_empty_model_caches_from_disk() -> None:
    """Fill empty gateway lists from a plugin disk cache. No Node, no network."""
    from backend.agent.model_fetch import _cache_provider_models
    from backend.uefn_plugins.plugin_host.gateways import get_llm_provider_registration

    try:
        providers = _catalog_keep_providers()
    except Exception:
        return
    for prov in providers:
        if _model_cache.get(prov):
            continue
        reg = get_llm_provider_registration(prov) or {}
        read = reg.get("read_cached_models")
        if not callable(read):
            continue
        try:
            models = [m for m in (read() or []) if getattr(m, "id", None)]
        except Exception:
            continue
        if not models:
            continue
        _model_cache[prov] = list(models)
        try:
            _cache_provider_models(prov, models)
        except Exception:
            pass


def _models_cache_use_db() -> bool:
    from backend.store.switch import use_db

    return use_db("cache_docs")


def _read_models_cache_doc() -> Any:
    """ducky.db ``cache_docs.models_cache`` first, the legacy file as fallback."""
    if _models_cache_use_db():
        try:
            from backend.store.importers import phase1
            from backend.store.repos import kv

            phase1.ensure("cache_docs")
            doc = kv.get_doc("cache_docs", "models_cache")
            if isinstance(doc, dict):
                return doc
        except (OSError, RuntimeError):
            pass
    path = default_app_data_dir() / _MODELS_CACHE_FILE
    if not path.is_file():
        return None
    return json.loads(path.read_text(encoding="utf-8"))


def _write_models_cache_doc(payload: dict[str, Any]) -> None:
    if _models_cache_use_db():
        try:
            from backend.store.importers import phase1
            from backend.store.repos import kv

            phase1.ensure("cache_docs")
            kv.set_doc("cache_docs", "models_cache", payload)
            return
        except (OSError, RuntimeError):
            pass
    path = default_app_data_dir() / _MODELS_CACHE_FILE
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + f".{os.getpid()}.tmp")
    tmp.write_text(json.dumps(payload), encoding="utf-8")
    os.replace(tmp, path)


def _load_model_cache_from_disk() -> None:
    """Seed _model_cache from the last session so first chat open never waits on provider APIs.

    Do not call ``all_providers()`` here — that sync-loads every Store plugin and
    kept the splash up for 20s+. Prune against live gateways after plugins load
    (``_warm_model_cache`` / ``_prune_model_caches_to_enabled_providers``).
    """
    from backend.agent.model_fetch import _cache_provider_models, model_info_from_row

    try:
        raw = _read_models_cache_doc()
        if not isinstance(raw, dict):
            return
        for prov, rows in raw.items():
            if not isinstance(prov, str) or not isinstance(rows, list):
                continue
            try:
                models = [model_info_from_row(row) for row in rows if isinstance(row, dict)]
            except Exception:
                continue
            if models:
                _model_cache[prov] = models
                _cache_provider_models(prov, models)
    except Exception:
        pass


def _contributed_provider_ids() -> set[str]:
    """Installed gateway ids from plugin.json — available before register() finishes."""
    try:
        from backend.uefn_plugins.plugin_host.ui_registry import get_contributions, get_ui_contributions

        out: set[str] = set()
        for src in (get_ui_contributions, get_contributions):
            for row in src().get("llm_providers") or []:
                if not isinstance(row, dict):
                    continue
                pid = str(row.get("id") or row.get("secret_key") or "").strip().lower()
                if pid:
                    out.add(pid)
        return out
    except Exception:
        return set()


def _catalog_keep_providers() -> set[str]:
    """Gateways whose model lists must stay on disk.

    ``all_providers()`` requires a registered factory. Boot can mark plugins
    ready while register() is still finishing — pruning against factories
    then wipes Anthropic/OpenAI and the picker stays empty.
    """
    from backend.agent.providers import all_providers

    return _contributed_provider_ids() | set(all_providers())


def _save_model_cache_to_disk() -> None:
    from dataclasses import asdict

    try:
        keep = _catalog_keep_providers()
        if not keep:
            # Plugins not painted yet — do not clobber last session's catalog.
            return
        payload = {
            prov: [asdict(m) for m in models]
            for prov, models in _model_cache.items()
            if prov in keep
        }
        _write_models_cache_doc(payload)
    except Exception:
        pass


def _prune_model_caches_to_enabled_providers() -> None:
    """Drop in-memory + disk model lists for gateways that left (disable/uninstall).

    Keep-data uninstall leaves the API key on disk; models must still disappear
    until that Store gateway is installed again.
    """
    from backend.agent.model_fetch import clear_model_cache

    allowed = _catalog_keep_providers()
    if not allowed:
        return
    stale = [p for p in list(_model_cache) if p not in allowed]
    if not stale:
        return
    for prov in stale:
        _model_cache.pop(prov, None)
        try:
            clear_model_cache(prov)
        except Exception:
            pass
    _save_model_cache_to_disk()


def resolve_model_selection(favorite_models: Any, settings: PanelSettings):
    """ResolveOk | ResolveErr for the profile's model, falling back to settings.default_model."""
    from frontend.favorite_models import resolve_model_strict

    return resolve_model_strict(favorite_models, settings)


def _first_available_api_model() -> tuple[str, str] | None:
    """First keyed API provider model (provider, model_id) — not a coding-agent CLI."""
    from frontend.favorite_models import _available_api_models

    catalog = _available_api_models()
    for provider in sorted(catalog):
        ids = sorted(catalog.get(provider) or [])
        if ids:
            return provider, ids[0]
    return None


# Legacy fallback only — prefer test_key_model from api.register_llm_provider.
_TEST_KEY_MODELS: dict[str, str] = {}


def _log(msg: str) -> None:
    global _log_history
    _log_history.append(msg)
    if len(_log_history) > _MAX_LOG:
        _log_history = _log_history[-_MAX_LOG:]
    try:
        record_activity("panel", msg)
    except Exception:
        pass


def _warm_model_cache() -> None:
    from backend.agent.model_fetch import fetch_models
    from backend.uefn_plugins.plugin_host.gateways import get_llm_provider_registration, resolve_gateway_credential
    from backend.uefn_plugins.plugin_host.ui_registry import get_contributions

    before = _models_fingerprint()
    changed = False
    # Contributed ids first — factory register can lag a Store install, and
    # all_providers() would skip the new gateway until restart.
    providers: list[str] = []
    seen: set[str] = set()
    for provider in (*_contributed_provider_ids(), *all_providers()):
        if not provider or provider in seen:
            continue
        seen.add(provider)
        providers.append(provider)
    contrib_optional = {
        str(row.get("id") or "").strip().lower()
        for row in (get_contributions().get("llm_providers") or [])
        if isinstance(row, dict) and row.get("key_optional")
    }
    for provider in providers:
        cred = ""
        try:
            cred = resolve_gateway_credential(provider)
        except Exception:
            cred = ""
        if not cred:
            reg = get_llm_provider_registration(provider) or {}
            if not reg.get("key_optional") and provider not in contrib_optional:
                # Its key is gone (deleted, or the account removed): so is its list. Skipped
                # with the old list left in place, the picker kept offering API models nothing
                # could run. Only for a gateway that is loaded and says it needs a key: before
                # its plugin registers nobody knows, and the last session's list stays.
                if reg and _model_cache.pop(provider, None):
                    changed = True
                    try:
                        from backend.agent.model_fetch import clear_model_cache

                        clear_model_cache(provider)
                    except Exception:
                        pass
                continue
        try:
            models = fetch_models(provider, cred)
            if models:
                _model_cache[provider] = list(models)
                changed = True
        except Exception:
            pass
    # Gateways return the same lists almost every time; rewriting the 120 KB catalog row on
    # every warm put ~90 MB an hour through ducky.db's WAL while Ducky sat idle.
    if changed and _models_fingerprint() != before:
        _save_model_cache_to_disk()


def _save_panel_settings(s: PanelSettings) -> None:
    """Atomic settings write with short retries for Windows AppData races."""
    last_err: OSError | None = None
    for attempt in range(4):
        try:
            s.save()
            return
        except OSError as e:
            last_err = e
            time.sleep(0.04 * (attempt + 1))
    if last_err is not None:
        raise last_err


# Mixins import this module as `_pa` for helpers/globals. Load them after those
# names exist so the circular import sees a complete helper surface.
from frontend.ui_web.panel_api_window import PanelApiWindowMixin  # noqa: E402
from frontend.ui_web.panel_api_store import PanelApiStoreMixin  # noqa: E402
from frontend.ui_web.panel_api_chats import PanelApiChatsMixin  # noqa: E402
from frontend.ui_web.panel_api_settings import PanelApiSettingsMixin  # noqa: E402

_shared_api_lock = threading.Lock()
_shared_api: PanelApi | None = None


def shared_panel_api() -> PanelApi:
    """The one PanelApi of this process (the plugin host, the MCP bridge), built when a call
    first needs it. One per call re-read the model catalog and started a refresh each time."""
    global _shared_api
    api = _shared_api
    if api is not None:
        return api
    with _shared_api_lock:
        if _shared_api is None:
            _shared_api = PanelApi()
        return _shared_api


@functools.cache
def _rust_method_names() -> frozenset[str]:
    from frontend.ui_web import rust_forward

    try:
        return rust_forward.method_names(rust_forward.routes_folder())
    except OSError:
        return frozenset()


class PanelApi(
    PanelApiWindowMixin,
    PanelApiStoreMixin,
    PanelApiChatsMixin,
    PanelApiSettingsMixin,
):
    def __getattr__(self, name: str) -> Any:
        """A panel method Ducky-Backend serves now (it left Python): a plugin in the plugin
        host still calls it here (``PanelApi().remote_status()``), so Ducky-Backend answers."""
        from backend.uefn_plugins.plugin_host import rust

        if not name.startswith("_") and rust.origin() and name in _rust_method_names():
            return lambda *args: rust.call(name, list(args))
        raise AttributeError(f"{type(self).__name__!r} object has no attribute {name!r}")

    def __init__(self) -> None:
        # Coding agents whose missing-backend repair already ran (see detect_coding_agent_cli).
        self._coding_agent_reload_tried: set[str] = set()
        # Once per process: every call used to build a PanelApi, and each one re-read the
        # 120 KB catalog and asked every gateway for its models.
        models_boot = _models_boot_once()
        if models_boot:
            _load_model_cache_from_disk()
        try:
            trim_errors()
        except Exception:
            pass
        self._start_plugins_load_async()
        global _models_updated_hook

        def _models_updated() -> None:
            self._push_panel({"type": "models_updated"})

        _models_updated_hook = _models_updated
        try:
            from backend.agent.coding_agents.base import set_detect_updated_hook

            set_detect_updated_hook(lambda: self._push_panel({"type": "coding_agents_updated"}))
        except Exception:
            pass
        if models_boot:
            kick_model_refresh_if_stale()

    def _notify_plugins_ready(self) -> None:
        try:
            _prune_model_caches_to_enabled_providers()
        except Exception:
            pass
        kick_model_refresh()
        self._push_panel({"type": "uefn_plugins_changed"})
        try:
            from backend.search import indexer

            indexer.request_refresh("plugins-ready")  # skills + tools, in the background
        except Exception:
            pass

    def _start_plugins_load_async(self) -> None:
        """Kick the first plugin load; a no-op once plugins are loaded (re-arming would push uefn_plugins_changed again)."""
        try:
            from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded_async, plugins_ready

            if plugins_ready():
                return
            ensure_plugins_loaded_async(on_done=self._notify_plugins_ready)
        except Exception:
            pass

    def _push_panel(self, event: dict[str, Any]) -> None:
        """Tell the open pages about a panel-level change."""
        from frontend.ui_web.panel_httpd import publish_panel_events

        try:
            publish_panel_events([dict(event)])
        except Exception:
            pass

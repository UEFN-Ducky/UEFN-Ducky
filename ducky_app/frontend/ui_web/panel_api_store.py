"""Account, Store, desktop plugins, skill packs, MCP catalog. Mixin for PanelApi — methods stay on the PyWebView JS object."""

from __future__ import annotations

from typing import Any

import frontend.ui_web.panel_api as _pa
from frontend.ui_web.reply_etag import encode_reply as _encode_reply
from frontend.ui_web.reply_etag import reply_etag


def _cache_store_catalog(result: dict[str, Any], account: str = "") -> dict[str, Any]:
    """ADR 0003 phase 6: keep the last good catalog in ducky.db so the Store tab
    opens offline and after a WebView profile wipe (localStorage used to hold a
    copy without icons).

    Keyed by ``account``: the catalog carries the signed-in account's private
    items, so another account's copy is dropped, never served.
    """
    result["account"] = account
    try:
        from backend.store.repos import kv
        from backend.store.switch import use_db

        if not use_db("cache_docs"):
            return result
        cached = kv.get_doc("cache_docs", "store_catalog")
        if result.get("ok") and result.get("items"):
            # Every window polls every 10 minutes and nearly always gets the same
            # ~250 KB catalog back; only a changed one is worth a write.
            if not (isinstance(cached, dict) and cached.get("catalog") == result):
                kv.set_doc("cache_docs", "store_catalog", {"saved_at": _pa.time.time(), "catalog": result})
            return result
        if isinstance(cached, dict) and isinstance(cached.get("catalog"), dict):
            if cached["catalog"].get("account") != account:
                kv.delete_doc("cache_docs", "store_catalog")
                return result
            stale = dict(cached["catalog"])
            stale["stale"] = True
            stale["stale_error"] = str(result.get("error") or "")
            stale["saved_at"] = cached.get("saved_at")
            return stale
    except Exception:  # noqa: BLE001
        pass
    return result


# How long a scope switch waits for the round that sends the old space's queued changes.
SWITCH_SEND_TIMEOUT_S = 30.0


def _folder_offer(plugin: str, space: str) -> bool:
    """The bar offers to copy ``plugin``'s Local folders into ``space`` (a project the team
    has no copy of yet, or a link made before folders could be shared)."""
    try:
        from backend.uefn_plugins import team_folders

        return any(o["space"] == space for o in team_folders.offers(plugin))
    except Exception:  # noqa: BLE001 — no offer then
        return False


def _send_before_leaving(plugin: str, leaving: dict[str, Any], target: str) -> int | None:
    """A switch away from a shared space sends that copy's queued changes first, up to
    :data:`SWITCH_SEND_TIMEOUT_S` (after the switch nothing would send them). Returns how
    many of this plugin's changes are still queued there; None when there was nothing to
    send or nothing could send it."""
    import threading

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


# Retry and Drop my change wait while a space's data is reset on the server: its copy
# stays as it is until the person picks Upload my copy or Clear my copy for all of it.
RESET_FIRST = "This space's data was reset on the server. Choose Upload my copy or Clear my copy first."


def _shared_scope_of(plugin: str) -> dict[str, Any]:
    """The shared copy ``plugin`` shows, for Retry and Drop my change (which wait while
    its space's data is reset on the server, whatever else the copy shows now)."""
    from backend.store.repos import plugin_data as repo
    from backend.uefn_plugins.scopes import active_scope

    scope = active_scope(plugin)
    if scope["kind"] != "shared":
        raise ValueError("This plugin's data isn't shared.")
    if repo.sync_get(scope["account"], scope["id"])["state"] == "reset":
        raise ValueError(RESET_FIRST)
    return scope


def _retry_held(plugin: str, key: str) -> dict[str, Any]:
    """Refused and blocked changes of ``plugin`` go back in the queue: all of them, blocked
    folder units too; or only ``key``'s, with the rows blocked in the same write group (they
    go again together), or the blocked folder unit ``key`` names (``<folder>/<unit>``)."""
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
    """This PC's refused or blocked change to one item goes: a never-sent item is just
    removed, an item the team has comes back on the next pull (the cursor goes back to its
    rev). Only that change: an edit made since, or a change being sent, stays."""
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


class PanelApiStoreMixin:
    def duckyos_login(self, base_url: str = "", email: str = "", password: str = "") -> dict[str, Any]:
        """Start browser-based login (email/password args ignored — kept for API compat)."""
        from frontend.duckyos_account import DuckyOSAccountError, start_browser_login

        _ = email, password
        try:
            return start_browser_login(str(base_url or ""))
        except DuckyOSAccountError as exc:
            return {"ok": False, "error": exc.message, "code": exc.code, "logged_in": False}
        except Exception as exc:
            return {"ok": False, "error": str(exc), "code": "error", "logged_in": False}

    def duckyos_cancel_login(self) -> dict[str, Any]:
        from frontend.duckyos_account import cancel_browser_login

        return cancel_browser_login()

    def duckyos_list_pcs(self) -> dict[str, Any]:
        from frontend.duckyos_account import DuckyOSAccountError, list_account_pcs

        try:
            return list_account_pcs()
        except DuckyOSAccountError as exc:
            return {"ok": False, "error": exc.message, "code": exc.code, "devices": []}
        except Exception as exc:
            return {"ok": False, "error": str(exc), "code": "error", "devices": []}

    def duckyos_revoke_pc(self, key_id: str = "") -> dict[str, Any]:
        from frontend.duckyos_account import DuckyOSAccountError, revoke_account_pc

        try:
            return revoke_account_pc(str(key_id or ""))
        except DuckyOSAccountError as exc:
            return {"ok": False, "error": exc.message, "code": exc.code, "logged_in": False}
        except Exception as exc:
            return {"ok": False, "error": str(exc), "code": "error", "logged_in": False}

    def duckyos_open_site(self, path: str = "/") -> dict[str, Any]:
        """Open a path of the signed-in account's website in the browser."""
        from frontend.duckyos_account import DuckyOSAccountError, open_site_path

        try:
            return open_site_path(str(path or "/"))
        except DuckyOSAccountError as exc:
            return {"ok": False, "error": exc.message, "code": exc.code}
        except Exception as exc:
            return {"ok": False, "error": str(exc), "code": "error"}

    def duckyos_store_catalog(self, etag: str = "") -> dict[str, Any]:
        """The Store catalog with its ``etag``. A caller that passes the etag of the copy it
        holds gets ``{"ok": true, "unchanged": true, "etag": ...}`` while nothing changed: the
        catalog carries every icon (~230 KB), and the badge re-read it every 10 minutes."""
        # Store is core — never gated by the Account plugin.
        from frontend.duckyos_account import DuckyOSAccountError, account_key, store_catalog

        account = account_key()
        try:
            result = store_catalog()
        except DuckyOSAccountError as exc:
            result = {"ok": False, "error": exc.message, "code": exc.code, "items": []}
        except Exception as exc:
            result = {"ok": False, "error": str(exc), "code": "error", "items": []}
        if account_key() != account:
            # Signed in/out mid-fetch: this copy belongs to the previous account.
            account = account_key()
            result = {"ok": False, "error": "Account changed", "code": "account_changed", "items": []}
        result = _cache_store_catalog(result, account)
        if not isinstance(result, dict) or result.get("ok") is False:
            return result
        tag = reply_etag(_encode_reply({**result, "etag": None}))
        if etag and etag == tag:
            return {"ok": True, "unchanged": True, "etag": tag, "account": result.get("account")}
        return {**result, "etag": tag}

    def ensure_starter_llm_gateways(self, force: bool = False, ids: list | None = None) -> dict[str, Any]:
        """The starter bundle; ``ids`` = only these of it (setup's ticked plugins), None = all."""
        from frontend.starter_llm_gateways import ensure_popular_plugins

        slugs = None if ids is None else [str(i) for i in ids if str(i or "").strip()]

        def _progress(payload: dict[str, Any]) -> None:
            self._push_panel(payload)
            if payload.get("setup_phase") in ("installed", "skipped"):
                self._push_panel({"type": "uefn_plugins_changed"})

        try:
            result = ensure_popular_plugins(force=bool(force), on_progress=_progress, slugs=slugs)
            if result.get("installed"):
                self._push_panel({"type": "uefn_plugins_changed"})
            return result
        except Exception as exc:
            return {
                "ok": False,
                "first_run": False,
                "error": str(exc),
                "installed": [],
                "skipped": [],
                "errors": [],
            }

    def list_uefn_plugins(self) -> dict[str, Any]:
        try:
            from backend.uefn_plugins.store import list_uefn_plugins

            plugins = list_uefn_plugins()
            # The Store list never reads workflow nodes/templates (86% of a 752 KB list):
            # counts here; the catalog and template APIs serve the rows themselves.
            for row in plugins:
                autos = (row.get("contributes") or {}).get("automations")
                if isinstance(autos, dict):
                    row["contributes"] = {
                        **row["contributes"],
                        "automations": {k: len(v) if isinstance(v, (list, dict)) else v for k, v in autos.items()},
                    }
            return {"ok": True, "plugins": plugins}
        except Exception as exc:
            return {"ok": False, "error": str(exc), "plugins": []}

    # --- host data service: panels' data.* / files.* / scope.get

    def plugin_data(self, plugin_id: str, op: str, params: dict | None = None) -> dict[str, Any]:
        from backend.uefn_plugins.scopes import LockedOut, ReadOnlyScope, panel_call

        try:
            return panel_call(str(plugin_id or ""), str(op or ""), dict(params or {}))
        except LockedOut as exc:
            # Someone else holds the item: the panel's bar offers Ask to release.
            return {"ok": False, "error": str(exc), "code": "locked", "lock": dict(exc.lock)}
        except ReadOnlyScope as exc:
            return {"ok": False, "error": str(exc), "code": "read_only"}
        except Exception as exc:
            return {"ok": False, "error": str(exc)}

    # -- live editing on a team copy (backend.uefn_plugins.live)

    def plugin_live_join(self, plugin_id: str, room: str = "") -> dict[str, Any]:
        """Start live (no room: a teammate's group, else this PC's own) or Join a group from a
        plugin: this PC goes live on its team copy, every plugin with it, and goes back in
        after a restart until Leave. A room of the plugin's own is for it alone."""
        from backend.uefn_plugins import live

        pid, room = str(plugin_id or ""), str(room or "")
        out = live.join(pid, room)
        team = live.team_of(pid)
        if out.get("ok") and team is not None and (not room or room.startswith(live.HOST_PREFIX)):
            live.remember_team(*team, room or live.START)
        return out

    def plugin_live_leave(self, plugin_id: str) -> dict[str, Any]:
        """Leave from a plugin: this PC leaves its team copy's group (a room of the plugin's
        own: only that)."""
        from backend.uefn_plugins import live

        return live.leave_live(str(plugin_id or ""))

    def live_overview(self) -> dict[str, Any]:
        """The title bar's Live menu: every team copy this PC has plugins on, who is live in
        which group of it, and where this PC is."""
        from backend.uefn_plugins import live

        try:
            return live.overview()
        except Exception as exc:
            return {"ok": False, "on": False, "teams": [], "error": str(exc)}

    def plugin_live_set_my_state(self, plugin_id: str, state: object = None) -> dict[str, Any]:
        """A panel sets this PC's live state in its plugin (a camera, a tool in hand)."""
        from backend.uefn_plugins import live

        return live.set_my_state(str(plugin_id or ""), state)

    def plugin_live_share(self, plugin_id: str, key: str, value: object = None) -> dict[str, Any]:
        """A panel sets the group's value of one of its components (through the leader)."""
        from backend.uefn_plugins import live

        return live.share(str(plugin_id or ""), str(key or ""), value)

    def plugin_live_shared(self, plugin_id: str) -> dict[str, Any]:
        """The group's values of the plugin's components now (a page that just loaded)."""
        from backend.uefn_plugins import live

        return {"ok": True, "values": live.shared(str(plugin_id or ""))}

    def plugin_live_member_states(self, plugin_id: str) -> dict[str, Any]:
        """Every groupmate's live state in the plugin (a page that just loaded)."""
        from backend.uefn_plugins import live

        return {"ok": True, "states": live.member_states(str(plugin_id or ""))}

    def plugin_live_status(self, plugin_id: str) -> dict[str, Any]:
        from backend.uefn_plugins import live

        return live.status(str(plugin_id or ""))

    def plugin_team_overview(self, space: str = "", etag: str = "") -> dict[str, Any]:
        """The Team modal: one team copy and every plugin on it (:func:`spaces.team_overview`).

        The reply carries ``etag``; a caller that passes the one it holds gets
        ``{ok, unchanged, etag}`` while nothing changed (most reads are repeats)."""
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

    def plugin_scope_set_all(self, scope_id: str) -> dict[str, Any]:
        """The one switch of the whole app: every plugin that can share (enabled, linked, with
        or without data yet), Workflows and General storage show Local or one team, and the
        app copy (:func:`scopes.app_copy`) says which, so a plugin enabled later joins it.
        Each goes through :meth:`_scope_set_one`, so it leaves its old team's live group at
        once. A plugin whose folders need a first share stays where it was, named in
        ``pending``, and its bar offers the copy; ``errors`` says what didn't switch."""
        out, _each = self._switch_everything(str(scope_id or ""))
        return out

    def _switch_everything(self, target: str) -> tuple[dict[str, Any], dict[str, dict[str, Any]]]:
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
            out = each[pid] = self._scope_set_one(pid, target, None)
            if out.get("needs") == "first_share":
                pending.append({"plugin": pid, **{k: out[k] for k in ("units", "note", "team") if k in out}})
                for folder in plugin_folders(pid):  # its bar offers "Copy Local into <team>"
                    folder_files.copy_put(account, target, pid, folder.id, "", offer=1)
            elif out.get("ok") is False:
                errors.append({"plugin": pid, "error": str(out.get("error") or "")})
            else:
                switched.append(pid)
        return {"ok": not errors, "switched": switched, "pending": pending, "errors": errors}, each

    def plugin_scope_set(self, plugin_id: str, scope_id: str, options: dict | None = None) -> dict[str, Any]:
        """Keep a plugin's data in Local or one shared space. Nothing moves: the plugin
        restarts on that scope's own copy, then its open panels reload (``switched``).
        Changes still queued for the space it leaves are sent first (up to 30 s);
        ``unsent`` is how many of them didn't go (they stay queued in that copy).

        A plugin that keeps its own folders: the old copy's changed units go out first,
        then the team's folder copy comes down while the plugin still reads its current one
        (a failed pull changes nothing). An empty team copy answers ``{ok: false, needs:
        "first_share", team, units, note}``: call again with the first share as the third
        argument, ``{units: [...]}`` (copied from Local and sent, then used) or
        ``{start_empty: true}`` (also accepted as ``{firstShare: {...}}``). The bar's "Copy
        Local into <team>" sends ``{pick: true}``: the answer asks which Local units to copy
        even when the team already has files, and the same call with the units copies them.
        A team that has no copy yet of a project opened since (its offer) goes through the
        switch too, even when the plugin is on that team already.

        The app is on one copy: a pick of another copy than the app's is the app-wide switch
        (:meth:`plugin_scope_set_all`), and this answers with this plugin's part of it."""
        from backend.uefn_plugins import scopes
        from backend.uefn_plugins.spaces import scope_status

        pid = str(plugin_id or "")
        target = str(scope_id or "")
        if target and target != scopes.app_copy() and scopes.account_id() != scopes.LOCAL:
            summary, each = self._switch_everything(target)
            if summary.get("error"):
                return summary
            # Already there, or a plugin that can't share: its status as it is now.
            own = each.get(pid) or {**scope_status(pid), "ok": True}
            return {**own, "switchedAll": summary.get("switched", []), "pendingAll": summary.get("pending", [])}
        return self._scope_set_one(pid, target, options)

    def _scope_set_one(self, pid: str, target: str, options: dict | None) -> dict[str, Any]:
        """One plugin onto ``target`` (:meth:`plugin_scope_set`'s steps), the app copy aside."""
        import threading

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

            live.scope_switched(pid)  # out of the old team's live group now, not on the next roster
        except Exception:  # noqa: BLE001 — its next status read leaves it
            pass
        if unsent is not None:
            out = {**out, "unsent": unsent, "unsentLabel": str(leaving["label"])}
        # Its bar reads the new scope; its panels start over with the "switched" push below.
        self._push_panel({"type": "plugin_scope_changed", "plugins": [pid], "status": True})
        sync_active(pid, force=True, on_done=self._scope_synced)
        if out.get("scope", {}).get("spaceId", "") == ("" if before == "personal" else before) and not (
                folders and folders.get("changed")):
            return out  # same copy as before: nothing to restart

        def _restart() -> None:
            # Backend state (caches, threads, loaded docs) belongs to the old copy:
            # unload and register again, never a full plugin reload.
            try:
                from backend.uefn_plugins.plugin_host.lifecycle import reload_single_plugin

                reload_single_plugin(pid)
            except Exception:
                pass
            self._push_panel({"type": "plugin_scope_changed", "plugins": [pid], "switched": True})

        threading.Thread(target=_restart, name="plugin-scope-restart", daemon=True).start()
        return out

    def plugin_scope_retry(self, plugin_id: str, key: str = "") -> dict[str, Any]:
        """Send a refused or blocked change again (every one without ``key``), then sync."""
        from backend.uefn_plugins.spaces import sync_active

        pid = str(plugin_id or "")
        try:
            out = _retry_held(pid, str(key or ""))
        except Exception as exc:
            return {"ok": False, "error": str(exc)}
        if out.get("ok"):
            self._push_panel({"type": "plugin_scope_changed", "plugins": [pid], "status": True})
            sync_active(pid, force=True, on_done=self._scope_synced)
        return out

    def plugin_scope_drop(self, plugin_id: str, kind: str, key: str) -> dict[str, Any]:
        """Drop this PC's refused or blocked change: the team's copy of the item comes back
        on the next pull."""
        from backend.uefn_plugins.spaces import sync_active

        pid = str(plugin_id or "")
        try:
            out = _drop_change(pid, str(kind or ""), str(key or ""))
        except Exception as exc:
            return {"ok": False, "error": str(exc)}
        if not out.get("ok"):
            return out
        self._push_panel({"type": "plugin_scope_changed", "plugins": [pid]})
        sync_active(pid, force=True, on_done=self._scope_synced)
        return out

    def space_reset_settle(self, space_id: str, action: str) -> dict[str, Any]:
        """A space whose data was reset on the server: Upload my copy (``upload``) or Clear
        my copy (``clear``), for this PC's whole copy of it (every plugin's, its workflows
        too), then a round. After a clear, the plugins showing that space restart on the
        copy pulled again, like after a switch."""
        import threading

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
        self._push_panel({"type": "plugin_scope_changed", "plugins": plugins})
        if WORKFLOW_DOCS in plugins:
            self._push_panel({"type": "graphs_changed"})
        sync_space(account_id(), space, force=True, on_done=self._scope_synced)
        if "cleared" not in out:
            return out

        def _restart() -> None:
            # Their backend state belongs to the copy that just went.
            from backend.store.repos import plugin_data as repo

            linked = sorted(p for p, s in repo.links(account_id()).items() if s == space)
            for pid in linked:
                try:
                    from backend.uefn_plugins.plugin_host.lifecycle import reload_single_plugin

                    reload_single_plugin(pid)
                except Exception:
                    pass
            self._push_panel({"type": "plugin_scope_changed", "plugins": linked, "switched": True})

        threading.Thread(target=_restart, name="space-reset-restart", daemon=True).start()
        return out

    # --- team copies (the new sync): the scope bar's drawer

    def plugin_scope_activity(self, plugin_id: str) -> dict[str, Any]:
        """The drawer's tables (people, locks, changes, conflicts, mode, head) with the rest
        of the status. A team space is looked at again right away (heads, presence)."""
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

    def _team_call(self, plugin_id: str, fn: Any, *args: Any, **kwargs: Any) -> dict[str, Any]:
        """One team call for the drawer: its answer, or ``{ok: false, error}``; the plugin's
        bar reads its status again after a change."""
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

    def plugin_scope_lock(self, plugin_id: str, unit: str, name: str = "") -> dict[str, Any]:
        """Lock a unit by hand (kept until released)."""
        from backend.uefn_plugins.spaces import team_lock

        return self._team_call(plugin_id, team_lock, str(unit or ""), "acquire", name=str(name or ""))

    def plugin_scope_unlock(self, plugin_id: str, unit: str) -> dict[str, Any]:
        from backend.uefn_plugins.spaces import team_lock

        return self._team_call(plugin_id, team_lock, str(unit or ""), "release")

    def plugin_scope_break(self, plugin_id: str, unit: str) -> dict[str, Any]:
        """Break someone's lock (owners and admins, or anyone once its lease ran out)."""
        from backend.uefn_plugins.spaces import team_lock

        return self._team_call(plugin_id, team_lock, str(unit or ""), "break")

    def plugin_scope_ask(self, plugin_id: str, unit: str) -> dict[str, Any]:
        """Ask the holder to release a unit."""
        from backend.uefn_plugins.spaces import team_lock

        return self._team_call(plugin_id, team_lock, str(unit or ""), "ask")

    def plugin_scope_resolve(self, plugin_id: str, kind: str, key: str, choice: str) -> dict[str, Any]:
        """Settle a conflict: mine, theirs, or compare (``diff``, nothing changes). A folder
        unit (kind ``tree``, key ``<folder>/<unit>``): also both (Keep both), and for one
        changed here while someone else holds it keep_copy (Keep mine as a copy) or discard
        (Discard mine)."""
        from backend.uefn_plugins.spaces import team_resolve

        return self._team_call(plugin_id, team_resolve, str(kind or ""), str(key or ""), str(choice or ""))

    def plugin_scope_restore(self, plugin_id: str, request: dict | None = None) -> dict[str, Any]:
        """A new changeset on the server: ``items`` (kind, key, seq) back to that version,
        the plugin as of ``toSeq``, or changeset ``undoSeq`` undone. ``skipped``: items
        whose version is no longer kept."""
        from backend.uefn_plugins.spaces import team_restore

        req = dict(request or {})
        to_seq = req.get("toSeq")
        return self._team_call(plugin_id, team_restore, items=list(req.get("items") or []) or None,
                               to_seq=int(to_seq) if to_seq is not None else None,
                               undo_seq=int(req.get("undoSeq") or 0) or None, message=str(req.get("message") or ""))

    def plugin_scope_history(self, plugin_id: str, request: dict | None = None) -> dict[str, Any]:
        """Changesets newest first, or one item's versions (``kind`` + ``key``), before ``before``."""
        from backend.uefn_plugins.spaces import team_history

        req = dict(request or {})
        return self._team_call(plugin_id, team_history, kind=str(req.get("kind") or ""), key=str(req.get("key") or ""),
                               before=int(req.get("before") or 0) or None, limit=int(req.get("limit") or 50))

    def plugin_scope_mode(self, plugin_id: str, mode: str) -> dict[str, Any]:
        """Auto (rounds push and pull by themselves) or Manual (only Push and Pull do)."""
        from backend.uefn_plugins.spaces import team_mode

        out = self._team_call(plugin_id, team_mode, str(mode or ""))
        if out.get("ok"):
            self._push_panel({"type": "plugin_scope_changed", "plugins": [str(plugin_id or "")], "status": True})
        return out

    def plugin_scope_push(self, plugin_id: str, message: str = "") -> dict[str, Any]:
        """Send this PC's changes now (Manual mode's Push), with an optional message."""
        from backend.uefn_plugins.spaces import team_sync

        return self._team_call(plugin_id, team_sync, push=True, message=str(message or ""), on_done=self._scope_synced)

    def plugin_scope_pull(self, plugin_id: str, kind: str = "", key: str = "") -> dict[str, Any]:
        """Bring everyone's changes now (Pull, Update now); with ``kind`` + ``key``, that
        incoming item is downloaded again first."""
        from backend.uefn_plugins.spaces import team_sync

        return self._team_call(plugin_id, team_sync, pull=True, kind=str(kind or ""), key=str(key or ""),
                               on_done=self._scope_synced)

    def plugin_scope_save_unsent(self, plugin_id: str, action: str = "save") -> dict[str, Any]:
        """Lost access: copy this PC's changes to the space that never went out into Local
        (``save``), or let them go with the copy (``discard``)."""
        from backend.uefn_plugins.spaces import save_unsent

        return self._team_call(plugin_id, save_unsent, str(action or "save"))

    def _scope_synced(self, result: dict[str, Any]) -> None:
        from backend.uefn_plugins.sync_scheduler import synced_event

        self._push_panel(synced_event(result))

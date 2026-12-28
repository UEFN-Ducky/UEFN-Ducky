"""Appearance, keys, Discord, coding agents, plans, memory, models. Mixin for PanelApi — methods stay on the PyWebView JS object."""

from __future__ import annotations

import logging
import os
from typing import Any, Callable

from frontend.ui_web.gateway_accounts_changed import accounts_changed as _accounts_changed  # noqa: E402

_log = logging.getLogger(__name__)


def accounts_call(fn: Callable[[str], Any], provider: str, changed: Any = None) -> dict[str, Any]:
    """One accounts RPC: ``{ok: True, **result}`` or ``{ok: False, error}``. ``changed`` (the API): it changed accounts."""
    p = str(provider or "").strip().lower()
    if not p:
        return {"ok": False, "error": "provider required"}
    try:
        out = fn(p)
    except (KeyError, ValueError, OSError) as exc:
        return {"ok": False, "error": str(exc.args[0] if exc.args else exc)}
    done = {"ok": True, **(out if isinstance(out, dict) else {})}
    return done if changed is None else _accounts_changed(changed, done, p)


class PanelApiSettingsMixin:
    def get_key_status(self) -> dict[str, bool]:
        """Key/gateway readiness — never sync-wait on plugin register().

        Feeds LLMs → Providers and the Default Model catalog. A hung register()
        used to pin this RPC and starve Appearance / create-conversation.
        """
        from backend.agent.providers import builtin_providers
        from backend.agent.secrets import has_key
        from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded_async, plugins_ready
        from backend.uefn_plugins.plugin_host.ui_registry import get_contributions, get_ui_contributions

        # Built-in providers always available (no plugin wait). Gateways come from the one
        # contributions snapshot below: all_providers() built (and sync-loaded) another.
        status: dict[str, bool] = {p: has_key(p) for p in builtin_providers()}
        status["cursor"] = has_key("cursor")

        if not plugins_ready():
            ensure_plugins_loaded_async(on_done=self._notify_plugins_ready)
            # plugin.json llm_providers land before register(); use them so
            # gateways appear while backends finish. Skip factory lookup.
            # Do not wait on plugins_ui_ready — a just-installed gateway must
            # count as soon as its row is in the registry (no app restart).
            for row in get_ui_contributions().get("llm_providers") or []:
                if not isinstance(row, dict):
                    continue
                pid = str(row.get("id") or "").strip().lower()
                for key in (
                    str(row.get("secret_key") or "").strip(),
                    pid,
                ):
                    if key:
                        status[key] = has_key(key)
                if pid and str(row.get("kind") or "").strip().lower() == "url":
                    status[pid] = True
                    sk = str(row.get("secret_key") or "").strip()
                    if sk:
                        status[sk] = True
            return status

        # Include every enabled gateway secret_key (and provider id) so saved keys
        # still show after a Store Update even if factory registration races.
        from backend.uefn_plugins.plugin_host.gateways import resolve_gateway_credential

        # One snapshot for every row: each get_contributions() rebuilds every plugin's
        # contributions, and resolving a keyless gateway without its row did that again.
        for row in get_contributions().get("llm_providers") or []:
            if not isinstance(row, dict):
                continue
            pid = str(row.get("id") or "").strip().lower()
            for key in (
                str(row.get("secret_key") or "").strip(),
                pid,
            ):
                if key:
                    status[key] = has_key(key)
            if not pid:
                continue
            cred = ""
            try:
                cred = resolve_gateway_credential(pid, row=row)
            except Exception:
                cred = ""
            kind = str(row.get("kind") or "").strip().lower()
            # URL gateways work with default localhost. Hosted providers with
            # normalize_secret (UEFN Ducky) are ready only when that secret resolves.
            if cred or kind == "url":
                status[pid] = True
                sk = str(row.get("secret_key") or "").strip()
                if sk:
                    status[sk] = True
        return status

    def has_any_api_key(self) -> bool:
        # Same readiness as Settings → LLMs (contributed gateways + keys),
        # not factory-only all_providers() — that stayed empty until restart.
        return any(self.get_key_status().values())

    # --- Discord group chat (Store plugin owns implementation) -----------------
    # Temporary shims: host React still calls discord_*; logic lives in
    # uefn-plugin-discord via api.register_panel_rpc. Removed once UI is Phase-2 HTML.

    def _discord_plugin_call(self, method: str, **params: Any) -> dict[str, Any]:
        from backend.uefn_plugins.plugin_host.lifecycle import is_plugin_enabled

        if not is_plugin_enabled("discord"):
            return {
                "ok": False,
                "plugin_disabled": True,
                "bots": [],
                "groups": [],
                "configured": False,
                "error": "Discord plugin is disabled — enable it in Settings → Store",
            }
        result = self.plugin_call("discord", method, params)
        if not isinstance(result, dict):
            return {"ok": False, "error": str(result), "bots": [], "groups": [], "configured": False}
        if result.get("ok") is not False:
            return result
        err = str(result.get("error") or "")
        # register() skipped panel RPCs or race — call handlers in-process.
        if "Unknown panel RPC" in err:
            try:
                return self._discord_panel_rpc_fallback(method, params)
            except Exception as exc:
                return {
                    "ok": False,
                    "error": str(exc),
                    "bots": [],
                    "groups": [],
                    "configured": False,
                }
        return result

    def _discord_panel_rpc_fallback(
        self, method: str, params: dict[str, Any] | None = None
    ) -> dict[str, Any]:
        """Invoke uefn-plugin-discord panel_rpc handlers without host registry."""
        import importlib

        mod = _pa.sys.modules.get("uefn_plugin_discord")
        if mod is None:
            # Prefer AppData package already on sys.path via host import.
            try:
                mod = importlib.import_module("uefn_plugin_discord")
            except Exception:
                from backend.uefn_plugins.store import plugin_dir

                root = plugin_dir("discord")
                init_py = root / "backend" / "__init__.py"
                if not init_py.is_file():
                    raise FileNotFoundError("Discord plugin package not installed")
                from backend.uefn_plugins.plugin_host.backends import _import_backend

                mod = _import_backend("discord", root, "backend")
                if mod is None:
                    raise RuntimeError("Discord plugin backend failed to import")
        panel = importlib.import_module("uefn_plugin_discord.panel_rpc")
        fn = getattr(panel, str(method or "").strip(), None)
        if not callable(fn):
            raise ValueError(f"Unknown Discord panel RPC: {method}")
        out = fn(**dict(params or {}))
        return out if isinstance(out, dict) else {"ok": True, "result": out}

    def discord_list_bots(self) -> dict[str, Any]:
        return self._discord_plugin_call("list_bots")

    def discord_list_channels(self, bot_id: str = "") -> dict[str, Any]:
        return self._discord_plugin_call("list_channels", bot_id=str(bot_id or ""))

    def discord_list_members(self, bot_id: str = "") -> dict[str, Any]:
        """Server member sidebar — gateway cache when warm, else REST fallback."""
        return self._discord_plugin_call("list_members", bot_id=str(bot_id or ""))

    def list_coding_agents(self) -> dict[str, Any]:
        from backend.agent.coding_agents import detect_all

        # Cache / stubs only — CLI probes run on a worker (see detect_all).
        return detect_all()

    def set_conversation_coding_agent(
        self, conv_id: str, coding_agent: str, model: str = "", provider: str = ""
    ) -> dict[str, Any]:
        from backend.agent.coding_agents.base import normalize_coding_agent

        conv = _pa.load_conversation(conv_id)
        if not conv:
            return {"ok": False, "error": "conversation not found"}
        conv.coding_agent = normalize_coding_agent(coding_agent)
        # Always persist the requested model string (including empty) so switching
        # agents clears a prior chat model instead of leaking it.
        conv.model = (model or "").strip()
        if provider.strip():
            conv.provider = provider.strip()
        elif conv.coding_agent != "ducky":
            conv.provider = ""
        _pa.save_conversation(conv)
        _pa.notify_chats_changed(conv.id, conv.title, conv.folder_id, push=self._push, open_tab=False)
        if conv.model:
            from frontend.ui_web.agent_turns.pending import release_held_for_model

            release_held_for_model(conv.id)
        return {
            "ok": True,
            "coding_agent": conv.coding_agent,
            "model": conv.model or "",
            "provider": conv.provider or "",
        }

    def adopt_default_model(self, conv_id: str, keep_agent: bool = False) -> dict[str, Any]:
        """A Ducky chat with no model takes the Default Model (agent and model), the way a new
        chat does, else a gateway's fallback model. With neither,
        the person picks one in the composer, and messages sent meanwhile run then (held).
        keep_agent: a branded chat that stays on Ducky's own agent never takes a coding-agent
        default, as when it was created."""
        from frontend.favorite_models import chat_model_choice
        from frontend.ui_web.agent_turns.pending import held_for_model, release_held_for_model

        conv = _pa.load_conversation(conv_id)
        if not conv:
            return {"ok": False, "error": "conversation not found"}
        current = {"ok": True, "coding_agent": conv.coding_agent or "ducky", "model": conv.model or "",
                   "provider": conv.provider or ""}
        if (conv.model or "").strip() or (conv.coding_agent or "ducky") != "ducky" or conv.is_group:
            if (conv.model or "").strip():
                release_held_for_model(conv.id)
            return current
        choice, error = chat_model_choice(_pa.PanelSettings.load(), keep_agent)
        if choice is None:
            return {"ok": False, "error": error, "held": held_for_model(conv.id)}
        agent, model = choice.coding_agent, choice.model
        conv.coding_agent, conv.model = agent, model
        conv.provider = choice.provider or ("" if agent != "ducky" else conv.provider)
        _pa.save_conversation(conv)
        _pa.notify_chats_changed(conv.id, conv.title, conv.folder_id, push=self._push, open_tab=False)
        release_held_for_model(conv.id)
        return {"ok": True, "coding_agent": agent, "model": model, "provider": conv.provider or ""}

    def set_conversation_thinking_effort(self, conv_id: str, effort: str = "off") -> dict[str, Any]:
        import time

        from backend.agent.thinking_effort import normalize_thinking_effort

        conv = _pa.load_conversation(conv_id)
        if not conv:
            return {"ok": False, "error": "conversation not found"}
        conv.thinking_effort = normalize_thinking_effort(effort)
        conv.settings_edited = time.time()  # a turn that runs now would save the old level back
        _pa.save_conversation(conv)
        return {"ok": True, "thinking_effort": conv.thinking_effort}

    def detect_coding_agent_cli(self, agent_id: str) -> dict[str, Any]:
        from backend.agent.coding_agents.base import (
            coding_agent_plugin_id,
            get_adapter,
            invalidate_detect_cache,
            normalize_coding_agent,
        )
        from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded
        from backend.uefn_plugins.plugin_host.lifecycle import reload_single_plugin, wait_plugin_toggles

        aid = normalize_coding_agent(agent_id)
        if aid == "ducky":
            return {"ok": True, "id": "ducky", "available": True, "status": "Embedded agent", "cli_path": ""}
        # Bound wait — a hung register() must not pin the panel HTTP connection.
        if not ensure_plugins_loaded(timeout=5.0):
            return {
                "ok": False,
                "error": "Plugins still loading — try Detect again in a moment.",
                "id": aid,
                "available": False,
                "status": "Plugins loading",
            }
        invalidate_detect_cache()
        adapter = get_adapter(aid)
        if adapter is None and aid not in self._coding_agent_reload_tried:
            # Last-resort repair, once per agent per session: reload only the plugin that adds
            # this agent. A full reload re-registered all 28 plugins (~2.6 s) for every agent
            # checked, also ones whose plugin isn't installed (Oct 30 2026: 3 passes in 21 s
            # while the window hung).
            self._coding_agent_reload_tried.add(aid)
            pid = coding_agent_plugin_id(aid)
            if pid:
                try:
                    reload_single_plugin(pid)
                    wait_plugin_toggles(timeout=15.0)
                    invalidate_detect_cache()
                except Exception:
                    pass
            adapter = get_adapter(aid)
        if adapter is None:
            return {
                "ok": False,
                "error": (
                    f"Backend for {aid} is not loaded. Update Ducky to 1.0.527+, "
                    "fully quit and restart, then Detect again."
                ),
                "id": aid,
                "available": False,
                "status": "Backend not loaded",
            }
        info = adapter.detect(_pa.PanelSettings.load())
        return {"ok": True, **info.to_dict()}

    def coding_agent_login(self, agent_id: str) -> dict[str, Any]:
        """Start the gateway's CLI login from Settings (modal + listed terminal tab)."""
        from backend.agent.coding_agents.base import invalidate_detect_cache, normalize_coding_agent
        from backend.agent.coding_agents.settings_helpers import coding_agent_cfg
        from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration
        from frontend.ui_web.agent_turns.push import get_panel_push

        aid = normalize_coding_agent(agent_id)
        if not ensure_plugins_loaded(timeout=5.0):
            return {"ok": False, "error": "Plugins still loading — try again in a moment."}
        login = (get_coding_agent_registration(aid) or {}).get("login")
        if not callable(login):
            return {"ok": False, "error": f"{aid} has no login flow."}
        settings = _pa.PanelSettings.load()
        try:
            result = login(
                cwd=(settings.uefn_project_root or "").strip(),
                cli_path=str(coding_agent_cfg(settings, aid).get("cli_path") or ""),
                push=get_panel_push(),
            )
        except Exception as exc:  # noqa: BLE001 - surface to the Settings row
            return {"ok": False, "error": str(exc)}
        invalidate_detect_cache()
        return result if isinstance(result, dict) else {"ok": bool(result)}

    def coding_agent_login_submit(self, agent_id: str, code: str) -> dict[str, Any]:
        """Paste the CLI login code into the hidden auth process (Settings modal)."""
        from backend.agent.coding_agents.base import (
            invalidate_detect_cache,
            kick_detect_refresh,
            normalize_coding_agent,
        )
        from backend.agent.coding_agents.settings_helpers import coding_agent_cfg
        from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration

        aid = normalize_coding_agent(agent_id)
        if not ensure_plugins_loaded(timeout=5.0):
            return {"ok": False, "error": "Plugins still loading — try again in a moment."}
        submit = (get_coding_agent_registration(aid) or {}).get("login_submit")
        if not callable(submit):
            return {"ok": False, "error": f"{aid} has no in-app login submit."}
        settings = _pa.PanelSettings.load()
        try:
            result = submit(
                code=str(code or ""),
                cwd=(settings.uefn_project_root or "").strip(),
                cli_path=str(coding_agent_cfg(settings, aid).get("cli_path") or ""),
            )
        except Exception as exc:  # noqa: BLE001 - surface to the Settings modal
            return {"ok": False, "error": str(exc)}
        if not isinstance(result, dict):
            result = {"ok": bool(result)}
        if result.get("logged_in"):
            invalidate_detect_cache()
            kick_detect_refresh()
        return result

    def coding_agent_login_status(self, agent_id: str) -> dict[str, Any]:
        """Poll the hidden login process for the auth URL / logged-in flag."""
        from backend.agent.coding_agents.base import (
            invalidate_detect_cache,
            kick_detect_refresh,
            normalize_coding_agent,
        )
        from backend.agent.coding_agents.settings_helpers import coding_agent_cfg
        from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration

        aid = normalize_coding_agent(agent_id)
        if not ensure_plugins_loaded(timeout=5.0):
            return {"ok": False, "error": "Plugins still loading — try again in a moment."}
        status = (get_coding_agent_registration(aid) or {}).get("login_status")
        if not callable(status):
            return {"ok": True, "logged_in": False}
        settings = _pa.PanelSettings.load()
        try:
            result = status(
                cwd=(settings.uefn_project_root or "").strip(),
                cli_path=str(coding_agent_cfg(settings, aid).get("cli_path") or ""),
            )
        except Exception as exc:  # noqa: BLE001 - surface to the Settings modal
            return {"ok": False, "error": str(exc)}
        if not isinstance(result, dict):
            result = {"ok": bool(result), "logged_in": False}
        if result.get("logged_in"):
            invalidate_detect_cache()
            kick_detect_refresh()
            try:
                from frontend import usage_stats

                usage_stats.login(aid, ok=True)
            except Exception:
                pass
        elif result.get("ok") is False:
            try:
                from frontend import usage_stats

                usage_stats.login(aid, ok=False, reason="auth")
            except Exception:
                pass
        return result

    def usage_track(self, name: str, props: dict[str, Any] | None = None) -> bool:
        """The panel UI reports a tab opened or a setup step; names outside the UI list are refused."""
        try:
            from frontend import usage_stats

            return bool(usage_stats.ui_track(str(name or ""), props if isinstance(props, dict) else None))
        except Exception:
            return False

    def coding_agent_login_cancel(self, agent_id: str) -> dict[str, Any]:
        """Destroy the login terminal tab when the Settings modal is cancelled."""
        from backend.agent.coding_agents.base import normalize_coding_agent
        from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration

        aid = normalize_coding_agent(agent_id)
        if not ensure_plugins_loaded(timeout=5.0):
            return {"ok": False, "error": "Plugins still loading — try again in a moment."}
        cancel = (get_coding_agent_registration(aid) or {}).get("login_cancel")
        if not callable(cancel):
            return {"ok": True, "cancelled": True}
        try:
            result = cancel()
        except Exception as exc:  # noqa: BLE001 - surface to the Settings modal
            return {"ok": False, "error": str(exc)}
        return result if isinstance(result, dict) else {"ok": True, "cancelled": True}

    def coding_agent_logout(self, agent_id: str) -> dict[str, Any]:
        """Sign the gateway's CLI out from Settings so the user can re-test login."""
        from backend.agent.coding_agents.base import invalidate_detect_cache, normalize_coding_agent
        from backend.agent.coding_agents.settings_helpers import coding_agent_cfg
        from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration

        aid = normalize_coding_agent(agent_id)
        if not ensure_plugins_loaded(timeout=5.0):
            return {"ok": False, "error": "Plugins still loading — try again in a moment."}
        logout = (get_coding_agent_registration(aid) or {}).get("logout")
        if not callable(logout):
            return {"ok": False, "error": f"{aid} has no logout flow."}
        settings = _pa.PanelSettings.load()
        try:
            result = logout(
                cwd=(settings.uefn_project_root or "").strip(),
                cli_path=str(coding_agent_cfg(settings, aid).get("cli_path") or ""),
            )
        except Exception as exc:  # noqa: BLE001 - surface to the Settings row
            return {"ok": False, "error": str(exc)}
        invalidate_detect_cache()
        from backend.agent.coding_agents.base import kick_detect_refresh

        kick_detect_refresh()
        return _accounts_changed(self, result if isinstance(result, dict) else {"ok": bool(result)}, aid)

    # --- Accounts per gateway (API keys or CLI logins), backend.agent.accounts ---

    def list_gateway_accounts(self, provider: str) -> dict[str, Any]:
        from backend.agent import accounts

        def rows(p: str) -> dict[str, Any]:
            listed = accounts.list_accounts(p)
            logins = [a["id"] for a in listed if a["kind"] == "login"]
            status = accounts.login_statuses(p, logins) if logins else {}
            for a in listed:
                if a["kind"] == "login":
                    a["status"] = status.get(a["id"])  # None: still asking the CLI
                else:
                    a["has_key"] = bool(accounts.account_key(p, a["id"]))
            return {"accounts": listed, "auto_switch": accounts.auto_switch_enabled(p),
                    "default": next((a["id"] for a in listed if a["active"]), "")}

        return accounts_call(rows, provider)

    def gateway_account_usage(self, provider: str, account_id: str, refresh: bool = False) -> dict[str, Any]:
        """``{ok, windows, notice?}``: how much one account has left. Never raises."""
        from backend.agent.model_fetch import fetch_account_usage

        try:
            return accounts_call(lambda p: fetch_account_usage(p, str(account_id or ""), force=bool(refresh)), provider)
        except Exception as exc:
            return {"ok": False, "error": str(exc)}

    def add_gateway_account(self, provider: str, label: str = "", kind: str = "key") -> dict[str, Any]:
        from backend.agent import accounts

        return accounts_call(lambda p: {"id": accounts.add_account(p, label, kind)}, provider, self)

    def rename_gateway_account(self, provider: str, account: str, label: str) -> dict[str, Any]:
        from backend.agent import accounts

        return accounts_call(lambda p: accounts.rename_account(p, account, label), provider, self)

    def remove_gateway_account(self, provider: str, account: str) -> dict[str, Any]:
        from backend.agent import accounts

        return accounts_call(lambda p: accounts.remove_account(p, account), provider, self)

    def reorder_gateway_accounts(self, provider: str, ids: list[str] | None = None) -> dict[str, Any]:
        from backend.agent import accounts

        return accounts_call(lambda p: accounts.reorder_accounts(p, [str(i) for i in ids or ()]), provider, self)

    def set_gateway_account(self, provider: str, account: str) -> dict[str, Any]:
        """The model picker's account switch: later turns run as this account."""
        from backend.agent import accounts

        return accounts_call(lambda p: accounts.set_active_account(p, account), provider, self)

    def set_chat_account(self, conv_id: str, provider: str, account_id: str = "") -> dict[str, Any]:
        """The model picker in a chat: this chat runs as ``account_id`` ("" = the default)."""
        from backend.agent import accounts

        return accounts_call(lambda p: accounts.set_chat_account(p, str(conv_id or ""), str(account_id or "")), provider)

    def get_chat_account(self, conv_id: str, provider: str) -> dict[str, Any]:
        """``{account, label, follows_default}``: the account this chat runs as."""
        from backend.agent import accounts

        def get(p: str) -> dict[str, Any]:
            mine = accounts.chat_account(p, str(conv_id or ""))
            account = mine or accounts.active_account(p)
            label = next((a["label"] for a in accounts.list_accounts(p) if a["id"] == account), "No account")
            return {"account": account, "label": label, "follows_default": mine is None}

        return accounts_call(get, provider)

    def set_gateway_account_key(self, provider: str, account: str, key: str = "", base_url: str | None = None) -> dict[str, Any]:
        """``key`` "" keeps the saved key; ``base_url`` None keeps the saved URL, "" clears it."""
        from backend.agent import accounts

        return accounts_call(lambda p: accounts.save_key_account(p, account, str(key or ""), base_url), provider, self)

    def set_gateway_auto_switch(self, provider: str, on: bool = True) -> dict[str, Any]:
        from backend.agent import accounts

        return accounts_call(lambda p: accounts.set_auto_switch(p, bool(on)), provider)

    def login_gateway_account(self, provider: str, account: str, conv_id: str = "") -> dict[str, Any]:
        """Open a listed terminal tab running the gateway's ``account_login`` command."""
        from backend.agent import accounts

        def login(p: str) -> dict[str, Any]:
            cmd = accounts.account_login(p, account)
            if cmd.get("browser"):  # signing in hidden in the browser: the table polls the status
                return {"waiting": True, "message": cmd["message"]}
            if cmd.get("code_modal"):  # the table opens the link-and-code modal (coding_agent_login*)
                return {"code_modal": True}
            from frontend.ui_web.terminal import get_terminal_manager

            cwd = (_pa.PanelSettings.load().uefn_project_root or "").strip() or "."
            spawn = get_terminal_manager().spawn(
                cwd=cwd, title=f"Login: {p}", push_open=True, hidden=False, conv_id=conv_id,
                command=cmd["argv"], env_extra=cmd["env"], activate=False,
                shell="powershell" if os.name == "nt" else "bash",
            )
            return {"session_id": str(spawn.get("session_id") or spawn.get("id") or ""),
                    **({"ok": False, "error": spawn.get("error") or "terminal failed"} if not spawn.get("ok") else {})}

        return accounts_call(login, provider)

    def logout_gateway_account(self, provider: str, account: str) -> dict[str, Any]:
        from backend.agent import accounts

        return accounts_call(lambda p: accounts.account_logout(p, account), provider, self)

    def gateway_account_status(self, provider: str, account: str) -> dict[str, Any]:
        from backend.agent import accounts

        return accounts_call(lambda p: {"status": accounts.account_status(p, account)}, provider)

    def list_tasks(self) -> dict[str, Any]:
        from backend.agent.coding_agents.epic import list_tasks

        s = _pa.PanelSettings.load()
        return {"tasks": list_tasks(s.uefn_project_root)}

    def create_task(self, title: str, goal: str = "", conv_ids: list[str] | None = None) -> dict[str, Any]:
        from backend.agent.coding_agents.epic import create_task

        s = _pa.PanelSettings.load()
        return create_task(title, goal=goal, conv_ids=conv_ids, project_root=s.uefn_project_root)

    def team_keeper_status(self, chat_id: str) -> dict[str, Any]:
        """The team keeper's state for this lead's plan (the Plan bar's Keeper pill)."""
        from frontend.ui_web import team_keeper

        return team_keeper.status(chat_id)

    def get_plan(self, chat_id: str, project_root: str | None = None) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import (
            load_plan_view,
            outline_numbers,
            todo_progress,
            with_team_links,
        )

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        # The chat's open steps in its team's plan, else its own plan; archived personal
        # records remain history. Resolve only persisted node assignees, never reference prose.
        try:
            plan = load_plan_view(chat_id, project_root=root)
        except ValueError as exc:
            return {"ok": False, "plan": None, "error": str(exc)}
        except Exception:
            plan = None
        if plan is not None and not plan.get("assigned_from"):
            plan = with_team_links(plan, chat_id, project_root=root)
        outline = [
            {"n": lab, "id": n["id"], "content": n["content"], "status": n["status"]}
            for lab, n in outline_numbers((plan or {}).get("nodes"))
        ]
        return {"ok": True, "plan": plan, "progress": todo_progress(plan), "outline": outline}

    def list_plans(self) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import list_plans

        return {"ok": True, "plans": list_plans()}

    def delete_plan(self, chat_id: str, project_root: str | None = None) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import delete_plan

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            deleted = delete_plan(chat_id, project_root=root)
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        return {"ok": True, "deleted": deleted}

    def list_plan_templates(self) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import list_templates

        return {"ok": True, "templates": list_templates()}

    def get_plan_template(self, template_id: str) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import load_template, outline_numbers

        doc = load_template(template_id)
        if not doc:
            return {"ok": False, "error": "template not found"}
        outline = [{"n": lab, "id": n["id"], "content": n["content"]} for lab, n in outline_numbers(doc.get("nodes"))]
        return {"ok": True, "template": doc, "outline": outline}

    def create_plan_template(
        self,
        title: str,
        overview: str = "",
        body_markdown: str = "",
        nodes: list[dict[str, Any]] | None = None,
    ) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import create_template, outline_numbers

        try:
            doc = create_template(
                title=title,
                overview=overview,
                body_markdown=body_markdown,
                nodes=nodes,
            )
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        outline = [{"n": lab, "id": n["id"], "content": n["content"]} for lab, n in outline_numbers(doc.get("nodes"))]
        return {"ok": True, "template": doc, "outline": outline}

    def update_plan_template(
        self,
        template_id: str,
        title: str = "",
        overview: str = "",
        body_markdown: str = "",
        nodes: list[dict[str, Any]] | None = None,
    ) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import outline_numbers, update_template

        try:
            doc = update_template(
                template_id,
                title=title if title else None,
                overview=overview if overview else None,
                body_markdown=body_markdown if body_markdown else None,
                nodes=nodes,
            )
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        outline = [{"n": lab, "id": n["id"], "content": n["content"]} for lab, n in outline_numbers(doc.get("nodes"))]
        return {"ok": True, "template": doc, "outline": outline}

    def delete_plan_template(self, template_id: str) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import delete_template

        try:
            deleted = delete_template(template_id)
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        return {"ok": True, "deleted": deleted}

    def instantiate_plan_template(
        self,
        template_id: str,
        chat_id: str,
        project_root: str | None = None,
    ) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import (
            instantiate_template,
            outline_numbers,
            push_plan_updated,
            todo_progress,
        )

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            plan = instantiate_template(template_id, chat_id=chat_id, project_root=root)
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        push_plan_updated(plan)
        outline = [
            {"n": lab, "id": n["id"], "content": n["content"], "status": n["status"]}
            for lab, n in outline_numbers(plan.get("nodes"))
        ]
        return {"ok": True, "plan": plan, "progress": todo_progress(plan), "outline": outline}

    def save_plan_as_template(self, chat_id: str, project_root: str | None = None) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import save_plan_as_template

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            doc = save_plan_as_template(chat_id, project_root=root)
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        return {"ok": True, "template": doc}

    def plan_add_node(
        self,
        chat_id: str = "",
        content: str = "",
        parent_id: str = "",
        index: int | None = None,
        project_root: str | None = None,
        template_id: str = "",
        kind: str = "",
        body_markdown: str = "",
    ) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import add_node, outline_numbers, push_plan_updated, todo_progress

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            plan = add_node(
                chat_id,
                content=content,
                parent_id=parent_id,
                index=index,
                kind=kind,
                body_markdown=body_markdown,
                project_root=root if not (template_id or "").strip() else None,
                template_id=(template_id or "").strip() or None,
            )
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        if plan.get("kind") != "template":
            push_plan_updated(plan)
        return {
            "ok": True,
            "plan": plan,
            "progress": todo_progress(plan) if plan.get("kind") != "template" else None,
            "outline": [
                {"n": lab, "id": n["id"], "content": n["content"], "status": n.get("status")}
                for lab, n in outline_numbers(plan.get("nodes"))
            ],
        }

    def plan_update_node(
        self,
        chat_id: str = "",
        node_id: str = "",
        content: str = "",
        status: str = "",
        project_root: str | None = None,
        template_id: str = "",
        kind: str = "",
        body_markdown: str | None = None,
        assignee: str | None = None,
    ) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import outline_numbers, push_plan_updated, todo_progress, update_node

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            plan = update_node(
                chat_id,
                node_id,
                content=content if content else None,
                status=status if status else None,
                kind=kind if kind else None,
                body_markdown=body_markdown,
                assignee=assignee,
                project_root=root if not (template_id or "").strip() else None,
                template_id=(template_id or "").strip() or None,
                by_user=True,  # the plan view: the user's own tick needs no check-tool run
            )
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        if plan.get("kind") != "template":
            push_plan_updated(plan)
        return {
            "ok": True,
            "plan": plan,
            "progress": todo_progress(plan) if plan.get("kind") != "template" else None,
            "outline": [
                {"n": lab, "id": n["id"], "content": n["content"], "status": n.get("status")}
                for lab, n in outline_numbers(plan.get("nodes"))
            ],
        }

    def plan_delete_node(
        self,
        chat_id: str = "",
        node_id: str = "",
        project_root: str | None = None,
        template_id: str = "",
    ) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import delete_node, outline_numbers, push_plan_updated, todo_progress

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            plan = delete_node(
                chat_id,
                node_id,
                project_root=root if not (template_id or "").strip() else None,
                template_id=(template_id or "").strip() or None,
            )
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        if plan.get("kind") != "template":
            push_plan_updated(plan)
        return {
            "ok": True,
            "plan": plan,
            "progress": todo_progress(plan) if plan.get("kind") != "template" else None,
            "outline": [
                {"n": lab, "id": n["id"], "content": n["content"], "status": n.get("status")}
                for lab, n in outline_numbers(plan.get("nodes"))
            ],
        }

    # ---- Project memory (named entries, skills-style; see backend/project_memory.py) ----

    def list_memory_entries(self, project_root: str | None = None) -> dict[str, Any]:
        from backend.memory.project import list_entries, memory_dir

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        return {"ok": True, "entries": list_entries(root), "dir": str(memory_dir(root))}

    def get_memory_entry(self, name: str, project_root: str | None = None) -> dict[str, Any]:
        from backend.memory.project import read_entry

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            entry = read_entry(name, root)
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        if entry is None:
            return {"ok": False, "error": f"No memory entry named {name!r}"}
        return {"ok": True, "entry": entry}

    def save_memory_entry(
        self,
        name: str,
        content: str,
        description: str = "",
        author: str = "",
        project_root: str | None = None,
    ) -> dict[str, Any]:
        from backend.memory.project import save_entry

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            result = save_entry(
                name, content, description=description, author=author, project_root=root
            )
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        return {"ok": True, "entry": result}

    def delete_memory_entry(self, name: str, project_root: str | None = None) -> dict[str, Any]:
        from backend.memory.project import delete_entry

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            deleted = delete_entry(name, root)
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        return {"ok": True, "deleted": deleted}

    def get_chat_context_memory(self, conv_id: str, project_root: str | None = None) -> dict[str, Any]:
        from backend.agent.context_memory import chat_context_memory_status

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        conv = _pa.load_conversation(str(conv_id or "").strip(), project_root=root)
        if conv is None:
            return {"ok": False, "error": f"Conversation not found: {conv_id!r}"}
        return chat_context_memory_status(conv)

    def compress_chat_context(
        self,
        conv_id: str,
        project_root: str | None = None,
        use_llm: bool = True,
    ) -> dict[str, Any]:
        from backend.agent.context_memory import compress_conversation

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        conv = _pa.load_conversation(str(conv_id or "").strip(), project_root=root)
        if conv is None:
            return {"ok": False, "error": f"Conversation not found: {conv_id!r}"}
        return compress_conversation(
            conv,
            project_root=root or "",
            force=True,
            use_llm=bool(use_llm),
        )

    def clear_chat_context_summary(
        self, conv_id: str, project_root: str | None = None
    ) -> dict[str, Any]:
        from backend.agent.context_memory import clear_conversation_summary

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        conv = _pa.load_conversation(str(conv_id or "").strip(), project_root=root)
        if conv is None:
            return {"ok": False, "error": f"Conversation not found: {conv_id!r}"}
        return clear_conversation_summary(conv, project_root=root or "")

    def copy_plan(
        self,
        source_chat_id: str,
        dest_chat_id: str,
        source_project_root: str | None = None,
        dest_project_root: str | None = None,
    ) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import copy_plan, push_plan_updated, todo_progress

        src_root = (
            source_project_root
            if source_project_root is not None
            else _pa.PanelSettings.load().uefn_project_root
        )
        dest_root = (
            dest_project_root
            if dest_project_root is not None
            else _pa.PanelSettings.load().uefn_project_root
        )
        try:
            plan = copy_plan(
                source_chat_id=source_chat_id,
                dest_chat_id=dest_chat_id,
                source_project_root=src_root,
                dest_project_root=dest_root,
            )
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        push_plan_updated(plan)
        return {"ok": True, "plan": plan, "progress": todo_progress(plan)}

    def create_plan(
        self,
        chat_id: str,
        title: str,
        overview: str = "",
        body_markdown: str = "",
        todos: list[dict[str, Any]] | None = None,
        project_root: str | None = None,
        nodes: list[dict[str, Any]] | None = None,
    ) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import create_plan, outline_numbers, push_plan_updated, todo_progress

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            plan = create_plan(
                chat_id,
                title=title,
                overview=overview,
                body_markdown=body_markdown,
                nodes=nodes,
                todos=todos,
                project_root=root,
                team_check=False,  # the person decides; only agents keep to their team's plan
            )
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        push_plan_updated(plan)
        outline = [
            {"n": lab, "id": n["id"], "content": n["content"], "status": n["status"]}
            for lab, n in outline_numbers(plan.get("nodes"))
        ]
        return {"ok": True, "plan": plan, "progress": todo_progress(plan), "outline": outline}

    def update_plan(
        self,
        chat_id: str,
        todos: list[dict[str, Any]] | None = None,
        title: str = "",
        overview: str = "",
        body_markdown: str = "",
        merge: bool = True,
        status: str = "",
        project_root: str | None = None,
        nodes: list[dict[str, Any]] | None = None,
    ) -> dict[str, Any]:
        from backend.agent.coding_agents.plans import outline_numbers, push_plan_updated, todo_progress, update_plan

        root = project_root if project_root is not None else _pa.PanelSettings.load().uefn_project_root
        try:
            plan = update_plan(
                chat_id,
                title=title if title else None,
                overview=overview if overview else None,
                body_markdown=body_markdown if body_markdown else None,
                nodes=nodes,
                todos=todos,
                merge=merge,
                status=status if status else None,
                project_root=root,
            )
        except ValueError as exc:
            return {"ok": False, "error": str(exc)}
        push_plan_updated(plan)
        outline = [
            {"n": lab, "id": n["id"], "content": n["content"], "status": n["status"]}
            for lab, n in outline_numbers(plan.get("nodes"))
        ]
        return {"ok": True, "plan": plan, "progress": todo_progress(plan), "outline": outline}

    def test_key(self, provider: str, key: str = "", base_url: str = "", for_account: bool = False) -> dict[str, Any]:
        """``base_url``: test the key against this endpoint (a proxy). ``for_account``: the
        Accounts table saves the key on its own row, so a passing test never overwrites
        the default account's key."""
        import asyncio

        from backend.agent.coding_agents.base import invalidate_detect_cache
        from backend.agent.model_fetch import clear_model_cache, fetch_models
        from backend.agent.providers import gateway_providers, make_provider
        from backend.agent.secrets import get_key, set_key
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration, get_llm_provider_registration
        from backend.uefn_plugins.plugin_host.ui_registry import get_contributions

        prov = (provider or "").strip().lower()
        draft = (key or "").strip()

        contrib = next((row for row in get_contributions().get("llm_providers") or []
                        if isinstance(row, dict) and str(row.get("id") or "").strip().lower() == prov), None)
        prov_reg = get_llm_provider_registration(prov)
        agent_reg = get_coding_agent_registration(prov)
        if contrib is None and prov_reg is None and agent_reg is None:
            result = {"ok": False, "detail": "Gateway is not installed or enabled — Settings → Store → Gateways"}
            self._push_panel({"type": "key_test_done", "provider": prov, **result})
            return result

        # Plugin-owned custom test (e.g. Cursor format check).
        custom_test = None
        if agent_reg and callable(agent_reg.get("test_key")):
            custom_test = agent_reg["test_key"]
        elif prov_reg and callable(prov_reg.get("test_key")):
            custom_test = prov_reg["test_key"]
        if custom_test is not None:
            api_key = draft if draft and draft != "••••••••" else get_key(prov)
            try:
                result = dict(custom_test(api_key or ""))
            except Exception as exc:
                result = {"ok": False, "detail": str(exc)}
            if result.get("ok") and api_key:
                if not for_account:
                    set_key(prov, str(api_key).strip())
                invalidate_detect_cache()
                from backend.agent.coding_agents.base import kick_detect_refresh

                kick_detect_refresh()
                _pa.kick_model_refresh()
            self._push_panel({"type": "key_test_done", "provider": prov, **result})
            return result

        if prov_reg is None or prov not in gateway_providers():
            # Just-installed gateway: register() is on a daemon. Wait for it —
            # never tell the user to restart Ducky.
            if contrib is not None:
                from backend.uefn_plugins.plugin_host.lifecycle import wait_plugin_toggles

                wait_plugin_toggles(timeout=8.0)
                prov_reg = get_llm_provider_registration(prov)
            if prov_reg is None or prov not in gateway_providers():
                label = str((contrib or {}).get("label") or prov)
                result = {
                    "ok": False,
                    "detail": (
                        f"{label} gateway is still finishing setup — try Test again in a moment."
                        if contrib is not None
                        else f"{label} gateway is not installed or enabled — Settings → Store → Gateways"
                    ),
                }
                self._push_panel({"type": "key_test_done", "provider": prov, **result})
                return result

        kind = str((contrib or {}).get("kind") or "secret").strip().lower()
        if kind == "url":
            default_url = str((contrib or {}).get("default_url") or "http://localhost:11434")
            api_key = draft if draft and draft != "••••••••" else (get_key(prov) or default_url)
            norm = (prov_reg or {}).get("normalize_secret")
            if callable(norm):
                try:
                    api_key = str(norm(api_key) or api_key).strip()
                except Exception:
                    pass
            self._push_panel(
                {"type": "key_test_progress", "provider": prov, "detail": f"Contacting {api_key}…"}
            )
            try:
                models = fetch_models(prov, api_key)
            except Exception as e:
                result = {"ok": False, "detail": str(e)}
                self._push_panel({"type": "key_test_done", "provider": prov, **result})
                return result
            if not models:
                result = {
                    "ok": False,
                    "detail": "No models found — pull a model on that server first",
                }
                self._push_panel({"type": "key_test_done", "provider": prov, **result})
                return result
            test_model = models[0].id
            self._push_panel(
                {
                    "type": "key_test_progress",
                    "provider": prov,
                    "detail": (
                        f"{len(models)} model(s) found — running a test chat with {test_model}. "
                        "First run loads the model into memory and can take a few minutes…"
                    ),
                }
            )
        else:
            api_key = draft if draft and draft != "••••••••" else ""
            try:
                from backend.uefn_plugins.plugin_host.gateways import resolve_gateway_credential

                api_key = resolve_gateway_credential(prov, api_key)
            except Exception:
                api_key = api_key or (get_key(prov) or "")
            if not api_key:
                return {"ok": False, "detail": "No key"}
            saved = _pa.PanelSettings.load().agent_model
            test_model = (
                str(prov_reg.get("test_key_model") or "").strip()
                or _pa._TEST_KEY_MODELS.get(prov)
                or (saved.strip() if saved else "")
            )
            if not test_model or base_url:  # a proxy may not carry the gateway's test model
                try:
                    models = fetch_models(prov, api_key, base_url=base_url)
                    test_model = models[0].id if models else test_model
                except Exception:
                    test_model = ""
            if not test_model:
                return {"ok": False, "detail": "No models for this gateway"}

        try:
            p = make_provider(prov, api_key, test_model, base_url=base_url)
            ok, detail = asyncio.run(p.test_connection())
            if ok:
                # Hosted providers resolve a different secret (device key). Do not
                # copy it into this provider's credentials.dat slot.
                persist = kind == "url" or bool(draft and draft != "••••••••") or not callable(
                    (prov_reg or {}).get("normalize_secret")
                )
                if persist and not for_account:
                    set_key(prov, api_key)
                clear_model_cache(prov)
                invalidate_detect_cache()

                def _cache_models() -> None:
                    try:
                        models = fetch_models(prov, api_key, base_url=base_url)
                        if models:
                            _pa._model_cache[prov] = list(models)
                            _pa._save_model_cache_to_disk()
                    except Exception:
                        pass
                    _pa._notify_models_updated()

                _pa.threading.Thread(target=_cache_models, daemon=True, name=f"models-{prov}").start()
            result = {"ok": ok, "detail": detail if not ok else "OK"}
            self._push_panel({"type": "key_test_done", "provider": prov, **result})
            return result
        except Exception as e:
            result = {"ok": False, "detail": str(e)}
            self._push_panel({"type": "key_test_done", "provider": prov, **result})
            return result

    def get_models(self, provider: str, refresh: bool = False) -> list[dict[str, Any]]:
        """Return the in-memory catalog. Never fetch on the pywebview thread.

        ``refresh=True`` kicks a background warm and still returns whatever is
        cached right now so Agents / New Ducky / the composer never hitch.
        """
        prov = (provider or _pa.PanelSettings.load().agent_provider or "").strip().lower()
        if refresh:
            _pa.kick_model_refresh()
        cached = _pa._model_cache.get(prov, [])
        if not cached:
            _pa.kick_model_refresh_if_stale()
        return _pa.serialize_model_rows(prov, cached)

    def get_models_catalog(self, refresh: bool = False) -> dict[str, Any]:
        """One-shot cache read for the picker. Network stays on a worker."""
        _pa._seed_empty_model_caches_from_disk()
        if refresh:
            _pa.kick_model_refresh()
        settings = _pa.PanelSettings.load()
        rows: list[dict[str, Any]] = []
        empty = True
        for prov, models in list(_pa._model_cache.items()):
            if models:
                empty = False
            rows.extend(_pa.serialize_model_rows(prov, models))
        if empty:
            _pa.kick_model_refresh_if_stale()
        return {
            "models": rows,
            "default_model": str(getattr(settings, "default_model", "") or ""),
            "agent_model": str(getattr(settings, "agent_model", "") or ""),
        }

    def set_model(self, model_id: str, provider: str = "") -> None:
        s = _pa.PanelSettings.load()
        s.agent_model = model_id
        if provider:
            s.agent_provider = provider
        s.validate()
        s.save()

    def get_gateway_usage(self, provider: str = "", model: str = "", refresh: bool = False) -> dict[str, Any]:
        """Live quota windows from the selected gateway plugin. Cached ~2 min."""
        from backend.agent import accounts
        from backend.agent.model_fetch import fetch_usage

        prov = str(provider or "").strip().lower()
        try:
            # The picked account's key (``default`` = today's secret ``provider``).
            key = str(accounts.account_key(prov, accounts.active_account(prov)) or "") if prov else ""
            return fetch_usage(prov, key, model=str(model or ""), force=bool(refresh))
        except Exception:
            return {"windows": []}

    def get_provider_usage(self, provider_id: str = "", days: int = 7) -> dict[str, Any]:
        """7-day (default) usage report for one provider / coding agent, or all."""
        from frontend.ui_web.provider_usage_log import usage_report

        try:
            return usage_report(provider_id=str(provider_id or ""), days=int(days or 7))
        except Exception as exc:

            _pa.logging.getLogger(__name__).exception("get_provider_usage failed: %s", exc)
            return {
                "provider": str(provider_id or ""),
                "days": int(days or 7),
                "call_count": 0,
                "total_input": 0,
                "total_output": 0,
                "total_tokens": 0,
                "total_cache_read": 0,
                "total_cache_write": 0,
                "cache_hit_rate": 0.0,
                "cost_usd": None,
                "by_day": [],
                "by_model": [],
                "error": str(exc),
            }

    def get_ducky_usage(
        self, ducky_name: str = "", profile_id: str = "", days: int = 7
    ) -> dict[str, Any]:
        """Per-ducky stats for the profile editor (chats + tokens, last N days)."""
        from frontend.agent_profiles import get_agent_profile
        from frontend.ui_web.provider_usage_log import ducky_usage_report

        pid = str(profile_id or "").strip()
        name = str(ducky_name or "").strip()
        if pid and not name:
            profile = get_agent_profile(pid)
            if profile:
                name = str(profile.get("name") or "").strip()
        try:
            return ducky_usage_report(name, profile_id=pid, days=int(days or 7))
        except Exception as exc:

            _pa.logging.getLogger(__name__).exception("get_ducky_usage failed: %s", exc)
            return {
                "ducky_name": name,
                "profile_id": pid,
                "days": int(days or 7),
                "chat_count": 0,
                "call_count": 0,
                "total_input": 0,
                "total_output": 0,
                "total_tokens": 0,
                "total_cache_read": 0,
                "total_cache_write": 0,
                "cost_usd": None,
                "chats": [],
                "error": str(exc),
            }

    def import_sound_file(self) -> dict[str, Any]:
        """Pick an audio file and copy it into AppData/sounds/. Returns stored filename."""
        from frontend.ui_web.sound_import import import_sound_file

        return import_sound_file(self._window)

    def get_log(self) -> list[str]:
        return _pa.format_entries(_pa.read_activity())

    def clear_log(self) -> list[str]:
        _pa._log_history.clear()
        _pa.clear_activity()
        return []

    def get_errors(self) -> list[str]:
        return _pa.format_entries(_pa.read_errors())

    def get_log_counts(self) -> dict[str, int]:
        from frontend.error_log import counts

        return counts()

    def clear_errors(self) -> list[str]:
        _pa.clear_error_log()
        return []

    def memory_report(self, start_trace: bool = False, stop_trace: bool = False, collect: bool = True,
                      top: int = 30) -> dict[str, Any]:
        """What this app process holds (``ducky_memory_report`` asks here from the tool server)."""
        from frontend.memory_report import report

        return report(start_trace=bool(start_trace), stop_trace=bool(stop_trace), collect=bool(collect), top=top)

    def ducky_health_snapshot(self, detail: bool = False) -> dict[str, Any]:
        """ducky_health from an agent's tool server: the numbers are this window process's."""
        from frontend import self_health

        return self_health.snapshot(detail=bool(detail))

    def ducky_self_care_run(self, action: str, target: str = "") -> dict[str, Any]:
        from frontend import self_health

        return self_health.self_care(str(action or ""), str(target or ""))

    def sandbox_call(self, name: str, args: dict[str, Any] | None = None) -> dict[str, Any]:
        """A sandbox_* tool from an agent's tool server: the window owns sandbox programs."""
        from backend.sandbox import service

        return service.call(str(name or ""), dict(args or {}))

    def sandbox_status(self, conv_id: str) -> dict[str, Any]:
        """The chat panel's Sandbox section."""
        from backend.sandbox import service

        return service.call("status", {"conv_id": conv_id})

    def sandbox_stop_program(self, conv_id: str, pid: int = 0) -> dict[str, Any]:
        from backend.sandbox import service

        return service.call("stop", {"conv_id": conv_id, "pid": int(pid or 0)})

    def sandbox_apps(self) -> dict[str, Any]:
        """The header's Apps menu: every app a sandbox launched, in every chat."""
        from backend.sandbox import service
        from frontend.ui_web.terminal.manager import _chat_title

        out = service.apps()
        titles: dict[str, str] = {}
        for app in out["apps"]:
            cid = app["conv_id"]
            if cid not in titles:
                try:
                    titles[cid] = _chat_title(cid) or ""
                except Exception:  # noqa: BLE001 - a deleted chat has no title; the app still lists
                    titles[cid] = ""
            app["chat"] = titles[cid]
        return out

    def sandbox_relaunch(self, conv_id: str, name: str) -> dict[str, Any]:
        from backend.sandbox import service

        return service.call("relaunch", {"conv_id": conv_id, "name": str(name or "")})

    def sandbox_delete(self, conv_id: str) -> dict[str, Any]:
        from backend.sandbox import service

        return service.call("clear", {"conv_id": conv_id})

    def sandbox_open_folder(self, conv_id: str) -> dict[str, Any]:
        from backend.sandbox import paths

        return paths.open_folder(conv_id)

    def copy_support_dump(self) -> str:
        from frontend.support_dump import format_support_dump

        return format_support_dump()

    def submit_feedback(self, payload: dict[str, Any] | None = None) -> dict[str, Any]:
        from frontend.feedback_submit import submit_feedback as send

        data = payload if isinstance(payload, dict) else {}
        return send(
            message=str(data.get("message") or ""),
            email=str(data.get("email") or ""),
            include_errors=bool(data.get("include_errors")),
            include_log=bool(data.get("include_log")),
        )

    def copy_text(self, text: str) -> bool:
        from frontend.ui_web.win_clipboard import set_clipboard_text

        return set_clipboard_text(text)

    def pull_editor_log(self) -> None:
        try:
            from backend.bridge import post_command_to_listener

            res = post_command_to_listener(
                _pa.UEFN_LISTENER_PORT, "get_editor_log", {"last_n": 200, "filter_str": "Error"}, timeout=6.0
            )
            for line in res.get("lines", []) or []:
                _pa.record_error("editor", str(line))
        except ConnectionError:
            return
        except Exception as e:
            _pa.record_error("panel", f"Pull editor log failed: {e}")

import frontend.ui_web.panel_api as _pa  # noqa: E402  last: panel_api imports this mixin (import cycle)

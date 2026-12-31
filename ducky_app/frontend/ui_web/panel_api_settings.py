"""Appearance, keys, Discord, coding agents, plans, memory, models. Mixin for PanelApi — methods stay on the PyWebView JS object."""

from __future__ import annotations

import logging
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

    def list_coding_agents(self) -> dict[str, Any]:
        from backend.agent.coding_agents import detect_all

        # Cache / stubs only — CLI probes run on a worker (see detect_all).
        return detect_all()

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

    def gateway_account_usage(self, provider: str, account_id: str, refresh: bool = False) -> dict[str, Any]:
        """``{ok, windows, notice?}``: how much one account has left. Never raises."""
        from backend.agent.model_fetch import fetch_account_usage

        try:
            return accounts_call(lambda p: fetch_account_usage(p, str(account_id or ""), force=bool(refresh)), provider)
        except Exception as exc:
            return {"ok": False, "error": str(exc)}

    def logout_gateway_account(self, provider: str, account: str) -> dict[str, Any]:
        from backend.agent import accounts

        return accounts_call(lambda p: accounts.account_logout(p, account), provider, self)

    def gateway_account_status(self, provider: str, account: str) -> dict[str, Any]:
        from backend.agent import accounts

        return accounts_call(lambda p: {"status": accounts.account_status(p, account)}, provider)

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

import frontend.ui_web.panel_api as _pa  # noqa: E402  last: panel_api imports this mixin (import cycle)

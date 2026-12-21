"""Coding-agent adapter protocol and registry."""

from __future__ import annotations

import inspect
import shutil
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Protocol

# Host-owned aliases only. Vendor aliases come from plugin register(aliases=[…]).
_HOST_CODING_AGENT_ALIASES = {
    "embedded": "ducky",
    "default": "ducky",
}


def _plugin_coding_agent_aliases() -> dict[str, str]:
    out: dict[str, str] = {}
    try:
        from backend.uefn_plugins.plugin_host.gateways import (
            get_coding_agent_registration,
            registered_coding_agent_ids,
        )

        for aid in registered_coding_agent_ids():
            reg = get_coding_agent_registration(aid) or {}
            for alias in reg.get("aliases") or []:
                key = str(alias or "").strip().lower().replace("-", "_")
                if key:
                    out[key] = aid
    except Exception:
        pass
    return out


def _contributed_agent_row(aid: str) -> dict[str, Any]:
    """The gateway plugin's contribution row for a coding agent ({} when none)."""
    try:
        from backend.uefn_plugins.plugin_host.ui_registry import get_contributions

        for row in get_contributions().get("llm_coding_agents") or []:
            if isinstance(row, dict) and str(row.get("id") or "").strip().lower().replace("-", "_") == aid:
                return row
    except Exception:
        pass
    return {}


def coding_agent_label(agent_id: str) -> str:
    aid = (agent_id or "").strip().lower().replace("-", "_")
    if aid == "ducky":
        return "Ducky"
    label = str(_contributed_agent_row(aid).get("label") or "").strip()
    if label:
        return label
    return aid.replace("_", " ").title() if aid else "Agent"


def coding_agent_plugin_id(agent_id: str) -> str:
    """The gateway plugin that registered a coding agent ("" for Ducky or unknown)."""
    aid = (agent_id or "").strip().lower().replace("-", "_")
    return str(_contributed_agent_row(aid).get("plugin_id") or "").strip().lower()


# Back-compat for importers that still read these names.
CODING_AGENT_IDS = ("ducky",)  # dynamic agents come from the registry
CODING_AGENT_LABELS: dict[str, str] = {"ducky": "Ducky"}


def contributed_coding_agents() -> tuple[str, ...]:
    """Enabled gateway coding-agent ids that also have a registered factory."""
    try:
        from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded_async, plugins_ready
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration
        from backend.uefn_plugins.plugin_host.ui_registry import get_contributions

        # Never block PanelSettings.save / Store enable on sync register repair.
        # ensure_plugins_loaded() → unity-mcp nested MCP sync hung Discord toggles
        # for minutes (UI snapped back). Boot still repairs via async load.
        if not plugins_ready():
            ensure_plugins_loaded_async()
        out: list[str] = []
        seen: set[str] = set()
        for row in get_contributions().get("llm_coding_agents") or []:
            if not isinstance(row, dict):
                continue
            aid = str(row.get("id") or "").strip().lower().replace("-", "_")
            if not aid or aid in seen:
                continue
            if get_coding_agent_registration(aid) is None:
                continue
            seen.add(aid)
            out.append(aid)
        return tuple(out)
    except Exception:
        return ()


def listed_external_coding_agents() -> tuple[str, ...]:
    return contributed_coding_agents()


def normalize_coding_agent(value: str | None) -> str:
    key = (value or "ducky").strip().lower().replace("-", "_").replace(" ", "_")
    key = _HOST_CODING_AGENT_ALIASES.get(key, key)
    key = _plugin_coding_agent_aliases().get(key, key)
    if key == "ducky":
        return "ducky"
    try:
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration

        if get_coding_agent_registration(key) is not None:
            return key
    except Exception:
        pass
    if key in contributed_coding_agents():
        return key
    return "ducky"


@dataclass(frozen=True)
class CodingAgentCapabilities:
    terminal_agent: bool = False
    chat_api: bool = False
    a2a: bool = True
    mcp_inject: bool = False
    needs_api_key: bool = False
    needs_cli: bool = False
    resume: bool = False
    """Plugin-owned: True if this adapter resumes an upstream session.

    Core only stores the id the plugin returns and passes it back on
    launch(). Vendor flags (--resume, Agent.resume, exec resume, …)
    live in the plugin, not here.
    """


    supported_modes: tuple[str, ...] = ("agent",)
    """Modes enforced on every launch, including resumes.

    Ask/Plan require an explicit ``mode`` launch keyword and a reported
    ``effective_mode``. Legacy adapters remain Agent-only.
    """


def normalize_coding_mode(mode: str | None = "agent") -> str:
    if mode is None or mode == "":
        return "agent"
    if isinstance(mode, str) and mode.strip().lower() in ("ask", "plan", "agent"):
        return mode.strip().lower()
    raise ValueError(f"Invalid coding-agent mode: {mode!r}; expected ask, plan or agent")


def coding_mode_launch_kwargs(adapter: Any, mode: str) -> dict[str, str]:
    """Validate before launch; **kwargs alone does not opt into mode support."""
    mode = normalize_coding_mode(mode)
    supported = getattr(adapter.capabilities, "supported_modes", ("agent",))
    if mode not in supported:
        raise ValueError(f"{adapter.label} does not support {mode} mode; run was not started")
    try:
        param = inspect.signature(adapter.launch).parameters.get("mode")
    except (TypeError, ValueError):
        param = None
    if param is not None and param.kind in (
        inspect.Parameter.POSITIONAL_OR_KEYWORD, inspect.Parameter.KEYWORD_ONLY,
    ):
        return {"mode": mode}
    if mode != "agent":
        raise ValueError(f"{adapter.label} has no mode-aware launch interface; run was not started")
    return {}


@dataclass
class CodingAgentInfo:
    id: str
    label: str
    enabled: bool
    available: bool
    status: str
    cli_path: str = ""
    default_args: str = ""
    capabilities: CodingAgentCapabilities = field(default_factory=CodingAgentCapabilities)
    models: list[dict[str, Any]] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        install_help = ""
        plugin_id = ""
        shows_thinking = False
        can_login = False
        can_logout = False
        one_click_login = False
        try:
            from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration

            reg = get_coding_agent_registration(self.id) or {}
            install_help = str(reg.get("install_help") or "")
            plugin_id = str(reg.get("plugin_id") or "")
            shows_thinking = bool(
                reg.get("shows_thinking_effort") or callable(reg.get("thinking_env"))
            )
            can_login = callable(reg.get("login"))
            # A hidden sign-in in the browser (backend.agent.accounts): no window, no code to copy.
            one_click_login = callable(reg.get("account_browser_login"))
            can_logout = callable(reg.get("logout"))
        except Exception:
            pass
        return {
            "id": self.id,
            "label": self.label,
            "enabled": self.enabled,
            "available": self.available,
            "status": self.status,
            "cli_path": self.cli_path,
            "default_args": self.default_args,
            "install_help": install_help,
            "shows_thinking_effort": shows_thinking,
            "plugin_id": plugin_id,
            # Adapters set this after construction (True/False); None = n/a.
            "logged_in": getattr(self, "logged_in", None),
            "can_login": can_login,
            "one_click_login": one_click_login,
            "can_logout": can_logout,
            # The gateway's reason this account can't sign in here (Setup offers the key only).
            "sign_in_unavailable": getattr(self, "sign_in_unavailable", "") or "",
            "capabilities": {
                "terminal_agent": self.capabilities.terminal_agent,
                "chat_api": self.capabilities.chat_api,
                "a2a": self.capabilities.a2a,
                "mcp_inject": self.capabilities.mcp_inject,
                "needs_api_key": self.capabilities.needs_api_key,
                "needs_cli": self.capabilities.needs_cli,
                "supported_modes": list(getattr(self.capabilities, "supported_modes", ("agent",))),
            },
            "models": list(self.models),
        }


@dataclass
class CodingAgentLaunchResult:
    ok: bool
    terminal_session_id: str = ""
    upstream_session_id: str = ""
    output_tail: str = ""
    reply_text: str = ""
    error: str = ""
    status: str = ""
    streamed: bool = False
    """True when the adapter already pushed text deltas live (no re-stream)."""
    usage: dict[str, Any] = field(default_factory=dict)
    """Real usage from the CLI's result event: input/output/cache tokens,
    cost_usd, num_turns, model, context_tokens (window used this turn)."""
    blocks: list[dict[str, Any]] = field(default_factory=list)
    """Ordered thinking/text/tool_call blocks (embedded-agent format) so the
    turn's steps survive a panel reload, not just the final reply text."""
    requested_mode: str = ""
    effective_mode: str = ""
    """Adapter-reported mode; empty means no confirmed effective mode.

    Mode-aware adapters report the canonical mode after configuring it.
    Core supplies requested_mode and handles Agent-only legacy adapters.
    """

    def to_dict(self) -> dict[str, Any]:
        return {
            "ok": self.ok,
            "terminal_session_id": self.terminal_session_id,
            "upstream_session_id": self.upstream_session_id,
            "output_tail": self.output_tail,
            "reply_text": self.reply_text,
            "error": self.error,
            "status": self.status,
            "usage": dict(self.usage),
            "blocks": list(self.blocks),
            "requested_mode": self.requested_mode,
            "effective_mode": self.effective_mode,
        }


class CodingAgentAdapter(Protocol):
    id: str
    label: str
    capabilities: CodingAgentCapabilities

    def detect(self, settings: Any) -> CodingAgentInfo: ...

    def launch(
        self,
        *,
        prompt: str,
        system_prompt: str,
        cwd: str,
        conv_id: str,
        model: str,
        mcp_config_path: str,
        extra_args: str,
        cli_path: str,
        env: dict[str, str],
        push: Any,
        session_id: str = "",
        run_id: str = "",
        cancel: Any = None,
        timeout_s: float = 0.0,
        image_paths: list[str] | None = None,
        mode: str = "agent",
    ) -> CodingAgentLaunchResult: ...


def which_cli(name: str, override: str = "") -> str:
    raw = (override or "").strip()
    if raw:
        p = Path(raw)
        if p.is_file():
            return str(p.resolve())
        found = shutil.which(raw)
        if found:
            return found
        return ""
    found = shutil.which(name)
    return found or ""


def get_adapter(agent_id: str) -> CodingAgentAdapter | None:
    aid = normalize_coding_agent(agent_id)
    if aid == "ducky":
        return None
    try:
        from backend.uefn_plugins.plugin_host.gateways import get_coding_agent_registration

        reg = get_coding_agent_registration(aid)
        if reg is None:
            return None
        factory = reg.get("factory")
        if not callable(factory):
            return None
        return factory()
    except Exception:
        return None


def list_coding_agents(settings: Any | None = None) -> list[CodingAgentInfo]:
    from frontend.settings import PanelSettings

    s = settings or PanelSettings.load()
    out: list[CodingAgentInfo] = [
        CodingAgentInfo(
            id="ducky",
            label="Ducky",
            enabled=True,
            available=True,
            status="Embedded agent",
            capabilities=CodingAgentCapabilities(chat_api=True, a2a=True),
            models=[],
        )
    ]
    for aid in listed_external_coding_agents():
        adapter = get_adapter(aid)
        if adapter is None:
            continue
        out.append(adapter.detect(s))
    return out


# TTL cache for detect_all. Plugin detect() can run `claude auth status`
# / `--version` with 20s timeouts — that must NEVER run on the pywebview
# thread (it queued get_models_catalog behind it and the picker sat empty).
# Settings/key writes expire the TTL; the last payload stays so the next
# list_coding_agents returns immediately while a worker re-probes.
# Every chat switch and Settings open lists the agents, and each probe spawns
# the CLIs; a CLI's version or login changes about once a day, and every change
# made in Ducky (settings, keys, plugins, login, Detect) expires the cache.
_DETECT_TTL_SEC = 600.0
_detect_lock = threading.Lock()
_detect_cache: dict[str, Any] | None = None
# -inf = expired. time.monotonic() counts from boot: 0.0 read as fresh for the first
# 10 minutes of a Linux box's uptime, so a change in that window never re-probed.
_NEVER = float("-inf")
_detect_cache_at = _NEVER
_detect_invalidations = 0
_detect_refresh_lock = threading.Lock()
_detect_refresh_inflight = False
_detect_updated_hook: Any = None
# Nov 6 2026: every start probed every CLI (opencode, codex, claude, node, reg) in its first
# seconds. The last result is saved; a start serves it and probes a minute later instead.
_DETECT_BOOT_RECHECK_SEC = 60.0
_detect_saved_read = False


def _detect_saved_path() -> Path:
    from backend.skills.discovery import appdata_dir

    return appdata_dir() / "coding_agents_detect.json"


def _read_saved_detect() -> dict[str, Any] | None:
    import json

    try:
        data = json.loads(_detect_saved_path().read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return data if isinstance(data, dict) and isinstance(data.get("agents"), list) else None


def _save_detect(payload: dict[str, Any] | None) -> None:
    import json
    import os

    if not isinstance(payload, dict):
        return
    try:
        path = _detect_saved_path()
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
        tmp.write_text(json.dumps(payload, default=str), encoding="utf-8")
        os.replace(tmp, path)
    except Exception:  # noqa: BLE001 — no saved result only means the next start probes
        pass


def set_detect_updated_hook(hook: Any) -> None:
    global _detect_updated_hook
    _detect_updated_hook = hook


def _notify_detect_updated() -> None:
    hook = _detect_updated_hook
    if not callable(hook):
        return
    try:
        hook()
    except Exception:
        pass


def invalidate_detect_cache() -> None:
    """Expire the detect TTL so the next list_coding_agents re-probes.

    Keeps the last payload so the picker does not block or flash Unavailable.
    """
    global _detect_cache_at, _detect_invalidations
    with _detect_lock:
        _detect_cache_at = _NEVER
        _detect_invalidations += 1


def _instant_detect_payload() -> dict[str, Any]:
    """Ducky + contrib stubs — no CLI spawn. Picker shows Checking… not Unavailable."""
    from frontend.settings import PanelSettings

    s = PanelSettings.load()
    agents: list[dict[str, Any]] = [
        CodingAgentInfo(
            id="ducky",
            label="Ducky",
            enabled=True,
            available=True,
            status="Embedded agent",
            capabilities=CodingAgentCapabilities(chat_api=True, a2a=True),
            models=[],
        ).to_dict()
    ]
    enabled_by_id: dict[str, bool] = {}
    try:
        raw = getattr(s, "coding_agents", None) or {}
        if isinstance(raw, dict):
            for aid, cfg in raw.items():
                if isinstance(cfg, dict) and "enabled" in cfg:
                    enabled_by_id[str(aid).strip().lower().replace("-", "_")] = bool(cfg.get("enabled"))
    except Exception:
        pass
    for aid in listed_external_coding_agents():
        key = str(aid).strip().lower().replace("-", "_")
        agents.append(
            {
                "id": key,
                "label": coding_agent_label(key),
                "enabled": enabled_by_id.get(key, True),
                "available": False,
                "status": "Checking…",
                "cli_path": "",
                "default_args": "",
                "install_help": "",
                "shows_thinking_effort": False,
                # Known before the probe ends, so the agent shows under its gateway meanwhile.
                "plugin_id": coding_agent_plugin_id(key),
                "capabilities": {},
                "models": [],
            }
        )
    return {"agents": agents, "checking": True}


def kick_detect_refresh() -> None:
    """Re-probe CLIs on a worker. Safe to call from the pywebview thread."""
    global _detect_refresh_inflight
    with _detect_refresh_lock:
        if _detect_refresh_inflight:
            return
        _detect_refresh_inflight = True

    def _run() -> None:
        global _detect_refresh_inflight, _detect_cache_at
        with _detect_lock:
            seen = _detect_invalidations
        try:
            # Probe every adapter concurrently and publish each row as it lands.
            # One slow plugin (Codex fetching pricing pages) must not hold the
            # others on "Checking…" — the Settings row and picker refresh per agent.
            from concurrent.futures import ThreadPoolExecutor, as_completed
            from frontend.settings import PanelSettings

            s = PanelSettings.load()
            rows = {a["id"]: a for a in _instant_detect_payload()["agents"]}
            order = list(rows)
            # A re-probe shows each agent's last row until its new one lands: the "Checking…"
            # stub has no models and is not available, which the picker reads as "Unavailable".
            with _detect_lock:
                last = (_detect_cache or {}).get("agents") or []
            rows.update({a["id"]: a for a in last if isinstance(a, dict) and a.get("id") in rows})
            adapters = {aid: get_adapter(aid) for aid in listed_external_coding_agents()}
            adapters = {k: v for k, v in adapters.items() if v is not None}

            def _publish() -> None:
                global _detect_cache, _detect_cache_at
                with _detect_lock:
                    _detect_cache = {"agents": [rows[k] for k in order if k in rows]}
                    _detect_cache_at = time.monotonic()
                _notify_detect_updated()

            with ThreadPoolExecutor(max_workers=max(1, len(adapters))) as pool:
                futs = {pool.submit(ad.detect, s): aid for aid, ad in adapters.items()}
                for fut in as_completed(futs):
                    aid = futs[fut]
                    try:
                        rows[aid] = fut.result().to_dict()
                    except Exception as exc:  # noqa: BLE001 - one bad plugin, not all rows
                        rows[aid] = {**rows.get(aid, {}), "id": aid, "available": False, "status": f"Detect failed: {exc}"}
                    _publish()
            if not adapters:
                _publish()
            with _detect_lock:
                final = _detect_cache
            _save_detect(final)
        finally:
            with _detect_lock:
                # Something changed while this probe ran (a gateway's new models landed): its
                # rows may predate that, so the next ask probes again.
                if _detect_invalidations != seen:
                    _detect_cache_at = _NEVER
            with _detect_refresh_lock:
                _detect_refresh_inflight = False
            _notify_detect_updated()

    threading.Thread(target=_run, daemon=True, name="refresh-coding-agents").start()


def detect_all(settings: Any | None = None) -> dict[str, Any]:
    # Only cache the default/hot path (settings is None). Callers that pass an
    # explicit settings object want a fresh probe of that specific config.
    if settings is not None:
        agents = list_coding_agents(settings)
        return {"agents": [a.to_dict() for a in agents]}
    global _detect_saved_read, _detect_cache, _detect_cache_at
    now = time.monotonic()
    with _detect_lock:
        first = not _detect_saved_read
        _detect_saved_read = True
    if first:  # this process's first ask: the last start's result, probed again in a minute
        saved = _read_saved_detect()
        with _detect_lock:
            if saved is not None and _detect_cache is None:
                _detect_cache = saved
                _detect_cache_at = now - _DETECT_TTL_SEC + _DETECT_BOOT_RECHECK_SEC
    with _detect_lock:
        cached = _detect_cache
        age_ok = cached is not None and (now - _detect_cache_at) < _DETECT_TTL_SEC
    if age_ok and cached is not None:
        return cached
    kick_detect_refresh()
    if cached is not None:
        return cached
    return _instant_detect_payload()

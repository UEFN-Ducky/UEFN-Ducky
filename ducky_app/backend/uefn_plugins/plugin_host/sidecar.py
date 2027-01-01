"""``--plugin-host``: the plugin host on its own, speaking JSON lines to the Rust backend.

Requests come on stdin, one JSON object a line: ``{"id": 7, "op": "call_tool", ...}``.
Each answer is one line on stdout with the same id: ``{"id": 7, "ok": true, "result": ...}``
or ``{"id": 7, "ok": false, "error": "..."}``. A line without an id is an event the host
sends on its own: ``{"t": "event", "event": {...}}`` (a plugin's UI push).

Ops (``crates/backend/src/plugins/sidecar.rs`` is the other end):

- ``hello``: ``{"protocol": 1, "pid": ..., "only": [...], "skip": [...]}``
- ``status``: ``{"ui_ready": bool, "ready": bool, "tools_idle_s": float, "busy": bool, "working": bool, "keep_alive": [...]}``
- ``list_tools``: every Store plugin tool, ``{"name", "plugin", "description", "inputSchema"}``
- ``call_tool``: ``{"name", "arguments", "identity"}`` -> the tool's own answer. ``identity`` is the
  agent that calls (``shared_mcp.identity_from_payload``); null: the app itself, so the person
- ``panel_rpc``: ``{"plugin_id", "method", "params"}`` -> ``call_panel_rpc``'s answer
- ``account_changed``: ``{"before", "after"}`` account keys (the same twice: "ask again");
  the host's account listeners, its scope claims and its spaces hear it
- ``reload``: ``reload_plugins()``
- ``store_catalog_fields``: ``{"items", "payload", "plugins"}`` -> ``{"has_provider", "items",
  "extras", "tool_plugins"}``: what the spaces provider and the tool registry add to the catalog
- ``panel_method``: ``{"method", "args"}`` -> a Store, plugin data, scope, team or live panel
  method (``panel_methods.METHODS``), its pushes as event lines
- ``complete``: ``{"model", "system", "prompt", "attachments", "usage_agent", "plugin_id"}`` ->
  ``{"ok", "text", "provider", "model"}``: one answer from a gateway (``plugin_host.llm``)
- ``gateway_stream``: ``{"provider", "model", "thinking_effort", "conv_id", "system", "messages",
  "tools", "cache", "usage"}`` -> one step of a chat on the gateway: each ``StreamEvent``
  (``dataclasses.asdict``) as a line ``{"t": "stream", "stream": id, "event": {...}}``, then the
  answer ``{"streamed": n}``. ``cache`` is ``PromptCachePayload``'s fields, ``usage`` is
  ``{"agent", "conv_id", "ducky_label"}``: who the call is billed to
- ``coding_agent_turn``: ``{"conv_id", "run_id", "text", "model", "mode"}`` -> one coding agent
  turn of a chat (Claude Code, Codex, ...): ``run_coding_agent_message``, its pushes as event lines
- ``steer``: ``{"conv_id", "messages": [{"steer_id", "text", "note", "then"}]}`` -> ``{"sent": [steer_id]}``: the
  person's messages the chat's running agent took as user messages (``proc_exec.send_user_message``)
- ``steered``: ``{"conv_id", "messages": [{"steer_id", "text"}]}`` -> ``{"shown": bool}``: messages a
  tool result took to the chat's running agent, for its turn to show and save (``steer.show``)
- ``stop_helper``: ``{"conv_id", "helper_id"}`` -> ``{"stopped": bool}``: the person ended one quick
  helper of the chat's running agent (``proc_exec.stop_helper``)
- ``model_catalog``: ``{}`` -> ``{"catalog": {...}}``: the coding agents, gateways and their models
  this host knows (``crates/backend/src/agent/providers/models.rs`` ``Catalog``, plus ``billing``)
- ``memory_report``: ``{"collect", "start_trace", "stop_trace", "top"}`` -> this host's
  ``frontend.memory_report.report`` (``process``, ``gc``, ``containers``, ``tracemalloc``)
- ``team_sync_flush``: ``{"timeout"}`` (at most 5 s) -> ``{"sent": n}``: the app is closing, team
  changes that still wait go now (``plugin_host.team_sync``)
- ``cancel``: ``{"target": id}`` stops that request's stream (its provider's ``cancel_event``)

A handler that returns a generator streams: each item is one ``stream`` line, before its answer.

Each request runs on its own thread, so a slow tool never holds the next call. The plugin
API (``register(api)``, ``api.tool()``, panel RPC, data scopes) is unchanged: plugins run
here exactly as they ran in the app process.
"""

from __future__ import annotations

import asyncio
import contextvars
import inspect
import io
import json
import os
import sys
import threading
import time
from typing import IO, Any, Callable

PROTOCOL = 1

Handler = Callable[[dict[str, Any]], Any]


def _only_these(only: set[str], skip: set[str]) -> None:
    """Load only ``only`` (an isolated plugin's own host) or everything but ``skip`` (the
    shared host, without the isolated ones): every module holding the name sees the filter."""
    from backend.uefn_plugins import store
    from backend.uefn_plugins.plugin_host import testing

    real = store.get_enabled_plugin_ids

    def enabled() -> list[str]:
        ids = real()
        return [pid for pid in ids if (pid in only if only else pid not in skip)]

    store.get_enabled_plugin_ids = enabled
    for mod in testing.MODULES:
        if "get_enabled_plugin_ids" in vars(mod):
            setattr(mod, "get_enabled_plugin_ids", enabled)


def _list_tools(_req: dict[str, Any]) -> list[dict[str, Any]]:
    from backend.server import mcp
    from backend.uefn_plugins.plugin_host.tool_registry import plugin_for_tool, store_plugin_tool_names

    rows = []
    for name in sorted(store_plugin_tool_names()):
        tool = mcp._tool_manager.get_tool(name)
        if tool is None:
            continue
        rows.append({
            "name": name,
            "plugin": plugin_for_tool(name),
            "description": str(getattr(tool, "description", "") or ""),
            "inputSchema": getattr(tool, "parameters", None) or {"type": "object", "properties": {}},
        })
    return rows


def _call_tool(req: dict[str, Any]) -> Any:
    from backend.server import mcp

    name = str(req.get("name") or "").strip()
    tool = mcp._tool_manager.get_tool(name)
    if tool is None:
        raise ValueError(f"Unknown tool: {name}")

    def run() -> Any:
        _bind_caller(req.get("identity"))
        return asyncio.run(tool.run(dict(req.get("arguments") or {})))

    return contextvars.copy_context().run(run)


def _bind_caller(who: Any) -> None:
    """Run as the agent in ``who``, as a call on the tool server does (``shared_mcp._call_tool``):
    a picture lands in its chat, the plugin's Allowed models list judges its model, and shared
    data says it made the change. Unbound, a call counts as the person's."""
    if not isinstance(who, dict):
        return
    from backend.agent import hammer_guard
    from backend.bridge.shared_mcp import identity_from_payload
    from backend.workspace import identity

    ident = identity_from_payload(who)
    identity.bind(ident)
    identity.mark_shared()
    hammer_guard.bind_conversation(ident.conv_id)


def _panel_rpc(req: dict[str, Any]) -> Any:
    from backend.uefn_plugins.plugin_host.panel_rpc import call_panel_rpc

    return call_panel_rpc(str(req.get("plugin_id") or ""), str(req.get("method") or ""), req.get("params") or {})


def _status(_req: dict[str, Any]) -> dict[str, Any]:
    """Also what the Rust side's idle stop (``Sidecar::stop_if_idle``) needs: seconds since the
    tool server here last had agent traffic, and whether a call or workflow run still runs."""
    import time

    from backend.uefn_plugins.plugin_host.boot import plugins_ready, plugins_ui_ready

    # getattr: the tool server's thread may still be importing these modules (half-built in sys.modules)
    server = sys.modules.get("backend.bridge.shared_mcp")
    serving = bool(getattr(server, "_shared_serving", False))
    from backend.uefn_plugins.plugin_host.keep_alive import holders

    has_runs = getattr(sys.modules.get("backend.automations.runner"), "has_active_runs", None)
    held = holders()
    # A call or a workflow run going on now; `busy` adds the plugins' background work.
    working = bool(serving and server._inflight) or bool(has_runs is not None and has_runs())
    return {
        "ui_ready": plugins_ui_ready(),
        "ready": plugins_ready(),
        "tools_idle_s": time.monotonic() - server._last_traffic if serving else 1e9,
        "busy": bool(held) or working,
        "working": working,
        "keep_alive": held,
    }


def _account_changed(req: dict[str, Any]) -> dict[str, bool]:
    """What the app process's login funnel told the plugins (``_note_login_change``)."""
    from frontend.duckyos_account import tell_account_listeners

    before, after = str(req.get("before") or ""), str(req.get("after") or "")
    try:
        from backend.uefn_plugins.scopes import forget_claims

        forget_claims()
    except Exception:  # noqa: BLE001 — the listeners still hear it
        pass
    tell_account_listeners(before, after)
    if before != after:
        try:
            from backend.uefn_plugins.scopes import account_id_for
            from backend.uefn_plugins.spaces import on_account_change

            on_account_change(account_id_for(before), account_id_for(after))
        except Exception:  # noqa: BLE001
            pass
        from backend.uefn_plugins.plugin_host import team_sync

        team_sync.account_changed(before, after)
    return {"told": True}


def _store_catalog_fields(req: dict[str, Any]) -> dict[str, Any]:
    """What this host's plugins add to the Store catalog the app built: each item's audience
    fields (``provider().catalog_item``), the catalog's (``catalog_extras``, from the payload
    without its items) and which of ``plugins`` registered agent tools here."""
    from backend.uefn_plugins.plugin_host.tool_registry import is_uefn_agent_tool_plugin
    from backend.uefn_plugins.spaces import has_provider, provider

    def asked(call: Callable[[], Any]) -> dict[str, Any]:
        try:
            got = call()
        except Exception:  # noqa: BLE001 - a failing provider shows the item as public
            return {}
        return got if isinstance(got, dict) else {}

    items = [raw for raw in req.get("items") or [] if isinstance(raw, dict)]
    payload = req.get("payload") if isinstance(req.get("payload"), dict) else {}
    found = has_provider()
    return {
        "has_provider": found,
        "items": [asked(lambda raw=raw: provider().catalog_item(raw)) if found else {} for raw in items],
        "extras": asked(lambda: provider().catalog_extras(payload)) if found else {},
        "tool_plugins": [pid for pid in req.get("plugins") or [] if is_uefn_agent_tool_plugin(str(pid))],
    }


def _panel_method(req: dict[str, Any]) -> Any:
    from backend.uefn_plugins.plugin_host import panel_methods

    return panel_methods.call(req)


def _complete(req: dict[str, Any]) -> dict[str, Any]:
    from backend.uefn_plugins.plugin_host.llm import complete

    return complete(req)


def _skills_dirs(_req: dict[str, Any]) -> dict[str, list[str]]:
    """The skills folders this host's gateway plugins registered (``register_coding_agent``
    ``skills_dir``, a path or a function giving one). A failing one adds nothing."""
    from backend.uefn_plugins.plugin_host.gateways import (
        get_coding_agent_registration,
        registered_coding_agent_ids,
    )

    dirs: set[str] = set()
    for aid in registered_coding_agent_ids():
        skills = (get_coding_agent_registration(aid) or {}).get("skills_dir")
        try:
            text = str((skills() if callable(skills) else skills) or "").strip()
        except Exception:  # noqa: BLE001 - one plugin's bad answer never hides the others
            continue
        if text:
            dirs.add(text)
    return {"dirs": sorted(dirs)}


def _gateway_connected(req: dict[str, Any]) -> dict[str, bool]:
    """The turn pre-check of ``agent_turns/routing.py`` for ``provider``: ``connected`` when
    it has a credential here, ``registered`` when this host holds the gateway (its answer
    is the one that counts: only it runs the plugin's ``normalize_secret``)."""
    from backend.uefn_plugins.plugin_host.gateways import (
        get_llm_provider_registration,
        resolve_gateway_credential,
    )

    name = str(req.get("provider") or "").strip().lower()
    return {"connected": bool(resolve_gateway_credential(name)),
            "registered": bool(name) and get_llm_provider_registration(name) is not None}


def _prompt_extras(req: dict[str, Any]) -> dict[str, Any]:
    """What a Rust turn's prompt needs from the plugins this host loaded: the agent tool rows
    (desktop plugins block), the enabled nested MCP manifests, Blender's saved prefs, and the
    ``slim_prompt`` / ``cache_mode`` of gateway ``provider`` when this host registered it."""
    from backend.uefn_plugins.plugin_host.gateways import get_llm_provider_registration
    from backend.uefn_plugins.plugin_host.tool_registry import uefn_agent_tool_rows

    out: dict[str, Any] = {"desktop_rows": [], "mcp_manifests": [], "blender_prefs": {}, "registration": None}
    try:
        out["desktop_rows"] = json.loads(json.dumps(list(uefn_agent_tool_rows() or []), default=str))
    except Exception:  # noqa: BLE001 - a missing block never stops a turn
        pass
    try:
        from backend.agent.toolsets.mcp_plugins import enabled_manifests

        out["mcp_manifests"] = json.loads(json.dumps(enabled_manifests(), default=str))
    except Exception:  # noqa: BLE001
        pass
    try:
        from frontend.ui_web.plugin_host_api import prefs_plugin_get

        out["blender_prefs"] = json.loads(json.dumps(prefs_plugin_get("blender") or {}, default=str))
    except Exception:  # noqa: BLE001
        pass
    reg = get_llm_provider_registration(str(req.get("provider") or "").strip().lower())
    if isinstance(reg, dict):
        out["registration"] = {"slim_prompt": reg.get("slim_prompt") is True, "cache_mode": str(reg.get("cache_mode") or "")}
    return out


def _provider_messages(rows: list[Any]) -> list[Any]:
    """The Rust ``StepRequest`` messages (``ProviderMessage`` as ``asdict`` gives it) back as dataclasses."""
    from dataclasses import fields

    from backend.agent.message_attachment import MessageAttachment
    from backend.agent.providers.base import ProviderMessage, ToolCallRequest

    known = {f.name for f in fields(MessageAttachment)}
    out = []
    for row in rows:
        if not isinstance(row, dict):
            continue
        out.append(ProviderMessage(
            role=str(row.get("role") or "user"),
            content=str(row.get("content") or ""),
            tool_call_id=str(row.get("tool_call_id") or ""),
            tool_calls=[ToolCallRequest(id=str(c.get("id") or ""), name=str(c.get("name") or ""), arguments=c.get("arguments") if isinstance(c.get("arguments"), dict) else {})
                        for c in row.get("tool_calls") or [] if isinstance(c, dict)],
            attachments=[MessageAttachment(**{k: v for k, v in a.items() if k in known}) for a in row.get("attachments") or [] if isinstance(a, dict) and a.get("kind")],
            thinking=str(row.get("thinking") or ""),
            thinking_blocks=[b for b in row.get("thinking_blocks") or [] if isinstance(b, dict)],
        ))
    return out


def _stream_cache(name: str, raw: Any) -> Any:
    """The ``PromptCachePayload`` for this step, or None: no frozen prompt came, or the
    gateway's ``promptCaching`` setting is off (``enable_cache`` is the fallback)."""
    if not isinstance(raw, dict) or not str(raw.get("frozen_system") or "").strip():
        return None
    try:
        from backend.agent.prompt_cache import PromptCachePayload
        from backend.agent.providers.cache_utils import anthropic_extended_cache_ttl_enabled, provider_cache_markers_enabled

        if not provider_cache_markers_enabled(name, fallback=bool(raw.get("enable_cache", True))):
            return None
        return PromptCachePayload(
            frozen_system=str(raw.get("frozen_system") or ""),
            dynamic_system=str(raw.get("dynamic_system") or ""),
            enable_cache=True,
            prompt_cache_key=str(raw.get("prompt_cache_key") or ""),
            anthropic_extended_ttl=anthropic_extended_cache_ttl_enabled(fallback=bool(raw.get("anthropic_extended_ttl"))),
        )
    except Exception:  # noqa: BLE001 - a step without cache markers still answers
        return None


def _takes_cache(gateway: Any) -> bool:
    """Whether the gateway's own ``stream_turn`` has a ``cache`` argument. ``make_provider``'s
    wrapper hands every keyword on to it, and a gateway built before prompt caching has none."""
    stream_turn = getattr(getattr(gateway, "_inner", gateway), "stream_turn", None)
    try:
        params = inspect.signature(stream_turn).parameters.values()
    except (TypeError, ValueError):
        return False
    return any(p.name == "cache" or p.kind is inspect.Parameter.VAR_KEYWORD for p in params)


def _bind_usage(raw: Any) -> None:
    """Bill this step's calls to its chat and ducky on the usage pages; runs in the step's
    own context, so it never reaches another request on this thread."""
    if not isinstance(raw, dict):
        return
    try:
        from frontend.ui_web.provider_usage_log import bind_usage_context

        bind_usage_context(agent=str(raw.get("agent") or ""), conv_id=str(raw.get("conv_id") or ""),
                           ducky_label=str(raw.get("ducky_label") or ""))
    except Exception:  # noqa: BLE001 - an unbilled call is better than no answer
        pass


def _gateway_stream(req: dict[str, Any]) -> Any:
    """One step of a Rust chat turn on gateway ``provider``: its ``stream_turn`` events, as the
    Rust ``StreamEvent`` reads them. A gateway that is missing, disabled or fails ends with
    one ``error`` event; Stop (``cancel``) ends the stream."""
    import dataclasses

    cancel = req.get("cancel_event") or threading.Event()
    name = str(req.get("provider") or "").strip().lower()
    loop = asyncio.new_event_loop()
    stream = None
    # Each await below runs in this context, so the usage row the call writes names its chat.
    ctx = contextvars.copy_context()
    try:
        from backend.agent.providers import make_provider
        from backend.uefn_plugins.plugin_host.gateways import resolve_gateway_credential

        ctx.run(_bind_usage, req.get("usage"))
        conv_id = str(req.get("conv_id") or "")
        gateway = make_provider(name, resolve_gateway_credential(name, conv_id=conv_id), str(req.get("model") or ""),
                                thinking_effort=str(req.get("thinking_effort") or "off"), conv_id=conv_id)
        extra: dict[str, Any] = {}
        cache = _stream_cache(name, req.get("cache"))
        if cache is not None and _takes_cache(gateway):
            extra["cache"] = cache
        stream = gateway.stream_turn(system=str(req.get("system") or ""), messages=_provider_messages(req.get("messages") or []),
                                     tools=[t for t in req.get("tools") or [] if isinstance(t, dict)], cancel_event=cancel, **extra)
    except Exception as exc:  # noqa: BLE001 - the turn shows it; the key never is in it
        loop.close()
        yield {"kind": "error", "error": str(exc) or f"The {name or 'chat'} gateway did not start"}
        return
    try:
        while not cancel.is_set():
            try:
                ev = ctx.run(loop.run_until_complete, stream.__anext__())
            except StopAsyncIteration:
                break
            except Exception as exc:  # noqa: BLE001
                yield {"kind": "error", "error": str(exc) or type(exc).__name__}
                break
            yield {**dataclasses.asdict(ev), "kind": getattr(ev.kind, "value", ev.kind)}
    finally:
        try:
            ctx.run(loop.run_until_complete, stream.aclose())
        except Exception:  # noqa: BLE001
            pass
        loop.close()


def _model_catalog(_req: dict[str, Any]) -> dict[str, Any]:
    """What the Rust model resolver needs (``Catalog``): every contributed coding agent and
    gateway, each available agent's live models and sign-in, the cached gateway model lists,
    each agent's name for ``default``, the gateways' ``fallback_model`` and ``billing``."""
    from backend.uefn_plugins.plugin_host.gateways import (
        get_coding_agent_registration,
        provider_option,
        provider_visible,
        registered_coding_agent_ids,
        registered_providers,
    )
    from frontend import favorite_models as fm
    from frontend.settings import PanelSettings

    settings = PanelSettings.load()
    every = fm._available_agent_models(settings)
    signed_in = fm._available_agent_models(settings, signed_in_only=True)
    aliases: dict[str, dict[str, str]] = {}
    for aid in registered_coding_agent_ids():
        norm = (get_coding_agent_registration(aid) or {}).get("normalize_model")
        try:
            to = str(norm("default") or "").strip() if callable(norm) else ""
        except Exception:  # noqa: BLE001 - one plugin's bad answer never hides the others
            continue
        if to and to != "default":
            aliases[aid] = {"default": to}
    providers = list(registered_providers())
    return {"catalog": {
        "coding_agents": sorted(fm.coding_agent_backends()),
        "api_backends": sorted(fm.api_backends()),
        "agents": {aid: {"models": sorted(ids), "logged_in": aid in signed_in} for aid, ids in every.items()},
        "api_models": {p: sorted(ids) for p, ids in fm._available_api_models().items()},
        "aliases": aliases,
        "fallbacks": [{"provider": p, "model": str(provider_option(p, "fallback_model")).strip(), "visible": bool(provider_visible(p))}
                      for p in providers if str(provider_option(p, "fallback_model") or "").strip()],
        "billing": {p: str(provider_option(p, "billing")) for p in providers if provider_option(p, "billing")},
    }}


# conv id -> set when that chat's running turn has ended (gone once no turn of it runs).
_turn_ended: dict[str, threading.Event] = {}
_turn_guard = threading.Lock()
# A stopped CLI gets proc_exec.STOP_GRACE_S (15 s) to end, then the kill and the turn's saves.
# Same as the app's STOPPED_TURN_WAIT (native_launcher/crates/backend/src/plugins/mod.rs).
PREVIOUS_TURN_WAIT_S = 30.0


def _after_previous_turn(previous: threading.Event | None, cancel: threading.Event, push: Callable[[dict[str, Any]], None]) -> None:
    """Wait for the chat's previous turn to end. The backend counts a stopped turn as over
    when it asks for the stop, and starts the next one at once; the stopped turn stores its
    session id and its last row only when it really ends. Dec 10 2026: a turn sent right
    after a Stop loaded the chat before that, and ran in a new session with no context.

    ponytail: a turn stopped while it waits, or one still waiting after PREVIOUS_TURN_WAIT_S,
    starts anyway, as every turn did before."""
    if previous is None or previous.is_set():
        return
    push({"type": "status", "text": "Waiting for the stopped turn to finish…"})
    deadline = time.monotonic() + PREVIOUS_TURN_WAIT_S
    while not previous.wait(0.2):
        if cancel.is_set() or time.monotonic() >= deadline:
            return


def _coding_agent_turn(req: dict[str, Any]) -> Any:
    """One coding agent turn of chat ``conv_id``, as the agent host ran it: the Rust backend
    saved the person's row, its pushes reach the windows as event lines, Stop is ``cancel``.
    One turn of a chat at a time: the chat is loaded once its previous turn has ended."""
    from backend.agent.coding_agents.runner import checkpoint_coding_turn, run_coding_agent_message
    from backend.uefn_plugins.plugin_host import events
    from frontend.settings import PanelSettings, apply_workspace_env
    from frontend.ui_web.chats.conversations import load_conversation

    conv_id, run_id = str(req.get("conv_id") or ""), str(req.get("run_id") or "")
    mode = str(req.get("mode") or "agent")

    def push(event: dict[str, Any]) -> None:
        events.push_ui_event({"conv_id": conv_id, "run_id": run_id, **event})

    from frontend import heap_trim

    ended = threading.Event()
    with _turn_guard:
        previous, _turn_ended[conv_id] = _turn_ended.get(conv_id), ended
    try:
        _after_previous_turn(previous, req["cancel_event"], push)
        apply_workspace_env(PanelSettings.load().uefn_project_root)
        conv = load_conversation(conv_id)
        if conv is None:
            raise RuntimeError("Conversation not found")
        try:
            return run_coding_agent_message(conv, str(req.get("text") or ""), model=str(req.get("model") or ""),
                                            push=push, run_id=run_id, cancel=req["cancel_event"], mode=mode,
                                            compact_first=bool(req.get("compact_first")),
                                            cold_start=bool(req.get("cold_start")))
        except Exception as exc:
            partial = next((m for m in reversed(conv.messages) if m.get("role") == "assistant" and m.get("run_id") == run_id), {})
            checkpoint_coding_turn(conv, agent_id=str(getattr(conv, "coding_agent", "") or ""), run_id=run_id,
                                   blocks=partial.get("blocks"), reply=partial.get("text", ""), error=str(exc) or type(exc).__name__,
                                   requested_mode=mode, effective_mode="")
            raise
    finally:
        ended.set()
        with _turn_guard:
            if _turn_ended.get(conv_id) is ended:
                del _turn_ended[conv_id]
        heap_trim.turn_ended()


def _steer(req: dict[str, Any]) -> dict[str, list[str]]:
    """Hand the person's mid-turn messages to the chat's running agent, oldest first. It stops at
    the first one not taken, so the rest never overtake it."""
    from backend.agent.coding_agents.proc_exec import send_user_message

    sent: list[str] = []
    for message in req.get("messages") or []:
        steer_id = str(message.get("steer_id") or "")
        text, note, then = (str(message.get(key) or "") for key in ("text", "note", "then"))
        if not send_user_message(str(req.get("conv_id") or ""), steer_id, text, note, then):
            break
        sent.append(steer_id)
    return {"sent": sent}


def _steered(req: dict[str, Any]) -> dict[str, bool]:
    """A tool result took these messages to the chat's running agent: its turn shows them, and so
    its saved reply keeps them. Only the window was told before: after a reload the person's words
    were gone from a Codex turn (Dec 27 2026)."""
    from frontend.ui_web import steer

    return {"shown": steer.show(str(req.get("conv_id") or ""), req.get("messages") or [])}


def _stop_helper(req: dict[str, Any]) -> dict[str, bool]:
    from backend.agent.coding_agents.proc_exec import stop_helper

    return {"stopped": stop_helper(str(req.get("conv_id") or ""), str(req.get("helper_id") or ""))}


def _start_tool_server() -> None:
    """The Python tool server, served on a thread here (as an agent host does): Ducky-Backend's MCP
    passes every tool it doesn't run itself to it (``mcp/passthrough.rs``). A separate
    ``bridge --shared-daemon`` process can't: ``launcher.py bridge`` now hands off to Ducky-Backend."""
    try:
        from backend.bridge import shared_mcp
        from frontend.agent_host import tool_server

        os.environ.setdefault(shared_mcp._ENV, "1")
        print(f"tool server: {tool_server.start()}", file=sys.stderr)
    except Exception as exc:  # noqa: BLE001 - tools Rust runs still work without it
        print(f"tool server did not start: {exc}", file=sys.stderr)


def _memory_report(req: dict[str, Any]) -> dict[str, Any]:
    from frontend.memory_report import report

    return report(start_trace=bool(req.get("start_trace")), stop_trace=bool(req.get("stop_trace")),
                  collect=req.get("collect", True) is not False, top=int(req.get("top") or 30))


def _reload(_req: dict[str, Any]) -> dict[str, bool]:
    from backend.uefn_plugins.plugin_host.boot import reload_plugins

    reload_plugins()
    return {"reloaded": True}


class Host:
    """The request loop, apart from the plugin host so tests can drive it with fakes."""

    def __init__(self, out: IO[str], handlers: dict[str, Handler]) -> None:
        self.out = out
        self.handlers = handlers
        self._write = threading.Lock()
        self._cancels: dict[Any, threading.Event] = {}

    def send(self, row: dict[str, Any]) -> None:
        line = json.dumps(row, default=str, separators=(",", ":"))
        with self._write:
            self.out.write(line + "\n")
            self.out.flush()

    def answer(self, req: dict[str, Any]) -> None:
        rid = req.get("id")
        op = str(req.get("op") or "")
        if op == "cancel":
            stop = self._cancels.get(req.get("target"))
            if stop is not None:
                stop.set()
            self.send({"id": rid, "ok": True, "result": {"cancelled": stop is not None}})
            return
        handler = self.handlers.get(op)
        self._cancels[rid] = req["cancel_event"] = req.get("cancel_event") or threading.Event()
        try:
            if handler is None:
                raise ValueError(f"unknown op: {req.get('op')!r}")
            result = handler(req)
            if inspect.isgenerator(result):
                sent = 0
                for event in result:
                    self.send({"t": "stream", "stream": rid, "event": event})
                    sent += 1
                result = {"streamed": sent}
            self.send({"id": rid, "ok": True, "result": result})
        except BaseException as exc:  # noqa: BLE001 — every failure is the caller's answer
            self.send({"id": rid, "ok": False, "error": str(exc) or type(exc).__name__})
        finally:
            self._cancels.pop(rid, None)

    def serve(self, lines: IO[str]) -> None:
        """Until stdin closes. A line that is not JSON is answered once, without an id."""
        for raw in lines:
            raw = raw.strip()
            if not raw:
                continue
            try:
                req = json.loads(raw)
                if not isinstance(req, dict):
                    raise ValueError("a request is a JSON object")
            except ValueError as exc:
                self.send({"id": None, "ok": False, "error": f"bad request: {exc}"})
                continue
            if req.get("op") != "cancel":  # held before its thread runs: an early cancel still lands
                self._cancels[req.get("id")] = req["cancel_event"] = threading.Event()
            threading.Thread(target=self.answer, args=(req,), daemon=True, name=f"plugin-host-{req.get('op')}").start()


def handlers(only: set[str], skip: set[str]) -> dict[str, Handler]:
    hello = {"protocol": PROTOCOL, "pid": os.getpid(), "only": sorted(only), "skip": sorted(skip)}
    return {
        "hello": lambda _req: hello,
        "status": _status,
        "list_tools": _list_tools,
        "call_tool": _call_tool,
        "panel_rpc": _panel_rpc,
        "account_changed": _account_changed,
        "reload": _reload,
        "store_catalog_fields": _store_catalog_fields,
        "panel_method": _panel_method,
        "complete": _complete,
        "skills_dirs": _skills_dirs,
        "gateway_connected": _gateway_connected,
        "prompt_extras": _prompt_extras,
        "gateway_stream": _gateway_stream,
        "coding_agent_turn": _coding_agent_turn,
        "steer": _steer,
        "steered": _steered,
        "stop_helper": _stop_helper,
        "model_catalog": _model_catalog,
        "memory_report": _memory_report,
        "team_sync_flush": _team_sync_flush,
        "plugin_connections": _plugin_connections,
    }


def _plugin_connections(_req: dict[str, Any]) -> dict[str, Any]:
    """The header's plugin rows from this host's plugins: Connections and the Online tab's
    people (``bridge/status.rs`` joins every host's)."""
    from backend.uefn_plugins.plugin_host.services import attach_plugin_connections

    rows = attach_plugin_connections({})
    return {"plugin_connections": rows["plugin_connections"], "plugin_people": rows["plugin_people"]}


def _team_sync_flush(req: dict[str, Any]) -> dict[str, Any]:
    from backend.uefn_plugins.plugin_host import team_sync

    return team_sync.flush(req)


def _ids(argv: list[str], flag: str) -> set[str]:
    out: set[str] = set()
    for i, arg in enumerate(argv):
        if arg == flag and i + 1 < len(argv):
            out |= {part.strip().lower() for part in argv[i + 1].split(",") if part.strip()}
    return out


def _short_thread_waits() -> None:
    """Every coding agent's turn runs in this one process. A turn's start is hundreds of short
    file and database reads, and after each one it waits for its turn at the interpreter while
    any other thread computes: Python's 5 ms, on Windows' coarse clock about 100 ms for opening
    and reading one small file beside one busy thread. With 1 ms and Windows' 1 ms clock it is 9.

    Never below 1 ms: Windows waits in whole milliseconds, so less is no wait at all, and every
    waiting thread then takes a processor core for itself (12 threads: 7 cores)."""
    sys.setswitchinterval(0.001)
    if sys.platform == "win32":
        import ctypes

        ctypes.WinDLL("winmm").timeBeginPeriod(1)  # for this process, until it ends


def main(argv: list[str] | None = None) -> int:
    """``--plugin-host [--only a,b] [--skip c]``. stdout is the contract's: what a plugin
    prints goes to stderr instead."""
    argv = list(sys.argv[1:] if argv is None else argv)
    # numpy loads on first use (a search), not here: 20 MB of OpenBLAS no turn needs. Its first
    # import once started OpenBLAS threads under the Windows loader lock, raced another
    # thread's DLL load and hung the first agent turn; one BLAS thread starts none (the built
    # app's frontend/__main__.py sets the same), and the request pipe is off descriptor 0
    # (private_stdin below), so nothing waits on its lock either.
    os.environ.setdefault("OPENBLAS_NUM_THREADS", "1")
    _short_thread_waits()
    from frontend.error_log import install_crash_hooks

    install_crash_hooks()  # what kills a plugin's own thread shows in Settings → Errors
    only, skip = _ids(argv, "--only"), _ids(argv, "--skip")
    out = sys.stdout
    sys.stdout = sys.stderr
    if only or skip:
        _only_these(only, skip)
    host = Host(out, handlers(only, skip))
    from backend.uefn_plugins.plugin_host import panel_methods

    panel_methods.emit = lambda event: host.send({"t": "event", "event": event})
    from backend.uefn_plugins.plugin_host import events

    # A plugin's UI pushes reach the windows through the Rust backend.
    events.push_ui_event = lambda event: host.send({"t": "event", "event": event})
    # Its notifications too ("a teammate asks you to release a lock"): this process has no window.
    from frontend import notifications

    notifications.to_app = lambda event: host.send({"t": "event", "event": event})
    from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded_async
    from frontend import heap_trim

    heap_trim.keep_giving_back()
    if not only:
        # The plugin loader and the tool server below both import the tool modules; started
        # together they met in a _ModuleLock deadlock (CI Ubuntu 24.04) and the tool server never
        # started ("Ducky's tools didn't start"). Loaded once here, both threads find them ready.
        import backend.tools.panel  # noqa: F401
    ensure_plugins_loaded_async()
    from backend.uefn_plugins.plugin_host.folders import watch_moved_plugins

    watch_moved_plugins()  # a teammate's pull moved a plugin's folders: it restarts on the new files
    if not only:
        threading.Thread(target=_start_tool_server, daemon=True, name="plugin-host-tool-server").start()
        from backend.uefn_plugins.plugin_host import team_sync

        team_sync.start_soon()  # every start of this host, a restart too: the rounds run here
    # The request pipe on a descriptor of its own, standard input on NUL: a child process
    # (a coding agent turn's `git status`) inherited the pipe the main thread sits reading,
    # and on Windows hung until the next request came. Dec 4 2026: every coding agent turn
    # in a git folder sat on it forever.
    from backend.uefn_plugins.plugin_host.stdin import private_stdin

    pipe = private_stdin()
    host.serve(io.TextIOWrapper(pipe, encoding="utf-8") if pipe is not None else sys.stdin)
    from backend.uefn_plugins.plugin_host import crash_guard

    crash_guard.closing_on_purpose()  # Ducky closed the pipe: a plugin still loading crashed nothing
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

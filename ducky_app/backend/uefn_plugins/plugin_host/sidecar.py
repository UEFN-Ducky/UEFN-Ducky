"""``--plugin-host``: the plugin host on its own, speaking JSON lines to the Rust backend.

Requests come on stdin, one JSON object a line: ``{"id": 7, "op": "call_tool", ...}``.
Each answer is one line on stdout with the same id: ``{"id": 7, "ok": true, "result": ...}``
or ``{"id": 7, "ok": false, "error": "..."}``. A line without an id is an event the host
sends on its own: ``{"t": "event", "event": {...}}`` (a plugin's UI push).

Ops (``crates/backend/src/plugins/sidecar.rs`` is the other end):

- ``hello``: ``{"protocol": 1, "pid": ..., "only": [...], "skip": [...]}``
- ``status``: ``{"ui_ready": bool, "ready": bool}``
- ``list_tools``: every Store plugin tool, ``{"name", "plugin", "description", "inputSchema"}``
- ``call_tool``: ``{"name", "arguments"}`` -> the tool's own answer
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

Each request runs on its own thread, so a slow tool never holds the next call. The plugin
API (``register(api)``, ``api.tool()``, panel RPC, data scopes) is unchanged: plugins run
here exactly as they ran in the app process.
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
import threading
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
    return asyncio.run(tool.run(dict(req.get("arguments") or {})))


def _panel_rpc(req: dict[str, Any]) -> Any:
    from backend.uefn_plugins.plugin_host.panel_rpc import call_panel_rpc

    return call_panel_rpc(str(req.get("plugin_id") or ""), str(req.get("method") or ""), req.get("params") or {})


def _status(_req: dict[str, Any]) -> dict[str, bool]:
    from backend.uefn_plugins.plugin_host.boot import plugins_ready, plugins_ui_ready

    return {"ui_ready": plugins_ui_ready(), "ready": plugins_ready()}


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

    def send(self, row: dict[str, Any]) -> None:
        line = json.dumps(row, default=str, separators=(",", ":"))
        with self._write:
            self.out.write(line + "\n")
            self.out.flush()

    def answer(self, req: dict[str, Any]) -> None:
        rid = req.get("id")
        handler = self.handlers.get(str(req.get("op") or ""))
        try:
            if handler is None:
                raise ValueError(f"unknown op: {req.get('op')!r}")
            self.send({"id": rid, "ok": True, "result": handler(req)})
        except BaseException as exc:  # noqa: BLE001 — every failure is the caller's answer
            self.send({"id": rid, "ok": False, "error": str(exc) or type(exc).__name__})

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
    }


def _ids(argv: list[str], flag: str) -> set[str]:
    out: set[str] = set()
    for i, arg in enumerate(argv):
        if arg == flag and i + 1 < len(argv):
            out |= {part.strip().lower() for part in argv[i + 1].split(",") if part.strip()}
    return out


def main(argv: list[str] | None = None) -> int:
    """``--plugin-host [--only a,b] [--skip c]``. stdout is the contract's: what a plugin
    prints goes to stderr instead."""
    argv = list(sys.argv[1:] if argv is None else argv)
    only, skip = _ids(argv, "--only"), _ids(argv, "--skip")
    out = sys.stdout
    sys.stdout = sys.stderr
    if only or skip:
        _only_these(only, skip)
    host = Host(out, handlers(only, skip))
    from backend.uefn_plugins.plugin_host import panel_methods

    panel_methods.emit = lambda event: host.send({"t": "event", "event": event})
    try:
        from frontend.ui_web.agent_turns import push

        # A plugin's UI pushes reach the windows through the Rust backend.
        push.push_ui_event = lambda event: host.send({"t": "event", "event": event})
    except Exception:  # noqa: BLE001 — tools still work without pushes
        pass
    from backend.uefn_plugins.plugin_host.boot import ensure_plugins_loaded_async

    ensure_plugins_loaded_async()
    host.serve(sys.stdin)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

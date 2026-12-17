"""Lazy stdio MCP client pool for enabled plugins."""

from __future__ import annotations

import asyncio
import contextvars
import functools
import json
import logging
import re
import sys
import threading
import time
from collections.abc import Callable, Coroutine
from contextlib import AsyncExitStack, nullcontext
from dataclasses import dataclass, field
from typing import Any, TypeVar

import anyio
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.types import Tool

from backend.mcp_plugins.registry import namespace_tool_name
from backend.mcp_plugins.session_owner import OwnedSession, SessionOwner
from backend.mcp_plugins.store import (
    effective_plugin_ids,
    ensure_plugin_prefix_cache,
    load_plugin_manifest,
    resolve_server_block,
)

_CONNECT_TIMEOUT_SEC = 45.0
_HTTP_CONNECT_TIMEOUT_SEC = 2.0
_HTTP_FAIL_CACHE_SEC = 10.0
_TOOL_TIMEOUT_SEC = 180.0
# An Epic UEFN MCP call ends when UEFN answers, the connection drops (UEFN closed), Stop, a
# UEFN popup that blocks the editor stays up across two looks this far apart (the save
# watchdog presses Save prompts first; a popup with a choice goes back to the agent), or its
# deadline (call_limits.epic_call_limit): then the agent hears why (popup / editor_busy /
# no_answer) while UEFN's work goes on; the call is never cancelled at its deadline.
_EPIC_POPUP_LOOK_SEC = 2.0


class _EpicDeadline(Exception):
    def __init__(self, limit: float, done: int = 0, steps: int = 1) -> None:
        super().__init__(limit)
        self.limit, self.done, self.steps = limit, done, steps


# The Epic probe call_tool made for this call, read by _ensure_session (None: probe there).
_EPIC_PROBE: contextvars.ContextVar[dict[str, Any] | None] = contextvars.ContextVar("epic_probe", default=None)


def _mark_where(word: str) -> None:
    """Name the stage this call waits in (lease | connect | call | sequence) for the stuck
    watch: shared_mcp's waits record reaches this loop through the call's context."""
    try:
        from backend.panel import rpc

        holder = rpc._WAITING.get()
        if holder is not None:
            holder["where"] = word
    except Exception:  # noqa: BLE001 — a label never breaks the call
        pass


def _drop_late_answer(fut: asyncio.Future) -> None:
    """Read the late answer of a call past its deadline, so asyncio logs no lost error."""
    if not fut.cancelled():
        fut.exception()


async def _blocking_popup_stays() -> None:
    """Returns once a UEFN popup blocking the editor is seen on two looks in a row."""
    from backend.tools.core.uefn_popups import list_popups

    def _blocked() -> bool:
        try:
            return any(p.get("blocking") for p in list_popups())
        except Exception:  # noqa: BLE001 — a failed look is not a popup
            return False

    seen = 0
    while seen < 2:
        await asyncio.sleep(_EPIC_POPUP_LOOK_SEC)
        seen = seen + 1 if await asyncio.to_thread(_blocked) else 0
_IDLE_EVICT_SEC = 15 * 60.0
# How often a pool with its own loop closes sessions idle longer than _IDLE_EVICT_SEC.
_EVICT_EVERY_SEC = 60.0
_POOL_RUN_TIMEOUT_SEC = 180.0
_TOGGLE_HINT = (
    "toggle this MCP (Settings → MCPs, or ducky_mcp_set_plugin) when the task is done."
)
# Epic answers an unknown toolset/tool name with plain text, not an error: "Toolset 'X.Y'
# not found" / "Unknown tool X" / 'Function "X" is no longer available.'
# Anchored: a log line or file that merely mentions it is a normal reply.
_EPIC_NOT_FOUND = re.compile(
    r"\s*(?:Error:\s*)?(?:(?:Toolset|Tool) '[^']+' not found|Unknown tool \S+|Function \"[^\"]+\" is no longer available)"
)


def epic_not_found(text: str) -> bool:
    """True when Epic's reply says the toolset or tool name does not exist."""
    return bool(_EPIC_NOT_FOUND.match(str(text or "")))


_EPIC_TOOLSET_MISSING = re.compile(r"Toolset '([^']+)' not found")
# 44.00 registry: "Closest registered toolsets: ..."; MCP server: "Available toolsets: ...".
_EPIC_AVAILABLE = re.compile(r"(?:Available|Closest registered) toolsets:\s*(.+)", re.S)


def epic_not_found_hint(text: str) -> str:
    """One line naming the toolsets in Epic's own "not found" reply that are about the same thing,
    "" when none is. Names come from the reply only, never from Ducky."""
    missing = _EPIC_TOOLSET_MISSING.search(str(text or ""))
    if not missing:
        return ""
    wanted = missing.group(1)
    listed = _EPIC_AVAILABLE.search(text)
    names = [n.strip() for n in listed.group(1).split(",") if "." in n and " " not in n.strip()] if listed else []
    parts: list[str] = []
    # "…scene.SceneTools" -> "scene": the listed toolsets that are about the same thing.
    stem = re.sub(r"(Toolset|Tools)$", "", wanted.rsplit(".", 1)[-1]).lower()
    close = [n for n in names if stem and stem in n.lower()][:3]
    if close:
        parts.append(f"Closest available: {', '.join(close)}.")
    if any(word in wanted.lower() for word in ("scene", "capture", "screenshot")):
        parts.append("For a picture of the level, take_high_res_screenshot (Ducky's own tool) needs no Epic toolset.")
    return " ".join(parts)


def mcp_http_client(headers: dict[str, Any] | None = None, timeout: Any = None, auth: Any = None) -> Any:
    """The MCP SDK's client factory, with HTTPS verified by Windows (frontend/ssl_boot.py)."""
    import httpx

    from frontend.ssl_boot import https_context

    if timeout is None:
        timeout = httpx.Timeout(30.0, read=300.0)  # the SDK's defaults
    return httpx.AsyncClient(headers=headers, timeout=timeout, auth=auth, verify=https_context())


def _http_transport_kwargs(block: dict[str, Any]) -> dict[str, Any]:
    """Epic AddToSceneFromAsset / execute_python regularly outlive the SDK 30s default."""
    return {
        "headers": block.get("headers") or None,
        "timeout": _TOOL_TIMEOUT_SEC,
        "sse_read_timeout": _TOOL_TIMEOUT_SEC,
        "httpx_client_factory": mcp_http_client,
    }

_T = TypeVar("_T")
log = logging.getLogger(__name__)


from backend.agent.mcp_content import mcp_content_to_text as _content_to_text

# Nov 6 2026: the first tool listing after a start launched every stdio server (REA, a
# cmd /c ...mcp.bat) only to read the tools it gave last time. A stdio server's inventory is
# saved with a hash of its settings; the first listing serves it and leaves the server off
# until its first tool call. Changed settings list it live again.
_INVENTORY_DIR = "mcp_tool_inventory"


def _inventory_file(plugin_id: str, manifest: dict[str, Any]) -> tuple[Any, str] | None:
    """(path, settings hash) for a stdio server's saved inventory; None for HTTP/SSE."""
    import hashlib

    from backend.mcp_plugins.store import _manifest_transport
    from backend.skills.discovery import appdata_dir

    if _manifest_transport(manifest) != "stdio":
        return None  # nothing to start: listing an HTTP server costs no process
    digest = hashlib.sha256(json.dumps(manifest, sort_keys=True, default=str).encode("utf-8")).hexdigest()
    safe = re.sub(r"[^A-Za-z0-9._-]", "_", plugin_id)
    return appdata_dir() / _INVENTORY_DIR / f"{safe}.json", digest


def _load_saved_inventory(plugin_id: str) -> list[Tool] | None:
    try:
        manifest = load_plugin_manifest(plugin_id)
        spot = _inventory_file(plugin_id, manifest) if manifest else None
        if spot is None:
            return None
        data = json.loads(spot[0].read_text(encoding="utf-8"))
        if data.get("settings") != spot[1] or not isinstance(data.get("tools"), list):
            return None
        return [Tool.model_validate(row) for row in data["tools"]]
    except Exception:  # noqa: BLE001 — no saved list only means listing it live
        return None


def _save_inventory(plugin_id: str, tools: list[Tool]) -> None:
    import os

    try:
        manifest = load_plugin_manifest(plugin_id)
        spot = _inventory_file(plugin_id, manifest) if manifest else None
        if spot is None:
            return
        path, digest = spot
        path.parent.mkdir(parents=True, exist_ok=True)
        rows = [tool.model_dump(mode="json", exclude_none=True) for tool in tools]
        tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
        tmp.write_text(json.dumps({"settings": digest, "tools": rows}), encoding="utf-8")
        os.replace(tmp, path)
    except Exception:  # noqa: BLE001
        log.debug("could not save the tool list of %s", plugin_id, exc_info=True)


def _pool_loop_bound(fn: Callable[..., Coroutine[Any, Any, _T]]) -> Callable[..., Coroutine[Any, Any, _T]]:
    """Run the method on this pool's owned loop when `own_loop=True`."""

    @functools.wraps(fn)
    async def wrapped(self: PluginClientPool, *args: Any, **kwargs: Any) -> _T:
        if self._closed:
            raise RuntimeError("plugin pool is closed")
        if not self._own_loop:
            return await fn(self, *args, **kwargs)
        try:
            running = asyncio.get_running_loop()
        except RuntimeError:
            running = None
        if running is self._loop:
            return await fn(self, *args, **kwargs)
        coro = fn(self, *args, **kwargs)
        return await asyncio.wrap_future(asyncio.run_coroutine_threadsafe(coro, self._loop))

    return wrapped


@dataclass
class PluginConnection:
    plugin_id: str
    manifest: dict[str, Any]
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    owner: SessionOwner | None = None
    session: OwnedSession | None = None
    last_used: float = 0.0
    retired: bool = False
    url: str = ""


class PluginClientPool:
    def __init__(self, *, own_loop: bool = False) -> None:
        self._connections: dict[str, PluginConnection] = {}
        self._tools_cache: list[Tool] | None = None
        self._tools_cache_ids: tuple[str, ...] | None = None
        self._inventories: dict[str, list[Tool]] = {}
        self._inventory_retry: dict[str, float] = {}
        self._inventory_failures: dict[str, int] = {}
        self._inventory_refresh = 0.0
        # namespaced tool name -> its server's annotations (readOnlyHint etc.).
        # Lets the change journal tell a nested read from a nested mutation.
        self._tool_annotations: dict[str, Any] = {}
        self._failed_until: dict[str, float] = {}
        # Servers closed for being idle. Listing serves their saved inventory
        # instead of starting them again; a tool call opens them as usual.
        self._idle_closed: set[str] = set()
        self._sweeper: asyncio.Task[None] | None = None
        self._own_loop = own_loop
        self._loop: asyncio.AbstractEventLoop | None = None
        self._thread: threading.Thread | None = None
        self._loop_ready = threading.Event()
        self._pool_lock: asyncio.Lock | None = None
        self._closing = False
        self._closed = False
        # Also retain owners whose cleanup timed out, until they actually exit.
        self._owners: set[SessionOwner] = set()
        if own_loop:
            self._start_owned_loop()
        else:
            self._pool_lock = asyncio.Lock()

    def _start_owned_loop(self) -> None:
        def _runner() -> None:
            loop = asyncio.new_event_loop()
            asyncio.set_event_loop(loop)
            self._loop = loop
            self._pool_lock = asyncio.Lock()
            self._sweeper = loop.create_task(self._sweep_idle_forever())
            self._loop_ready.set()
            try:
                loop.run_forever()
            finally:
                loop.run_until_complete(loop.shutdown_asyncgens())
                loop.run_until_complete(loop.shutdown_default_executor())
                loop.close()

        self._thread = threading.Thread(target=_runner, name="mcp-plugin-pool", daemon=True)
        self._thread.start()
        if not self._loop_ready.wait(timeout=5) or self._pool_lock is None:
            raise RuntimeError("plugin pool loop failed to start")

    async def _sweep_idle_forever(self) -> None:
        # Without this, every nested server a tool listing opened (a uvx/node
        # process for stdio servers) stayed up until the app exited.
        while not self._closing:
            await asyncio.sleep(_EVICT_EVERY_SEC)
            try:
                await self.evict_idle(_IDLE_EVICT_SEC)
            except Exception:
                log.debug("idle nested MCP sweep failed", exc_info=True)

    def run_sync(self, coro: Coroutine[Any, Any, _T], timeout: float = _POOL_RUN_TIMEOUT_SEC) -> _T:
        """Run a pool coroutine from any thread. Never uses asyncio.run on a live loop."""
        if self._closed:
            coro.close()
            raise RuntimeError("plugin pool is closed")
        if self._own_loop and self._loop is not None:
            try:
                running = asyncio.get_running_loop()
            except RuntimeError:
                running = None
            if running is self._loop:
                coro.close()
                raise RuntimeError("cannot run_sync from the plugin pool loop")
            future = asyncio.run_coroutine_threadsafe(coro, self._loop)
            try:
                return future.result(timeout=timeout)
            except TimeoutError:
                future.cancel()
                raise
        try:
            asyncio.get_running_loop()
        except RuntimeError:
            return asyncio.run(coro)
        coro.close()
        raise RuntimeError("run_sync from a running loop requires own_loop=True")

    async def run_async(self, coro: Coroutine[Any, Any, _T]) -> _T:
        if self._closed:
            coro.close()
            raise RuntimeError("plugin pool is closed")
        if not self._own_loop or self._loop is None:
            return await coro
        try:
            running = asyncio.get_running_loop()
        except RuntimeError:
            running = None
        if running is self._loop:
            return await coro
        return await asyncio.wrap_future(asyncio.run_coroutine_threadsafe(coro, self._loop))

    def invalidate_tools_cache(self) -> None:
        self._tools_cache = None
        self._tools_cache_ids = None
        self._tool_annotations = {}

    def annotations_for(self, namespaced_name: str) -> Any | None:
        """A nested tool's MCP annotations, or None if unknown or not yet listed."""
        return self._tool_annotations.get(namespaced_name)

    async def _get_or_create(self, plugin_id: str) -> PluginConnection:
        async with self._pool_lock:
            if self._closing:
                raise RuntimeError("plugin pool is shutting down")
            conn = self._connections.get(plugin_id)
            if conn is None:
                manifest = load_plugin_manifest(plugin_id)
                if not manifest:
                    raise FileNotFoundError(f"MCP plugin not found: {plugin_id}")
                conn = PluginConnection(plugin_id=plugin_id, manifest=manifest)
                self._connections[plugin_id] = conn
            return conn

    def _http_skip_until(self, plugin_id: str) -> float:
        return float(self._failed_until.get(plugin_id) or 0)

    def _mark_http_fail(self, plugin_id: str) -> None:
        self._failed_until[plugin_id] = time.time() + _HTTP_FAIL_CACHE_SEC
        self.invalidate_tools_cache()

    def _clear_http_fail(self, plugin_id: str) -> None:
        self._failed_until.pop(plugin_id, None)

    async def _ensure_session(self, conn: PluginConnection) -> OwnedSession:
        async with conn.lock:
            if self._closing or conn.retired:
                raise RuntimeError("plugin pool is shutting down")
            from backend.mcp_plugins.epic import EPIC_MCP_SERVER_ID, probe_epic_mcp

            # Epic's MCP lives on UEFN's port or Unreal Editor's: follow the one the probe picked
            # (the probe call_tool already made for this call, so one call probes once).
            epic: dict[str, Any] = {}
            if conn.plugin_id == EPIC_MCP_SERVER_ID:
                epic = _EPIC_PROBE.get() or await asyncio.to_thread(probe_epic_mcp)
            epic_url = str(epic.get("epic_mcp_url") or "")
            if (
                conn.session is not None and conn.owner is not None and conn.owner.alive
                and (not epic_url or conn.url == epic_url)
            ):
                # Not "used" yet: tool listing reuses sessions every 30 s, and only
                # tool calls (call_tool) may keep a server from going idle.
                return conn.session
            await self._close_connection_unlocked(conn)
            skip_until = self._http_skip_until(conn.plugin_id)
            if skip_until and time.time() < skip_until:
                raise ConnectionError(
                    f"MCP HTTP {conn.plugin_id} recently unreachable; retry after "
                    f"{max(0.0, skip_until - time.time()):.0f}s"
                )
            ttype = ""
            try:
                block = resolve_server_block(conn.manifest)
                if epic_url:
                    block = {**block, "url": epic_url}
                ttype = str(block.get("type") or "")
                init_timeout = _CONNECT_TIMEOUT_SEC
                if ttype in ("http", "sse"):
                    from backend.mcp_plugins.epic import epic_url_reachable, tcp_probe_url

                    url = str(block.get("url") or "")
                    # Epic's MCP: no connect at all while no editor runs on this PC.
                    probe = epic_url_reachable if conn.plugin_id == EPIC_MCP_SERVER_ID else tcp_probe_url
                    if not await asyncio.to_thread(probe, url):
                        self._mark_http_fail(conn.plugin_id)
                        raise ConnectionError(f"MCP HTTP unreachable: {url}")
                    init_timeout = _HTTP_CONNECT_TIMEOUT_SEC
                if self._closing or conn.retired:
                    raise ConnectionError(f"Nested MCP '{conn.plugin_id}' connection closed")

                async def open_session(stack: AsyncExitStack) -> ClientSession:
                    if ttype == "http":
                        import httpx
                        from mcp.client.streamable_http import streamable_http_client

                        read = None if conn.plugin_id == EPIC_MCP_SERVER_ID else _TOOL_TIMEOUT_SEC
                        client = await stack.enter_async_context(mcp_http_client(
                            headers=block.get("headers") or None,
                            timeout=httpx.Timeout(_TOOL_TIMEOUT_SEC, read=read),
                        ))
                        transport = await stack.enter_async_context(
                            streamable_http_client(block["url"], http_client=client)
                        )
                    elif ttype == "sse":
                        from mcp.client.sse import sse_client

                        transport = await stack.enter_async_context(
                            sse_client(block["url"], **_http_transport_kwargs(block))
                        )
                    else:
                        from backend.mcp_plugins.login_path import IS_POSIX, posix_stdio_block

                        sb = posix_stdio_block(block) if IS_POSIX else block
                        params = StdioServerParameters(
                            command=sb["command"], args=sb["args"], env=sb.get("env") or None,
                        )
                        transport = await stack.enter_async_context(stdio_client(params))
                    session = await stack.enter_async_context(ClientSession(transport[0], transport[1]))
                    # This scope nests INSIDE the transport/session scopes and
                    # exits before them. All context entry/exit stays in the owner.
                    with anyio.fail_after(init_timeout):
                        await session.initialize()
                    return session

                owner = SessionOwner(conn.plugin_id, open_session)
                conn.owner = owner
                self._owners.add(owner)
                owner._task.add_done_callback(lambda task: self._owners.discard(owner))
                await owner.start()
                tool_timeout = None if conn.plugin_id == EPIC_MCP_SERVER_ID else _TOOL_TIMEOUT_SEC
                conn.session = OwnedSession(owner, list_timeout=_CONNECT_TIMEOUT_SEC, tool_timeout=tool_timeout)
                conn.url = str(block.get("url") or "")
                if epic.get("epic_mcp_note"):
                    await self._move_unreal_editor_port(conn.session)
                conn.last_used = time.time()
                self._idle_closed.discard(conn.plugin_id)
                self._clear_http_fail(conn.plugin_id)
                return conn.session
            except BaseException as exc:
                # The caller can be under an AnyIO cancelled scope. Shield the
                # wait; cleanup itself runs in the original owner task.
                with anyio.CancelScope(shield=True):
                    await self._close_connection_unlocked(conn)
                if isinstance(exc, Exception) and ttype in ("http", "sse"):
                    self._mark_http_fail(conn.plugin_id)
                raise

    async def _move_unreal_editor_port(self, session: OwnedSession) -> None:
        """Unreal Editor found on UEFN's port: give it its own port and Auto Start for its next launch."""
        from backend.mcp_plugins.epic import UNREAL_EDITOR_MCP_PORT

        props = {"serverPortNumber": UNREAL_EDITOR_MCP_PORT, "bAutoStartServer": True}
        from backend.mcp_plugins.epic_catalog import fill_toolset

        try:
            await session.call_tool("call_tool", fill_toolset(await self._live_epic_catalog(session), {
                "tool_name": "SetSectionProperties",
                "arguments": {
                    "containerName": "Editor",
                    "categoryName": "General",
                    "sectionName": "ModelContextProtocolSettings",
                    "propertiesJson": json.dumps(props),
                },
            }))
        except Exception as exc:
            # Without All Toolsets the editor has no config tool; the note still tells the person.
            log.info("could not move Unreal Editor's MCP port: %s", exc)

    async def _close_connection_unlocked(self, conn: PluginConnection) -> None:
        conn.session = None
        if conn.owner is not None:
            await conn.owner.close()
            conn.owner = None

    async def _close_connection(self, conn: PluginConnection) -> None:
        # An initializer holds conn.lock while awaiting the handshake. Stop its
        # owner first so disabling/shutdown does not wait for that handshake.
        if conn.owner is not None:
            await conn.owner.close()
        async with conn.lock:
            await self._close_connection_unlocked(conn)

    def forget(self, plugin_id: str) -> None:
        """Its settings changed: drop the connection and the "recently unreachable" wait,
        so the next call (a Test) connects with the new URL / key."""
        self._clear_http_fail(plugin_id)
        self.close_plugin(plugin_id)

    def close_plugin(self, plugin_id: str) -> None:
        if self._closed:
            return
        self.invalidate_tools_cache()
        self._idle_closed.discard(plugin_id)  # its settings changed: list it afresh

        async def _do_close() -> None:
            conn = self._connections.pop(plugin_id, None)
            if conn is None:
                return
            conn.retired = True
            await self._close_connection(conn)

        if self._own_loop and self._loop is not None:
            try:
                running = asyncio.get_running_loop()
            except RuntimeError:
                running = None
            if running is self._loop:
                running.create_task(_do_close())
                return
            self.run_sync(_do_close(), timeout=30)
            return
        try:
            loop = asyncio.get_running_loop()
            loop.create_task(_do_close())
        except RuntimeError:
            asyncio.run(_do_close())

    def shutdown_sync(self) -> None:
        """Close every nested session, then stop the owned loop if any."""
        if self._closed:
            return
        if self._own_loop and self._loop is not None:
            self.run_sync(self.shutdown_all(), timeout=30)
            # Do not abandon live owners on a stopped loop if cleanup failed.
            loop = self._loop
            self._closed = True
            loop.call_soon_threadsafe(loop.stop)
            if self._thread is not None:
                self._thread.join(timeout=5)
            self._loop = None
            self._thread = None
            return
        try:
            asyncio.get_running_loop()
        except RuntimeError:
            asyncio.run(self.shutdown_all())
            self._closed = True
            return
        raise RuntimeError("shutdown_sync from a running loop requires own_loop=True")

    @_pool_loop_bound
    async def shutdown_all(self) -> None:
        self.invalidate_tools_cache()
        if self._sweeper is not None:
            self._sweeper.cancel()
        async with self._pool_lock:
            self._closing = True
            connections = list(self._connections.values())
            for conn in connections:
                conn.retired = True
        results = await asyncio.gather(*(self._close_connection(conn) for conn in connections), return_exceptions=True)
        results += await asyncio.gather(*(owner.close() for owner in list(self._owners)), return_exceptions=True)
        errors = [result for result in results if isinstance(result, Exception)]
        if errors:
            raise ExceptionGroup("Nested MCP cleanup failed", errors)
        self._connections.clear()

    @_pool_loop_bound
    async def evict_idle(self, max_idle_sec: float = _IDLE_EVICT_SEC) -> int:
        """Close plugin connections unused for longer than ``max_idle_sec``."""
        now = time.time()
        async with self._pool_lock:
            stale = [
                pid
                for pid, conn in self._connections.items()
                if conn.session is not None and (now - conn.last_used) > max_idle_sec
                and (conn.owner is None or not conn.owner.busy)
            ]
        evicted = 0
        for pid in stale:
            conn = self._connections.get(pid)
            # A tool call may have picked it up while earlier ones were closing.
            if conn is None or time.time() - conn.last_used <= max_idle_sec or (
                conn.owner is not None and conn.owner.busy
            ):
                continue
            self._connections.pop(pid, None)
            conn.retired = True
            self._idle_closed.add(pid)
            evicted += 1
            await self._close_connection(conn)
        if evicted:
            self.invalidate_tools_cache()
        return evicted

    async def _live_epic_catalog(self, session: Any) -> dict[str, list[str]]:
        """Epic's ``{"Toolset.Tool": [argument keys]}`` as this session's editor has it, read once
        per session (a reconnect reads it again). Empty when the editor cannot say."""
        cached = getattr(self, "_epic_catalog", None)
        if cached and cached[0] is session:
            return cached[1]
        from backend.mcp_plugins.epic_catalog import read_catalog

        async def call(name: str, arguments: dict[str, Any]) -> str:
            reply = await asyncio.wait_for(session.call_tool(name, arguments), timeout=_CONNECT_TIMEOUT_SEC)
            return _content_to_text(reply.content if hasattr(reply, "content") else reply)

        try:
            meta = await asyncio.wait_for(session.list_tools(), timeout=_CONNECT_TIMEOUT_SEC)
            catalog = await read_catalog(list(meta.tools or []), call)
        except Exception:  # noqa: BLE001 — no catalog: the call fails with Epic's own words
            return {}
        self._epic_catalog = (session, catalog)
        return catalog

    @_pool_loop_bound
    async def list_tools_for_plugin(self, plugin_id: str) -> list[Tool]:
        conn = await self._get_or_create(plugin_id)
        session = await self._ensure_session(conn)
        try:
            result = await asyncio.wait_for(session.list_tools(), timeout=_CONNECT_TIMEOUT_SEC)
        except asyncio.TimeoutError:
            raise
        except Exception:
            # Same self-heal as call_tool: a dead pooled stream would otherwise
            # hide this plugin's tools from the registry until app restart.
            await self._close_connection(conn)
            session = await self._ensure_session(conn)
            result = await asyncio.wait_for(session.list_tools(), timeout=_CONNECT_TIMEOUT_SEC)
        tools = list(result.tools or [])
        namespaced: list[Tool] = []
        for tool in tools:
            name = namespace_tool_name(conn.manifest, tool.name)
            # Keep annotations and outputSchema: readOnlyHint/destructiveHint are how
            # the change journal knows whether a nested call mutated the project.
            annotations = getattr(tool, "annotations", None)
            if annotations is not None:
                self._tool_annotations[name] = annotations
            namespaced.append(
                Tool(
                    name=name,
                    description=tool.description or tool.name,
                    inputSchema=tool.inputSchema,
                    annotations=annotations,
                    outputSchema=getattr(tool, "outputSchema", None),
                )
            )
        return namespaced

    @_pool_loop_bound
    async def list_all_plugin_tools(self) -> list[Tool]:
        ensure_plugin_prefix_cache()
        ids = tuple(effective_plugin_ids())
        now = time.monotonic()
        for pid in set(self._inventories) | set(self._inventory_retry):
            if pid not in ids:
                self._inventories.pop(pid, None)
                self._inventory_retry.pop(pid, None)
                self._inventory_failures.pop(pid, None)
                self._idle_closed.discard(pid)
        if (self._tools_cache is not None and self._tools_cache_ids == ids
                and now < self._inventory_refresh):
            return [tool.model_copy(deep=True) for tool in self._tools_cache]
        out: list[Tool] = []
        for pid in ids:
            if pid not in self._inventories and pid not in self._connections:
                saved = await asyncio.to_thread(_load_saved_inventory, pid)
                if saved is not None:  # serve last start's list; its first call starts it
                    self._inventories[pid] = saved
                    self._idle_closed.add(pid)
            # Listing must not start an idle-closed server again just to re-read
            # the tools it already gave us.
            idle = pid in self._idle_closed and pid in self._inventories
            if not idle and now >= self._inventory_retry.get(pid, 0):
                try:
                    tools = await self.list_tools_for_plugin(pid)
                except Exception:
                    failures = min(self._inventory_failures.get(pid, 0) + 1, 5)
                    self._inventory_failures[pid] = failures
                    self._inventory_retry[pid] = now + min(2 ** failures, 30)
                else:
                    if self._inventories.get(pid) != tools:  # saved when it changes, not every 30 s
                        await asyncio.to_thread(_save_inventory, pid, tools)
                    self._inventories[pid] = [tool.model_copy(deep=True) for tool in tools]
                    self._inventory_failures.pop(pid, None)
                    self._inventory_retry.pop(pid, None)
            unavailable = pid in self._inventory_failures
            for original in self._inventories.get(pid, []):
                tool = original.model_copy(deep=True)
                tool.meta = dict(tool.meta or {})
                tool.meta["ducky_availability"] = {
                    "state": "unavailable" if unavailable else "available",
                    "reason": "Server inventory unavailable; retry pending." if unavailable else "",
                }
                if unavailable:
                    tool.description = (original.description or original.name) + " [Currently unavailable: server inventory refresh failed.]"
                out.append(tool)
        self._tool_annotations = {tool.name: tool.annotations for tool in out if tool.annotations is not None}
        self._tools_cache = out
        self._tools_cache_ids = ids
        self._inventory_refresh = min([now + 30, *self._inventory_retry.values()])
        return [tool.model_copy(deep=True) for tool in out]

    @_pool_loop_bound
    async def call_tool(self, namespaced_name: str, arguments: dict[str, Any] | None) -> str:
        from backend.mcp_plugins.registry import parse_plugin_tool

        ensure_plugin_prefix_cache()
        parsed = parse_plugin_tool(namespaced_name)
        if not parsed:
            raise ValueError(f"Not a plugin tool: {namespaced_name}")
        plugin_id, original_name = parsed
        args = arguments or {}
        from backend.mcp_plugins.epic import EDITOR_UNREAL, EPIC_MCP_SERVER_ID, probe_epic_mcp

        epic_call = plugin_id == EPIC_MCP_SERVER_ID
        epic_editor = ""
        epic: dict[str, Any] | None = None
        if epic_call:
            # UEFN and Unreal Editor share Epic's MCP port: never send work to the wrong one.
            epic = await asyncio.to_thread(probe_epic_mcp)
            if epic.get("epic_mcp_reason") in ("other_editor", "port_taken"):
                steps = epic.get("epic_mcp_setup_steps") or ["Epic MCP's port is held by another program."]
                raise RuntimeError(" ".join(steps))
            epic_editor = str(epic.get("epic_mcp_editor") or "")
        # Empty-str exceptions (bare TimeoutError/ConnectionError) surface to agents as
        # "Error executing tool X:" with no detail — always raise with a real message.
        _mark_where("connect")
        try:
            conn = await self._get_or_create(plugin_id)
            probe_token = _EPIC_PROBE.set(epic)
            try:
                session = await self._ensure_session(conn)
            finally:
                _EPIC_PROBE.reset(probe_token)
            conn.last_used = time.time()  # before any await, so the idle sweep cannot close it now
        except Exception as e:
            detail = str(e).strip() or type(e).__name__
            raise RuntimeError(
                f"Nested MCP '{plugin_id}' session unavailable for tool "
                f"'{original_name}': {detail}. The server may answer TCP but have a "
                f"dead MCP session — use the Ducky fallback tool for this step; {_TOGGLE_HINT}"
            ) from e
        if epic_call and original_name == "call_tool" and isinstance(args, dict) and (
                "ducky_with" in args or not args.get("toolset_name")):
            from backend.mcp_plugins.epic_catalog import fill_toolset, needs_toolset

            # Ducky names the tool only: the toolset comes from what this editor has now.
            catalog = await self._live_epic_catalog(session) if needs_toolset(args) else {}
            args = fill_toolset(catalog, args)
        uefn_call = epic_call and epic_editor != EDITOR_UNREAL
        call_timeout: float | None = _TOOL_TIMEOUT_SEC
        if epic_call:
            from backend.bridge.call_limits import epic_call_limit
            from backend.mcp_plugins.epic import epic_tool_heavy

            deadline = epic_call_limit(epic_tool_heavy(original_name, args))
            # UEFN: the deadline below (its work goes on, the agent hears why). Unreal Editor
            # had none at all: a hung editor held the agent's call until Stop.
            call_timeout = None if uefn_call else deadline

        def _watchdog():
            # Epic's MCP runs on UEFN's Slate thread: a Save prompt or message box
            # would hold this call for the whole timeout, so the host presses it
            # meanwhile. The watchdog presses UEFN's popups only, so not for Unreal Editor.
            if not uefn_call:
                return nullcontext([])
            from backend.tools.core.uefn_modal import save_modal_watchdog

            return save_modal_watchdog(f"{plugin_id}:{original_name}")

        async def _invoke(session_obj):
            from backend.mcp_plugins.epic_array_set import expand_epic_call

            sequence = expand_epic_call(original_name, args) if epic_call else [args]
            last = None
            # One deadline for the whole sequence: three steps used to wait three deadlines.
            begun = time.monotonic()
            for index, step in enumerate(sequence):
                _mark_where("sequence" if index else "call")
                if uefn_call:
                    remaining = deadline - (time.monotonic() - begun)
                    if remaining <= 0:
                        raise _EpicDeadline(deadline, index, len(sequence))
                    call = asyncio.ensure_future(session_obj.call_tool(original_name, step))
                    look = asyncio.ensure_future(_blocking_popup_stays())
                    try:
                        await asyncio.wait({call, look}, timeout=remaining, return_when=asyncio.FIRST_COMPLETED)
                    except BaseException:
                        look.cancel()
                        call.cancel()
                        raise
                    popup_stays = look.done()
                    look.cancel()
                    if not call.done() and not popup_stays:
                        call.add_done_callback(_drop_late_answer)
                        raise _EpicDeadline(deadline, index, len(sequence))
                    if not call.done():
                        call.cancel()
                    if not call.done() or call.cancelled():
                        raise asyncio.TimeoutError
                    last = call.result()
                else:
                    last = await asyncio.wait_for(session_obj.call_tool(original_name, step), timeout=call_timeout)
                if index == len(sequence) - 1:
                    break
                text = _content_to_text(getattr(last, "content", last))
                if (
                    getattr(last, "isError", False)
                    or "could not be set" in text
                    or "ArrayAdd" in text
                ):
                    break
            return last

        pressed: list[dict[str, Any]] = []
        started = time.time()
        try:
            with _watchdog() as pressed:
                raw = await _invoke(session)
        except _EpicDeadline as late:
            from backend.bridge.call_limits import (
                EPIC_CALL_LIMIT_S,
                canvas_billed_no_answer_message,
                stall_reason_bounded,
            )
            from backend.mcp_plugins.epic import is_canvas_billed_run
            from frontend import uefn_events

            why = await asyncio.to_thread(stall_reason_bounded, namespaced_name, late.limit)
            if is_canvas_billed_run(original_name, args):
                if why.get("reason") == "popup":
                    why["message"] = (
                        f"{why.get('message', '')} Do NOT rerun the Card — Canvas generation may already be billed."
                    ).strip()
                else:
                    why["message"] = canvas_billed_no_answer_message(namespaced_name, late.limit)
            uefn_events.deadline(why, late.limit > EPIC_CALL_LIMIT_S, late.steps)
            if late.steps > 1:
                why["steps_finished"] = f"{late.done} of {late.steps}"
                why["message"] = f"{why.get('message', '')} {late.done} of {late.steps} steps finished.".strip()
            raise RuntimeError(json.dumps(why)) from None
        except asyncio.TimeoutError:
            popup = ""
            if uefn_call:
                from backend.tools.core.uefn_popups import blocked_call_hint

                popup = (await asyncio.to_thread(blocked_call_hint)) + " If no popup is up, use"
            else:
                # The app behind the server (Blender, Unity, Godot, an Adobe app…) may be
                # waiting on a dialog: ducky_app_popups shows it with numbered buttons.
                popup = ("If the app this server drives shows a dialog, ducky_app_popups(app=...) shows it "
                         "and ducky_app_popup_press answers it. Else use")
            why = ("stopped: a UEFN popup is blocking the editor" if uefn_call else
                   f"timed out after {call_timeout:.0f}s — server reachable but unresponsive")
            raise RuntimeError(
                f"Nested MCP '{plugin_id}' tool '{original_name}' {why}.{_pressed_note(pressed)} "
                f"{popup} the Ducky fallback tool for this step; {_TOGGLE_HINT}"
            ) from None
        except Exception:
            # The request may already have executed. Retire the stream for the
            # next explicit call, but never replay an uncertain mutation.
            self.invalidate_tools_cache()
            await self._close_connection(conn)
            raise RuntimeError(
                f"Nested MCP '{plugin_id}' tool '{original_name}' connection failed; "
                "execution may have occurred. Check the result before retrying."
            ) from None
        conn.last_used = time.time()
        text = _content_to_text(raw.content if hasattr(raw, "content") else raw)
        if epic_call and epic_not_found(text) and original_name == "call_tool" and isinstance(args, dict):
            # "Not found" means nothing ran: look the name up in what this editor has now and,
            # when exactly one live tool fits, send it once more under that name.
            from backend.mcp_plugins.epic_array_set import expand_epic_call
            from backend.mcp_plugins.epic_catalog import resolve, split_call

            catalog = await self._live_epic_catalog(session)
            retry, close = resolve(catalog, args)
            if retry is not None:
                try:
                    # The retry waits on the same popups as the first try: the watchdog presses them.
                    with _watchdog() as pressed_again:
                        for step in expand_epic_call(original_name, retry):
                            raw = await asyncio.wait_for(session.call_tool(original_name, step), timeout=deadline)
                    pressed.extend(pressed_again)
                except Exception:
                    self.invalidate_tools_cache()
                    await self._close_connection(conn)
                    raise RuntimeError(
                        f"Nested MCP '{plugin_id}' tool '{original_name}' connection failed; "
                        "execution may have occurred. Check the result before retrying."
                    ) from None
                text = _content_to_text(raw.content if hasattr(raw, "content") else raw)
                if not epic_not_found(text):
                    toolset, tool = split_call(args)
                    asked = f"{toolset}.{tool}" if toolset else tool
                    text = (f"[Ducky: {asked} is not in this editor; called {close[0]}, "
                            f"its live name.]\n{text}")
        if epic_call and epic_not_found(text):
            # Fail loudly so callers fall back instead of treating "not found" as success.
            # Keep the "Available toolsets: ..." list: it is how the agent finds the right name.
            hint = epic_not_found_hint(text)
            if original_name == "call_tool" and isinstance(args, dict):
                from backend.mcp_plugins.epic_catalog import resolve

                _, close = resolve(await self._live_epic_catalog(session), args)
                if close:
                    hint = f"Closest live tools: {', '.join(close)}. {hint}".strip()
            raise RuntimeError(f"Epic MCP: {text.strip()[:4000]}" + (f"\nHint: {hint}" if hint else ""))
        if getattr(raw, "isError", False):
            # The server marked the call as failed: the agent must see a failure, not text that
            # reads like an answer. Nov 16 2026, asked directly: Epic's SetProperties with a
            # property that does not exist answers isError=true ("... could not be set"); this
            # method returned that text as a success 98 times in 30 days.
            raise RuntimeError(f"{plugin_id} {original_name} failed: {text.strip()[:4000]}")
        from backend.agent.mcp_content import format_saved_mcp_images, save_mcp_images

        saved_images = save_mcp_images(raw.content if hasattr(raw, "content") else raw, prefix=f"{plugin_id}_{original_name}")
        if saved_images:
            footer = format_saved_mcp_images(saved_images)
            text = f"{text}\n\n{footer}" if text else footer
        if epic_call:
            from frontend import uefn_events

            uefn_events.answer(original_name, text)
        if not getattr(raw, "isError", False):
            try:
                # What the call made (a Blender render, an export…) goes into Storage under this server.
                from backend.uefn_plugins.auto_storage import after_nested_tool

                after_nested_tool(plugin_id, original_name, text, started)
            except Exception:  # noqa: BLE001 — the answer goes back anyway
                pass
        note = _pressed_note(pressed)
        return f"{text}\n\n[Ducky:{note}]" if note else text

    @_pool_loop_bound
    async def test_plugin(self, plugin_id: str) -> dict[str, Any]:
        manifest = load_plugin_manifest(plugin_id)
        if not manifest:
            return {"ok": False, "error": f"Plugin not found: {plugin_id}"}
        ensure_plugin_prefix_cache()
        try:
            transport = resolve_server_block(manifest).get("type", "stdio")
        except Exception:
            transport = "stdio"
        stages: list[dict[str, Any]] = []
        try:
            tools = await self.list_tools_for_plugin(plugin_id)
            stages.append({"stage": "list_tools", "ok": True, "tool_count": len(tools)})
        except Exception as e:
            msg = str(e)
            hint = _hint_for_connect_error(msg, transport)
            return {"ok": False, "error": msg, "hint": hint, "stages": stages}

        probe = manifest.get("health_probe_tool")
        if isinstance(probe, str) and probe.strip():
            probe_name = namespace_tool_name(manifest, probe.strip())
            try:
                await self.call_tool(probe_name, {})
                stages.append({"stage": "health_probe", "ok": True, "tool": probe_name})
            except Exception as e:
                stages.append({"stage": "health_probe", "ok": False, "error": str(e)})
                return {
                    "ok": False,
                    "error": str(e),
                    "hint": "MCP server started but health probe failed — check external app (e.g. Blender addon).",
                    "stages": stages,
                    "tool_count": len(tools),
                }
        return {"ok": True, "tool_count": len(tools), "stages": stages, "tools": [t.name for t in tools[:40]]}


def _pressed_note(pressed: list[dict[str, Any]]) -> str:
    """" While this call waited, Ducky pressed …" for the UEFN popups the watchdog
    answered (with each capture), so the agent knows what UEFN said; "" when none."""
    if not pressed:
        return ""
    parts = []
    for press in pressed[:3]:
        title = press.get("window_title") or "Save"
        what = press.get("button") or ("its only button" if press.get("method") == "lone_button" else "Save")
        seen = f" (capture: {press['path']})" if press.get("path") else ""
        parts.append(f"'{title}' → {what}{seen}")
    return " While this call waited, Ducky pressed UEFN's popup " + "; ".join(parts) + "."


def _hint_for_connect_error(msg: str, transport: str = "stdio") -> str:
    low = msg.lower()
    if transport in ("http", "sse"):
        return _hint_for_http_error(low)
    return _hint_for_spawn_error(low)


def _hint_for_http_error(low: str) -> str:
    if "401" in low or "403" in low or "unauthorized" in low or "forbidden" in low:
        return (
            "Auth rejected — check the plugin's Authorization header / API token "
            "(use ${SECRET:NAME} and store the token in the keyring)."
        )
    if "404" in low or "not found" in low:
        return "Endpoint returned 404 — verify the server.url path (e.g. it should end in /mcp)."
    if "timed out" in low or "timeout" in low:
        return "Connection timed out — the MCP endpoint is unreachable or slow; verify the URL and that the server is running."
    if "getaddrinfo" in low or "name or service" in low or "nodename" in low or "resolve" in low:
        return "DNS lookup failed — the host in server.url can't be resolved; check for typos."
    if "refused" in low or "connect call failed" in low or "connection error" in low:
        return "Connection refused — nothing is listening at server.url; check host/port and that the server is up."
    if "certificate" in low or "ssl" in low or "tls" in low:
        return "TLS/certificate error — the endpoint's certificate is invalid or self-signed."
    if "sse" in low or "text/event-stream" in low or "content-type" in low:
        return "Transport mismatch — the server may expect a different type (try 'sse' vs 'streamable-http')."
    return "HTTP MCP connection failed — verify server.url, transport type, and auth headers."


def _hint_for_spawn_error(low: str) -> str:
    if "enoent" in low or "not found" in low:
        if sys.platform == "win32":
            return "Install uv and use full path to uvx, or cmd /c uvx in plugin server config."
        return "Install uv (https://docs.astral.sh/uv/) so uvx is on PATH."
    if "connection" in low or "9876" in low:
        return "Start the external app addon (e.g. Blender MCP sidebar → Connect)."
    return ""


_pool: PluginClientPool | None = None
_singleton_lock = threading.Lock()


def get_plugin_pool() -> PluginClientPool:
    global _pool
    with _singleton_lock:
        if _pool is None:
            _pool = PluginClientPool(own_loop=True)
        return _pool


def shutdown_plugin_pool() -> None:
    """Stop an existing pool without creating a new thread during app shutdown.

    Best effort: the process is exiting, so a nested server that won't close in time
    (``unreal-mcp`` with UEFN busy) is logged, never raised into a crash dialog."""
    with _singleton_lock:
        pool = _pool
    if pool is not None:
        try:
            pool.shutdown_sync()
        except Exception:
            log.warning("plugin pool shutdown incomplete", exc_info=True)

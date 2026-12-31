"""MCP servers: each tool is listed once, and a server's switch answers at once."""

from __future__ import annotations

import asyncio

import pytest

import threading
import time

from mcp.types import Tool

pytestmark = pytest.mark.usefixtures("unrestricted_tools")


def _tool(name: str) -> Tool:
    return Tool(name=name, description=f"{name} does a thing", inputSchema={"type": "object", "properties": {}})


def test_each_tool_is_listed_once(monkeypatch) -> None:
    from backend.agent import tools as agent_tools

    class _Mcp:
        async def list_tools(self):
            return [_tool("ducky_get_status"), _tool("site__acl_can")]  # the registry proxies nested tools too

    class _AllPool:
        async def list_all_plugin_tools(self):
            return [_tool("site__acl_can"), _tool("site__ops_health")]

    monkeypatch.setattr(agent_tools, "_ensure_mcp", lambda: _Mcp())
    monkeypatch.setattr("backend.mcp_plugins.client_pool.get_plugin_pool", lambda: _AllPool())
    names = [t.name for t in asyncio.run(agent_tools.list_mcp_tools(apply_filters=False))]
    assert names == ["ducky_get_status", "site__acl_can", "site__ops_health"]


def test_turning_a_server_off_does_not_wait_for_it_to_close(monkeypatch) -> None:
    from backend.mcp_plugins import store

    closing = threading.Event()

    class _SlowPool:
        def invalidate_tools_cache(self) -> None:
            pass

        def close_plugin(self, pid: str) -> None:
            closing.wait(5)  # a stuck server

    monkeypatch.setattr(store, "load_mcp_config", lambda: {"mcpServers": {"slow": {"type": "http", "url": "http://x/mcp"}}})
    saved: list[dict] = []
    monkeypatch.setattr(store, "save_mcp_config", lambda cfg: saved.append(cfg))
    monkeypatch.setattr(store, "get_enabled_plugin_ids", lambda: [])
    monkeypatch.setattr("backend.mcp_plugins.client_pool.get_plugin_pool", lambda: _SlowPool())
    started = time.monotonic()
    try:
        out = store.set_mcp_server_enabled("slow", False)
        assert out["ok"] is True and out["enabled"] is False
        assert time.monotonic() - started < 2
        assert saved[-1]["mcpServers"]["slow"]["disabled"] is True
    finally:
        closing.set()

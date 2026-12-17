"""An Epic call to Unreal Editor ends at its deadline (it had none: a hung editor held the call)."""

from __future__ import annotations

import asyncio
from types import SimpleNamespace

import pytest

from backend.mcp_plugins import client_pool, epic, epic_array_set, registry
from backend.bridge import call_limits


def test_a_hung_unreal_editor_call_ends_at_its_deadline(monkeypatch) -> None:
    probes: list = []
    monkeypatch.setattr(epic, "probe_epic_mcp", lambda: (probes.append(1), {"epic_mcp_editor": epic.EDITOR_UNREAL})[1])
    monkeypatch.setattr(epic, "epic_tool_heavy", lambda *a: False)
    monkeypatch.setattr(call_limits, "epic_call_limit", lambda heavy: 0.05)
    monkeypatch.setattr(registry, "parse_plugin_tool", lambda name: (epic.EPIC_MCP_SERVER_ID, "call_tool"))
    monkeypatch.setattr(client_pool, "ensure_plugin_prefix_cache", lambda: None)
    monkeypatch.setattr(epic_array_set, "expand_epic_call", lambda name, args: [args])

    class Hung:
        async def call_tool(self, name, args):
            await asyncio.sleep(30)

    pool = client_pool.PluginClientPool(own_loop=False)
    conn = SimpleNamespace(plugin_id=epic.EPIC_MCP_SERVER_ID, last_used=0.0)
    seen: dict = {}

    async def get_or_create(_pid):
        return conn

    async def ensure(_conn):
        seen["probe"] = client_pool._EPIC_PROBE.get()
        return Hung()

    monkeypatch.setattr(pool, "_get_or_create", get_or_create)
    monkeypatch.setattr(pool, "_ensure_session", ensure)
    with pytest.raises(RuntimeError, match="timed out after 0s"):
        asyncio.run(asyncio.wait_for(pool.call_tool("epic__call_tool", {"toolset_name": "X", "tool_name": "Y"}), 5))
    assert len(probes) == 1 and seen["probe"] == {"epic_mcp_editor": epic.EDITOR_UNREAL}, "probed once, handed on"

from types import SimpleNamespace as NS

from backend.uefn_plugins.plugin_host.testing import patch_host
from frontend.ui_web import mcp_catalog as catalog


def test_settings_catalog_preserves_schema_state_and_ranked_paging(monkeypatch):
    monkeypatch.setattr(catalog, "plugin_destructive_tool_names", lambda: set())
    monkeypatch.setattr(catalog, "is_plugin_tool", lambda n: "__" in n)
    monkeypatch.setattr(catalog, "_tool_in_plan", lambda n: False)
    monkeypatch.setattr(catalog, "is_host_only_tool", lambda n: False)
    patch_host(monkeypatch, "uefn_agent_tool_rows", lambda: [])
    patch_host(monkeypatch, "uefn_plugin_tool_group_rows", lambda: [])
    schema = {"type": "object", "oneOf": [{"required": ["path"]}], "additionalProperties": False}
    rows = [NS(name="docs__read_page", description="Read a page", inputSchema=schema,
               annotations={"readOnlyHint": True}, connection_state="unavailable", reason="disconnected"),
            NS(name="other", description="docs read page", inputSchema={})]
    async def listing(**kw):
        return rows
    monkeypatch.setattr(catalog, "list_mcp_tools", listing)
    first = catalog.build_mcp_catalog(query="docs__read_page", limit=1)
    assert first["total"] == 2 and first["count"] == 1 and first["next_offset"] == 1
    row = first["tools"][0]
    assert row["name"] == "docs__read_page" and row["inputSchema"] == schema
    assert row["connection_state"] == "unavailable" and row["reason"] == "disconnected"
    assert row["annotations"] == {"readOnlyHint": True}
    second = catalog.build_mcp_catalog(query="docs__read_page", offset=1)
    assert second["tools"][0]["name"] == "other" and second["revision"] == first["revision"]
    rows.pop()
    assert catalog.build_mcp_catalog()["revision"] != first["revision"]

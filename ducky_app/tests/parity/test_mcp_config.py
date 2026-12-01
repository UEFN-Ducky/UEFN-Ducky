"""The raw ``mcp.json`` editor (``get_mcp_config`` / ``set_mcp_config``, ``src/port_mcp``)
against ``panel_api_store.py``: each run on both backends from the same rows; the answer and
the servers it left must match."""

from __future__ import annotations

import json

import pytest

from .test_port_mcp import SERVERS, both, same  # noqa: F401 - the fixture is used by name


def _seeded() -> dict:
    """SERVERS with the catalog already seeded: Rust's Epic probe seeds it in the background
    while a call runs, so both sides start from rows that seeding leaves alone."""
    from backend.mcp_plugins.store import ensure_mcp_config
    from backend.store.repos import misc

    misc.mcp_servers_replace(json.loads(json.dumps(SERVERS)))
    ensure_mcp_config()
    return misc.mcp_servers_get()


def test_get_mcp_config(both) -> None:
    out = same(both, "get_mcp_config", servers=_seeded())
    assert json.loads(out["result"]["text"])["mcpServers"]["tool"]["command"] == "node"


@pytest.mark.parametrize("text", [
    json.dumps({"mcpServers": {"Fresh": {"type": "stdio", "command": "node", "args": ["x.js"]}}}),
    json.dumps({"mcpServers": {**SERVERS, "same_port": {**SERVERS["same_port"], "disabled": False}}}),
    json.dumps({"mcpServers": {"Bad Id!": {"command": "x"}}}),
    json.dumps({"mcpServers": {"nocmd": {"type": "stdio"}}}),
    json.dumps({"mcpServers": []}),
    json.dumps({}),
    "[]",
], ids=["saved", "port-conflict", "bad-id", "no-command", "not-an-object", "no-servers", "root-list"])
def test_set_mcp_config(both, text) -> None:
    same(both, "set_mcp_config", text, servers=_seeded())


def test_set_mcp_config_refuses_bad_json_alike(both) -> None:
    """Python quotes ``json``'s message and Rust serde's: both refuse, say so and save nothing."""
    out = same(both, "set_mcp_config", "{not json", servers=_seeded(), ignore=("error",))
    assert out["result"] == {"ok": False}
    for backend in both:
        _, reply = backend.call("set_mcp_config", "{not json")
        assert reply["result"]["error"].startswith("Invalid JSON: ")

"""The raw ``mcp.json`` editor (``get_mcp_config`` / ``set_mcp_config``, ``src/port_mcp``)
against ``panel_api_store.py``: each run on both backends from the same rows; the answer and
the servers it left must match."""

from __future__ import annotations

import json

import pytest

from backend.store.repos import misc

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


@pytest.fixture
def fake_server():
    """A streamable-HTTP MCP server on 127.0.0.1 with one tool, ``ping``."""
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    import threading

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):  # no server-sent stream
            self.send_response(405)
            self.end_headers()

        def do_DELETE(self):
            self.send_response(200)
            self.end_headers()

        def do_POST(self):
            msg = json.loads(self.rfile.read(int(self.headers.get("Content-Length") or 0)) or b"{}")
            if "id" not in msg:
                self.send_response(202)
                self.end_headers()
                return
            result = {
                "initialize": {"protocolVersion": (msg.get("params") or {}).get("protocolVersion", "2025-06-18"),
                               "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}},
                "tools/list": {"tools": [{"name": "ping", "description": "Ping", "inputSchema": {"type": "object", "properties": {}}}]},
            }.get(msg.get("method"), {})
            body = json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{server.server_address[1]}/mcp"
    server.shutdown()


def test_a_server_saved_in_the_editor_lists_its_tools_at_once(both, fake_server, monkeypatch) -> None:
    """Saving the editor's text adds the server: its tools are in the tool list right away."""
    from backend.mcp_plugins import bridge_proxy

    # Python's list reads the pool itself; its proxy-sync thread would outlive this case.
    monkeypatch.setattr(bridge_proxy, "schedule_sync_nested_proxies", lambda: None)
    text = json.dumps({"mcpServers": {"fake": {"type": "http", "url": fake_server, "on_demand": False}}})
    for backend in both:
        misc.mcp_servers_replace({})
        backend.call("get_mcp_tools_catalog")  # a list kept from before the save
        _, saved = backend.call("set_mcp_config", text)
        assert saved["result"]["ok"] is True, saved
        _, listed = backend.call("get_mcp_tools_catalog")
        names = {t["name"] for t in listed["result"]["tools"]}
        assert "fake__ping" in names, (backend, sorted(n for n in names if "__" in n))


def test_set_mcp_config_refuses_bad_json_alike(both) -> None:
    """Python quotes ``json``'s message and Rust serde's: both refuse, say so and save nothing."""
    out = same(both, "set_mcp_config", "{not json", servers=_seeded(), ignore=("error",))
    assert out["result"] == {"ok": False}
    for backend in both:
        _, reply = backend.call("set_mcp_config", "{not json")
        assert reply["result"]["error"].startswith("Invalid JSON: ")

"""The nested MCP servers' store, Rust's (``src/mcp/servers.rs``) against Python's
``backend.mcp_plugins.store``: port binds and conflict healing, the catalog seed, the
Settings rows, manifests, secret refs, masks and the connection editor. The rows and the
catalog are given; saves go to the test's own store. No server is reached."""

from __future__ import annotations

import copy

import pytest

from backend.mcp_plugins import store

from .test_bridge import _rust_backend

CATALOG = [{"id": "unreal-mcp", "label": "Unreal (Epic)", "description": " Epic's MCP ", "tool_prefix": "unreal", "tags": ["epic"],
            "version": "2", "default_enabled": True, "server": {"type": "http", "url": "http://127.0.0.1:8000/mcp"}},
           {"id": "gone-cat", "label": "", "version": 0, "server": {"type": "stdio", "command": "x"}}]
SERVERS = {
    "unreal-mcp": {"type": "http", "url": "http://localhost:8000/mcp", "kind": "catalog", "label": "Old"},
    "zz": {"url": "http://127.0.0.1:8000/other", "label": "Zed", "kind": "custom", "headers": {"Authorization": "Bearer ${SECRET:ZZ_KEY}"}},
    "aa": {"type": "sse", "url": "127.0.0.1:8000", "kind": "custom"},
    "off": {"type": "http", "url": "http://127.0.0.1:8000/x", "disabled": True, "label": "Off"},
    "stale": {"type": "stdio", "command": "y", "kind": "catalog"},
    "blender": {"type": "stdio", "command": "b"},
    "stdio_one": {"command": "node", "args": ["a", 1], "env": {"TOKEN": "${SECRET:TOK}", "PLAIN": "v"}, "tags": "ab", "version": 3.7},
    "web": {"type": "streamable-http", "url": "https://Example.com/mcp"},
}
SECRETS = {"ZZ_KEY": "abcdefghij9f2c", "TOK": "short"}
URLS = ["http://localhost:8000/mcp", "127.0.0.1:9/x", "https://a.b", "ftp://x", "", "http://[::1]:7", "http://u:p@Host:81/x", "http://h:0/", "http://:80"]


@pytest.fixture
def rust(monkeypatch, tmp_path):
    backend = _rust_backend(monkeypatch, tmp_path)
    yield lambda **body: backend.request("/__rs/mcp/servers", {"servers": SERVERS, "catalog": CATALOG, "secrets": SECRETS, **body})[1]
    backend.close()


@pytest.fixture
def py(monkeypatch, tmp_path):
    monkeypatch.setattr(store, "_list_bundled_catalog_manifests", lambda: copy.deepcopy(CATALOG))
    monkeypatch.setattr(store, "_load_bundled_catalog", lambda sid: next((copy.deepcopy(m) for m in CATALOG if m["id"] == sid), None))
    monkeypatch.setattr(store, "_secret_value", lambda name: SECRETS.get(name, ""))
    monkeypatch.setattr(store, "mcp_config_path", lambda: "PATH")
    monkeypatch.setattr(store, "appdata_mcp_plugins_dir", lambda: tmp_path / "legacy")
    return store


def test_binds_conflicts_and_their_words_match(rust, py) -> None:
    out = rust(urls=URLS)
    assert out["binds"] == [py.http_bind_key(u) for u in URLS]
    assert {b: ids for b, ids in out["conflicts"]} == py.find_enabled_http_port_conflicts(SERVERS)
    assert out["save_error"] == py._format_port_conflict_save_error(py.find_enabled_http_port_conflicts(SERVERS))
    healed = copy.deepcopy(SERVERS)
    assert out["healed"] == {"servers": healed, "messages": py.heal_http_port_conflicts(healed)}
    assert out["messages"] == {sid: py.http_port_conflict_message(sid, SERVERS) for sid in SERVERS}


def test_the_seed_and_the_settings_rows_match(rust, py, monkeypatch) -> None:
    out = rust()
    for current, key in ((copy.deepcopy(SERVERS), "ensured"), (None, "first")):
        written = {}
        monkeypatch.setattr(py, "_read_servers", lambda current=current: current)
        monkeypatch.setattr(py, "_write_servers", lambda s, **_expect: written.update(servers=copy.deepcopy(s)))
        monkeypatch.setattr(py, "_migrate_legacy_folders_into_config", lambda: {"mcpServers": {}})
        py.ensure_mcp_config()
        if key == "first":
            assert out["first"] == written["servers"]
        else:
            assert out["ensured"] == {"servers": written.get("servers", current), "changed": "servers" in written}
    monkeypatch.setattr(py, "ensure_mcp_config", lambda: "PATH")
    monkeypatch.setattr(py, "load_mcp_config", lambda: {"mcpServers": copy.deepcopy(SERVERS)})
    assert out["rows"] == py.list_mcp_servers()
    assert out["manifests"] == {sid: py._manifest_from_server_block(sid, b) for sid, b in SERVERS.items()}


@pytest.mark.parametrize("manifest", [
    {"server": SERVERS["zz"] | {"type": "http"}},
    {"server": SERVERS["stdio_one"]},
    {"server": {"type": "stdio", "args": "no"}},
    {"server": {"type": "stdio", "command": "c", "args": "no"}},
    {"server": {"type": "weird"}},
    {"server": {"type": "sse"}},
    {"server_windows": {"command": "w"}, "server_unix": {"command": "u"}},
    {},
])
def test_resolved_connections_match(rust, py, manifest) -> None:
    out = rust(manifest=manifest)["resolved"]
    try:
        assert out == {"ok": py.resolve_server_block(copy.deepcopy(manifest))}
    except ValueError as exc:
        assert out == {"error": str(exc)}


@pytest.mark.parametrize("config", [{"mcpServers": SERVERS}, {"mcpServers": {"Bad Id!": {}}}, {"mcpServers": {"ok": 3}},
                                    {"mcpServers": []}, [], {}, {"mcpServers": {"x": {"type": "http"}}}])
def test_validation_matches(rust, py, config) -> None:
    out = rust(config=config)["validated"]
    try:
        assert out == {"ok": py.validate_mcp_config(copy.deepcopy(config))["mcpServers"]}
    except ValueError as exc:
        assert out == {"error": str(exc)}


def test_masks_names_and_the_connection_editor_match(rust, py, monkeypatch) -> None:
    masks = ["", "  ", "Bearer abcdefghij9f2c", "Token short", "abcdefghi", "12345678", "Bearer", "Basic2 abcdefghijkl"]
    names = [["my-srv", "x-api key"], ["a", "b"], ["ß", "é"]]
    manifest = py._manifest_from_server_block("zz", SERVERS["zz"])
    out = rust(masks=masks, names=names, view=manifest)
    assert out["masks"] == [py._mask(m) for m in masks]
    assert out["names"] == [py._secret_name_for(s, k) for s, k in names]
    monkeypatch.setattr(py, "load_plugin_manifest", lambda pid: copy.deepcopy(manifest))
    view = py.connection_view("srv")
    assert out["view"] == view and "abcdefghij9f2c" not in str(view)


@pytest.mark.parametrize("edit", [
    {"transport": "http", "url": " http://n/x ", "values": [{"name": "Authorization", "keep": True}, {"name": "X-New", "value": " typed "}, {"name": ""}, {"name": "Gone"}]},
    {"transport": "stdio", "command": " node ", "args": ["a", " ", "b"], "values": [{"name": "K", "from": "Authorization", "value": "v"}]},
    {"transport": "http", "url": "  ", "values": []},
    {"transport": "stdio", "command": "", "values": []},
])
def test_connection_edits_match(rust, py, monkeypatch, edit) -> None:
    import backend.agent.secrets as secrets

    manifest = py._manifest_from_server_block("zz", SERVERS["zz"])
    saved, keys = {}, []
    monkeypatch.setattr(py, "load_plugin_manifest", lambda pid: copy.deepcopy(manifest))
    monkeypatch.setattr(secrets, "set_key", lambda name, value: keys.append([name, value]))
    monkeypatch.setattr(py, "update_mcp_server_manifest", lambda pid, m: saved.update(manifest=m))
    monkeypatch.setattr(py, "connection_view", lambda pid: {"viewed": pid})
    answer = py.update_connection("srv", transport=edit["transport"], url=edit.get("url", ""), command=edit.get("command", ""),
                                  args=edit.get("args"), values=edit["values"])
    out = rust(plan={"manifest": manifest, **edit})["plan"]
    if "manifest" in saved:
        assert out == {"manifest": saved["manifest"], "keys": keys}
    else:
        assert out == {"answer": answer}


def test_saves_refuse_a_shared_port_and_keep_catalog_servers(rust) -> None:
    rust(op="replace", servers={"one": {"type": "http", "url": "http://127.0.0.1:9100/mcp", "kind": "custom"},
                                "two": {"type": "http", "url": "http://localhost:9100/x", "kind": "custom", "disabled": True}})
    refused = rust(op="set_enabled", args={"id": "two", "enabled": True})
    assert refused["op"]["ok"]["port_conflict"] is True and "port 127.0.0.1:9100" in refused["op"]["ok"]["error"]
    made = rust(op="create", args={"id": "New One", "label": "", "transport": "stdio", "command": "node", "args": ["x"]})
    assert made["op"] == {"ok": None} and made["stored"]["new_one"]["disabled"] is True
    assert made["stored"]["new_one"]["label"] == "New One"
    assert rust(op="create", args={"id": "new_one", "transport": "stdio", "command": "x"})["op"] == {"error": "Server already exists: new_one"}
    assert rust(op="create", args={"id": "builtin_ducky", "command": "x"})["op"]["error"].startswith("Reserved id")
    assert rust(op="delete", args={"id": "unreal-mcp"})["op"] == {"error": "Cannot delete catalog server — disable it instead"}
    assert rust(op="delete", args={"id": "new_one"})["op"] == {"ok": True}
    assert rust(op="delete", args={"id": "new_one"})["op"] == {"ok": False}
    rows = rust(op="list")["op"]["ok"]
    assert [r["id"] for r in rows] == sorted(r["id"] for r in rows) and "unreal-mcp" in [r["id"] for r in rows]

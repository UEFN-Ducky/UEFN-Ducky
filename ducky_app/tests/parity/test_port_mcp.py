"""Settings → MCPs panel methods (``src/port_mcp``) against ``panel_api_store.py`` /
``panel_api_automations.py``: one case per method, each run on both backends from the same
ducky.db rows; the answer and the servers (and settings) it left must match.

Neither side has a plugin host: Python's is held at "still loading", as Rust reads no host.
No server is reached: the nested servers named here do not run."""

from __future__ import annotations

import functools
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

import pytest

from backend.store.repos import misc, settings

SERVERS = {
    "web": {"type": "http", "url": "http://127.0.0.1:9311/mcp", "kind": "custom", "label": "Web",
            "headers": {"Authorization": "Bearer ${SECRET:WEB_KEY}"}},
    "same_port": {"type": "http", "url": "http://localhost:9311/x", "kind": "custom", "disabled": True},
    "tool": {"type": "stdio", "command": "node", "args": ["srv.js"], "env": {"TOKEN": "plain-value-123"}, "kind": "custom"},
}
SETTING_KEYS = ("disabled_builtin_toolsets", "enabled_mcp_plugins")


@pytest.fixture
def both(python, rust_store, monkeypatch):
    from backend.mcp_plugins import client_pool
    from backend.uefn_plugins.plugin_host import boot, tool_registry, ui_registry
    import frontend.duckyos_account as account
    # The app's registry, as the running app has it: a built-in group's Test counts its tools.
    import backend.tools  # noqa: F401
    import backend.server  # noqa: F401
    from backend.server import mcp

    # Tests on this worker before this one may have registered their own tools: the app's only.
    app = _fresh_tool_names()
    monkeypatch.setattr(mcp._tool_manager, "_tools", {k: v for k, v in mcp._tool_manager._tools.items() if k in app})
    monkeypatch.setattr(boot, "plugins_ready", lambda: False)
    monkeypatch.setattr(boot, "ensure_plugins_loaded_async", lambda **_: None)
    # No plugin host loads under test (Rust's has no pool either): nothing to wait for.
    monkeypatch.setattr(tool_registry, "ensure_plugins_loaded", lambda *a, **k: None)
    monkeypatch.setattr(ui_registry, "get_contributions", lambda: {"agent_tools": {}})
    monkeypatch.setattr(account, "publish_agent_catalog", lambda: None)
    # Each case starts with no observed connections (an earlier case's failed connect is Python's process state).
    monkeypatch.setattr(client_pool, "_pool", None)
    python.api._push_panel = lambda event: None
    python.api._notify_plugins_ready = lambda: None
    return python, rust_store


@functools.cache
def _fresh_tool_names() -> frozenset[str]:
    """The tools a fresh app process registers (this worker's may carry other tests' tools)."""
    code = "import json, backend.tools, backend.server; from backend.server import mcp; print(json.dumps(sorted(mcp._tool_manager._tools)))"
    with tempfile.TemporaryDirectory() as home:  # its own data folder: never this test's database
        env = {**os.environ, "DUCKY_TESTS_ISOLATED_APPDATA": "1", "UEFN_DUCKY_DOCUMENTS_DIR": home,
               **{name: home for name in ("LOCALAPPDATA", "APPDATA", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "HOME")}}
        out = subprocess.run([sys.executable, "-c", code], cwd=Path(__file__).resolve().parents[2], env=env, capture_output=True, text=True, check=True)
    return frozenset(json.loads(out.stdout.strip().splitlines()[-1]))


def _state() -> Any:
    fields = settings.load_fields()
    return {"servers": misc.mcp_servers_get(), "settings": {k: fields.get(k) for k in SETTING_KEYS}}


def same(both, method: str, *args: Any, servers: dict | None = None, ignore: tuple[str, ...] = ()) -> Any:
    """Both backends from the same rows: equal answers (but for ``ignore``) and rows.

    The rows start seeded: Rust's Epic probe seeds the catalog in the background while a call
    runs, so an unseeded start would differ by whether that probe ran."""
    from backend.mcp_plugins.store import ensure_mcp_config

    seen = []
    for backend in both:
        misc.mcp_servers_replace(json.loads(json.dumps(SERVERS if servers is None else servers)))
        ensure_mcp_config()
        settings.replace_all({}, {})
        status, reply = backend.call(method, *args)
        result = reply.get("result") if isinstance(reply, dict) else None
        if ignore and isinstance(result, dict):
            reply = {**reply, "result": {k: v for k, v in result.items() if k not in ignore}}
        seen.append(json.loads(json.dumps({"answer": [status, reply], "rows": _state()})))
    theirs, ours = seen
    assert ours == theirs, f"{method}{args}: rust {ours} != python {theirs}"
    return theirs["answer"][1]


def test_list_mcp_servers_and_list_mcp_plugins(both) -> None:
    out = same(both, "list_mcp_servers")
    assert out["result"]["plugins_loading"] is True and {r["id"] for r in out["result"]["servers"]} >= set(SERVERS)
    same(both, "list_mcp_plugins")


def test_get_chat_mcp_plugins(both) -> None:
    from backend.store.repos import chats

    same(both, "get_chat_mcp_plugins", "missing-chat")
    chats.conv_save("_no_project", {"id": "c-follow", "title": "t", "created": 1.0, "updated": 1.0}, messages=[])
    assert same(both, "get_chat_mcp_plugins", "c-follow")["result"]["override"] is None
    chats.conv_save("_no_project", {"id": "c-own", "title": "t", "created": 1.0, "updated": 1.0, "mcp_plugins": ["web"]}, messages=[])
    assert same(both, "get_chat_mcp_plugins", "c-own")["result"]["override"] == ["builtin_ducky", "web"]


@pytest.mark.parametrize("args", [("builtin_ducky", False), ("builtin_ducky", True), ("tool", False), ("same_port", True),
                                  ("web", True), ("nope", True), ("Bad Id!", True)])
def test_set_mcp_server_enabled(both, args) -> None:
    same(both, "set_mcp_server_enabled", *args)


def test_set_mcp_plugin_enabled(both) -> None:
    same(both, "set_mcp_plugin_enabled", "tool", False)


@pytest.mark.parametrize("args", [
    ("New One", "", "", "node", ["a"]),
    ("hp", "Http", "d", "", None, None, "", None, "http", "http://127.0.0.1:9400/mcp", {"X": "1"}),
    ("web", "dup", "", "x"),
    ("builtin_ducky", "", "", "x"),
    ("uefn", "", "", "x"),
    ("nocmd", "", ""),
])
def test_create_mcp_server(both, args) -> None:
    same(both, "create_mcp_server", *args)


def test_create_mcp_plugin(both) -> None:
    same(both, "create_mcp_plugin", "made", "Made", "", "node")


@pytest.mark.parametrize("sid", ["tool", "nope", "unreal-mcp"])
def test_delete_mcp_server(both, sid) -> None:
    servers = {**SERVERS, "unreal-mcp": {"type": "http", "url": "http://127.0.0.1:8000/mcp", "kind": "catalog"}}
    same(both, "delete_mcp_server", sid, servers=servers)


def test_delete_mcp_plugin(both) -> None:
    same(both, "delete_mcp_plugin", "tool")


@pytest.mark.parametrize("sid", ["web", "tool", "nope"])
def test_get_mcp_server_connection(both, sid) -> None:
    from backend.agent.secrets import set_key

    set_key("WEB_KEY", "abcdefghij9f2c")
    out = same(both, "get_mcp_server_connection", sid)
    assert "abcdefghij9f2c" not in json.dumps(out)


@pytest.mark.parametrize("args", [
    ("web", "http", " http://127.0.0.1:9312/mcp ", "", None, [{"name": "Authorization", "keep": True}, {"name": "X-New", "value": " typed "}]),
    ("tool", "stdio", "", "python", ["a", " "], []),
    ("web", "http", "  ", "", None, []),
    ("nope", "http", "http://x", "", None, []),
])
def test_save_mcp_server_connection(both, args) -> None:
    same(both, "save_mcp_server_connection", *args)


@pytest.mark.parametrize("sid", ["builtin_ducky", "nope"])
def test_test_mcp_server(both, sid) -> None:
    """Python's body is gone and its golden froze the built-in count; a built-in group's Test
    counts its rows in tool_contract.json now, Rust-only tools (no Python registration) included."""
    from backend.agent.builtin_toolsets import builtin_group_for_tool

    if sid != "builtin_ducky":
        same(both, "test_mcp_server", sid)
        return
    same(both, "test_mcp_server", sid, ignore=("tool_count", "stages"))
    contract = json.loads((Path(__file__).resolve().parents[2] / "backend/tools/tool_contract.json").read_text(encoding="utf-8"))
    count = sum(1 for name in contract if builtin_group_for_tool(name) == "builtin_ducky")
    status, reply = both[1].call("test_mcp_server", "builtin_ducky")
    assert (status, reply["result"]) == (200, {"ok": True, "tool_count": count, "stages": [{"stage": "list_tools", "ok": True, "tool_count": count}]})


def test_test_mcp_plugin(both) -> None:
    same(both, "test_mcp_plugin", "nope")


def test_the_panel_test_sends_the_saved_key_and_a_new_one(rust_store) -> None:
    """Settings → MCPs → Test connection read HTTP 401 for duckyos-site: Rust's session sent
    no headers. A saved key goes with it, and a key saved later replaces it."""
    from backend.agent.secrets import set_key
    from backend.mcp_plugins.store import ensure_mcp_config

    from .test_mcp_dispatch import FakeServer

    site = FakeServer(auth="Bearer good")
    try:
        set_key("SITE_KEY", "good")
        misc.mcp_servers_replace({"duckyos-site": {"type": "http", "url": site.url, "kind": "custom",
                                                   "headers": {"Authorization": "Bearer ${SECRET:SITE_KEY}"}}})
        ensure_mcp_config()
        status, reply = rust_store.call("test_mcp_plugin", "duckyos-site")
        assert status == 200 and reply["result"]["ok"] is True and reply["result"]["tool_count"] == 3, reply
        saved = rust_store.call("save_mcp_server_connection", "duckyos-site", "http", site.url, "", None,
                                [{"name": "Authorization", "value": "Bearer other"}])
        assert saved[1]["result"]["ok"] is True, saved
        status, reply = rust_store.call("test_mcp_plugin", "duckyos-site")
        assert reply["result"]["ok"] is False and "401" in reply["result"]["error"], reply
    finally:
        site.close()


@pytest.mark.parametrize("sid", ["nope", "web"])
def test_get_mcp_diagnostics(both, sid) -> None:
    out = same(both, "get_mcp_diagnostics", sid, "agent", ignore=("correlation_id",))
    assert [r["server_id"] for r in out["result"]["servers"]] == [sid]


def _rows(answer: dict) -> dict[str, dict]:
    keep = ("category_id", "in_agent", "agent_excluded", "destructive", "host_only", "is_plugin", "parameters")
    return {r["name"]: {k: r.get(k) for k in keep} for r in answer["result"]["tools"]}


def _same_catalog(both, method: str, *args: Any) -> None:
    """The app's tools: each tool both list is the same row (Python's list also carries
    tools its own process registered that Rust lists from the plugin host)."""
    python, rust = both
    misc.mcp_servers_replace(json.loads(json.dumps(SERVERS)))
    theirs, ours = python.call(method, *args), rust.call(method, *args)
    assert ours[0] == theirs[0] == 200 and ours[1]["ok"] is theirs[1]["ok"] is True, (theirs, ours)
    a, b = _rows(theirs[1]), _rows(ours[1])
    common = set(a) & set(b)
    assert "workspace_read_file" in common and len(common) > 100, sorted(set(b) - set(a))[:20]
    assert {n: b[n] for n in common} == {n: a[n] for n in common}


def test_get_mcp_tools_catalog(both) -> None:
    _same_catalog(both, "get_mcp_tools_catalog")


def test_get_mcp_server_tools(both) -> None:
    _same_catalog(both, "get_mcp_server_tools", "builtin_ducky")


def test_get_workflow_tools_catalog(both) -> None:
    _same_catalog(both, "get_workflow_tools_catalog")


def _install(plugin_id: str, manifest: dict) -> None:
    import os

    folder = Path(os.environ["LOCALAPPDATA"]) / "UEFN-Ducky" / "uefn_plugins" / plugin_id
    folder.mkdir(parents=True, exist_ok=True)
    (folder / "plugin.json").write_text(json.dumps({"id": plugin_id, "label": plugin_id, "version": "1.0.0", **manifest}), encoding="utf-8")


@pytest.mark.parametrize("args", [("kit",), ("kit", ["KIT_KEY", "OTHER"]), ("gone",), ("Bad Id!",)])
def test_get_uefn_plugin_secret_status(both, args) -> None:
    from backend.agent.secrets import set_key

    _install("kit", {"secret_keys": ["KIT_KEY", "KIT_UNSET"]})
    set_key("KIT_KEY", "v1")
    set_key("OTHER", "v2")
    same(both, "get_uefn_plugin_secret_status", *args)


@pytest.mark.parametrize("pid", ["kit", "none", "Bad Id!"])
def test_get_uefn_plugin_allowed_models(both, pid) -> None:
    from backend.uefn_plugins.model_gate import set_allowed_models

    set_allowed_models("kit", ["a/m1", "m2"])
    same(both, "get_uefn_plugin_allowed_models", pid)

"""The listener commands' passthrough tools, Rust's (``src/bridge/dynamic_tools.rs``)
against Python's ``backend.bridge.dynamic_tools``, on one stand-in listener on 127.0.0.1."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

from backend.bridge import dynamic_tools as dt

from .test_bridge import _free_port, _rust_backend

MANIFEST = [
    {"name": "spawn_layout", "doc": " Place a layout. ", "params": [{"name": "path"}, {"name": "at"}]},
    {"name": "spawn_actor", "doc": "hidden"},
    {"name": "ping", "doc": ""},
    {"name": ""},
    {"name": "new_thing"},
]
POSITIONAL = "cmd_make_thing() missing 1 required positional argument: 'path'"


class Listener:
    """``describe_commands`` answers ``MANIFEST``; ``make_thing`` with no params fails as a bare call does."""

    def __init__(self) -> None:
        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def _send(self, body: Any) -> None:
                raw = json.dumps(body).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:  # noqa: N802
                self._send({"status": "ok"})

            def do_POST(self) -> None:  # noqa: N802
                msg = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)) or b"{}")
                if msg.get("command") == "describe_commands":
                    return self._send({"success": True, "result": {"commands": MANIFEST}})
                if msg.get("command") == "make_thing" and not msg.get("params"):
                    return self._send({"success": False, "error": POSITIONAL})
                self._send({"success": True, "result": {"got": msg.get("params")}})

            def log_message(self, *args: Any) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


@pytest.fixture
def rust(monkeypatch, tmp_path):
    backend = _rust_backend(monkeypatch, tmp_path)
    listener = Listener()

    def ask(op: str, **body: Any) -> Any:
        return backend.request("/__rs/bridge/dynamic", {"op": op, "port": listener.port, **body})[1]

    yield ask
    backend.close()
    listener.close()


def test_the_same_commands_stay_hidden(rust) -> None:
    assert set(rust("never")) == set(dt._NEVER_EXPOSE)


def test_the_listed_tools_and_their_words_match(rust) -> None:
    rows = rust("listings", manifest=MANIFEST, existing=["ping"])
    assert [r["name"] for r in rows] == ["spawn_layout", "new_thing"]
    for row in rows:
        cmd = next(c for c in MANIFEST if c["name"] == row["name"])
        py = dt._make_passthrough(cmd["name"], str(cmd.get("doc") or ""), list(cmd.get("params") or []))
        assert row["description"] == py.__doc__


def test_the_manifest_is_kept_for_when_uefn_is_closed(rust) -> None:
    assert rust("manifest") == MANIFEST
    assert rust("manifest", port=_free_port()) == MANIFEST


def test_a_call_sends_its_params_and_a_bare_call_says_where_they_go(rust, monkeypatch) -> None:
    out = rust("call", command="make_thing", args={"params": {"path": "/x"}}, params=[{"name": "path"}])
    assert out == {"content": [{"type": "text", "text": '{"got":{"path":"/x"}}'}], "isError": False}

    import backend.bridge as bridge

    def refuse(command, params=None, *a, **k):
        raise RuntimeError(f"UEFN command '{command}' failed: {POSITIONAL}")

    monkeypatch.setattr(bridge, "send_command", refuse)
    with pytest.raises(ValueError) as py:
        dt._make_passthrough("make_thing", "", [{"name": "path"}])()
    out = rust("call", command="make_thing", args={"path": "/x"}, params=[{"name": "path"}])
    assert out["isError"] is True and out["content"][0]["text"] == f"Error executing tool make_thing: {py.value}"


def test_a_preflight_command_passes_through_to_python(rust) -> None:
    assert rust("call", command="set_verse_editable", args={}, params=[]) is None

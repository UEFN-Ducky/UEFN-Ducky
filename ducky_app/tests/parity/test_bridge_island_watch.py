"""The island watch's host and the bridge's lock guard, Python's (``urc/island_watch.py``
``_open_island`` / ``wake``, ``client._island_lock_refusal``) and Rust's
(``bridge::island_host``, ``Listener::lock_refusal``).

The rounds of ``test_listener_idle.py`` and ``test_island_locks.py``, against a stand-in
listener on 127.0.0.1. Whether UEFN runs is the test's word, never this PC's processes.
"""

from __future__ import annotations

import json
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from .test_bridge import PythonBridge, _rust_backend


class IslandListener:
    """Health names the island; ``revision_targets`` says which file ``Cube`` lives in."""

    def __init__(self, island: str, cube: str) -> None:
        self.gets: list[str] = []
        self.posts: list[str] = []
        fake = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def _send(self, body: dict) -> None:
                raw = json.dumps(body).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:  # noqa: N802
                fake.gets.append(self.headers.get("X-Ducky-Client", ""))
                self._send({"status": "ok", "island_dir": island, "busy": False})

            def do_POST(self) -> None:  # noqa: N802
                msg = json.loads(self.rfile.read(int(self.headers.get("content-length") or 0)) or b"{}")
                fake.posts.append(msg.get("command"))
                if msg.get("command") == "revision_targets":
                    return self._send({"success": True, "result": {"targets": {"Cube": {"file": cube, "label": "VerifyCube"}}}})
                self._send({"success": True, "result": {"ok": True}})

            def log_message(self, *args) -> None:
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()


def _locks_doc(island: str, cube: str) -> dict:
    lock = {"path": cube, "rel": "Content/A.uasset", "owner": "Mich ou", "mine": False}
    return {"island": island, "me": "me", "locks": [lock], "others": [lock["rel"]],
            "checked_at": int(time.time()), "every_s": 10.0, "pid": os.getpid()}


class PythonSide(PythonBridge):
    def __init__(self, monkeypatch, port: int) -> None:
        from backend.bridge import client, editor_presence
        from frontend import settings
        from frontend.ui_web.verse_editor.urc import island_watch

        guard = client._island_lock_refusal
        super().__init__(monkeypatch)
        monkeypatch.setattr(client, "_island_lock_refusal", guard)  # the guard under test
        monkeypatch.setattr(client, "_uefn_closed", lambda: not self.running)
        monkeypatch.setattr(editor_presence, "uefn_running", lambda: self.running)
        monkeypatch.setattr(settings, "UEFN_LISTENER_PORT", port)
        self.locks: dict | None = None
        monkeypatch.setattr(island_watch, "_read_locks", lambda: self.locks)
        monkeypatch.setattr(island_watch, "_read_doc", lambda: None)
        island_watch.reset_for_tests()
        self.watch, self.port, self.running = island_watch, port, True

    def open_island(self) -> str:
        return self.watch._open_island()

    def wake(self) -> None:
        self.watch.wake()

    def set_locks(self, doc: dict) -> None:
        self.locks = doc

    def refusal(self, command: str, params: dict) -> str:
        return self.client._island_lock_refusal(command, params, self.port, None)

    def close(self) -> None:
        self.watch.reset_for_tests()
        super().close()


class RustSide:
    def __init__(self, backend, port: int) -> None:
        self.backend, self.port, self.running = backend, port, True

    def _op(self, op: str, **extra):
        status, reply = self.backend.request("/__rs/bridge/island", {"op": op, "port": self.port, "uefn_running": self.running, **extra})
        assert status == 200, reply
        return reply

    def open_island(self) -> str:
        return self._op("open_island")["island"]

    def wake(self) -> None:
        self._op("wake")

    def set_locks(self, doc: dict) -> None:
        assert self._op("set_locks", doc=doc) == {"ok": True}

    def refusal(self, command: str, params: dict) -> str:
        return self._op("lock_refusal", command=command, params=params)["refusal"]

    def send(self, command: str, params: dict) -> dict:
        status, reply = self.backend.request("/__rs/bridge/send", {"port": self.port, "command": command, "params": params, "timeout": 10.0})
        assert status == 200, reply
        return reply

    def close(self) -> None:
        self.backend.close()


@pytest.fixture
def island(tmp_path):
    root = tmp_path / "Island"
    return str(root), str(root / "Content" / "A.uasset")


@pytest.fixture
def listener(island):
    fake = IslandListener(*island)
    yield fake
    fake.close()


@pytest.fixture(params=["python", "rust"])
def side(request, monkeypatch, tmp_path, listener):
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    if request.param == "python":
        made = PythonSide(monkeypatch, listener.port)
    else:
        made = RustSide(_rust_backend(monkeypatch, tmp_path), listener.port)
    yield made
    made.close()


def test_the_island_is_asked_once_while_uefn_runs(side, listener, island) -> None:
    assert side.open_island() == os.path.normpath(island[0])
    assert side.open_island() == os.path.normpath(island[0])
    assert len(listener.gets) == 1


def test_uefn_closed_drops_the_island_without_connecting(side, listener, island) -> None:
    side.open_island()
    side.running = False
    assert side.open_island() == ""
    assert len(listener.gets) == 1
    side.running = True
    assert side.open_island() == os.path.normpath(island[0])  # a new UEFN: one GET for its island
    assert len(listener.gets) == 2


def test_wake_asks_the_listener_again(side, listener) -> None:
    side.open_island()
    side.wake()
    side.open_island()
    assert len(listener.gets) == 2


def test_no_locks_costs_no_listener_round_trip(side, listener) -> None:
    assert side.refusal("set_actor_transform", {"actor_path": "Cube"}) == ""
    assert listener.posts == []


def test_the_actor_another_pc_holds_is_refused(side, listener, island) -> None:
    side.set_locks(_locks_doc(*island))
    out = side.refusal("set_actor_transform", {"actor_path": "Cube"})
    assert out == "VerifyCube is being edited on the other PC by Mich ou: pick something else or wait"
    assert listener.posts == ["revision_targets"]


@pytest.mark.parametrize("command, params", [
    ("get_actor_properties", {"actor_path": "Cube"}),  # a read
    ("spawn_actor", {"asset_path": "/Island/M"}),  # a creation has no lock yet
    ("execute_python", {"code": "x"}),  # nothing named
])
def test_reads_creations_and_unnamed_targets_never_look(side, listener, island, command, params) -> None:
    side.set_locks(_locks_doc(*island))
    assert side.refusal(command, params) == ""
    assert listener.gets == [] and listener.posts == []


def test_a_stale_lock_list_lets_the_command_through(side, listener, island) -> None:
    side.set_locks({**_locks_doc(*island), "checked_at": int(time.time()) - 3600})
    assert side.refusal("set_actor_transform", {"actor_path": "Cube"}) == ""
    assert listener.posts == []


def test_rust_send_refuses_before_posting(monkeypatch, tmp_path, listener, island) -> None:
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    rust = RustSide(_rust_backend(monkeypatch, tmp_path), listener.port)
    try:
        rust.set_locks(_locks_doc(*island))
        out = rust.send("set_actor_transform", {"actor_path": "Cube"})
        assert out == {"ok": False, "kind": "RuntimeError", "error": "UEFN command 'set_actor_transform' refused: "
                       "VerifyCube is being edited on the other PC by Mich ou: pick something else or wait"}
        assert listener.posts == ["revision_targets"]
    finally:
        rust.close()

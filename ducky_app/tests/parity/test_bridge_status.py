"""The listener status, Rust's (``src/bridge/status.rs``) against Python's
``backend.bridge.status.fetch_listener_status`` on one stand-in listener on 127.0.0.1. The Epic
probe is offline on both sides (Rust's on a free port, Python's stubbed), and no UEFN process
or real island is read: islands are temp folders."""

from __future__ import annotations

import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

from .test_bridge import _free_port, _rust_backend

# Python reads these from the Epic probe, UEFN's beta files and the island's mount: not ported.
_NOT_COMPARED = ("version", "epic_mcp_url", "selected_project_mount")


class Listener:
    """``GET /`` answers ``health`` (None: the listener is down)."""

    def __init__(self) -> None:
        self.health: dict[str, Any] | None = None
        fake = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_GET(self) -> None:  # noqa: N802
                body = fake.health if fake.health is not None else {"status": "starting"}
                raw = json.dumps(body).encode()
                self.send_response(200 if fake.health is not None else 503)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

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
def both(monkeypatch, tmp_path):
    from backend.bridge import editor_presence, status

    listener = Listener()
    running = {"uefn": False}
    monkeypatch.setattr("backend.mcp_plugins.epic.probe_epic_mcp", lambda **_: {"epic_mcp_online": False})
    monkeypatch.setattr("frontend.uefn_project_beta.read_uefn_beta_access", lambda *_a, **_k: {})
    monkeypatch.setattr(editor_presence, "uefn_running", lambda: running["uefn"])
    monkeypatch.setattr(status, "_claim_python_sweep", lambda *_a: False)
    state = status.ListenerStatusState()
    backend = _rust_backend(monkeypatch, tmp_path)
    epic_url = f"http://127.0.0.1:{_free_port()}/mcp"

    def fetch(selected_root: str = "") -> tuple[dict, dict]:
        py = status.fetch_listener_status(listener.port, state=state, selected_project_root=selected_root)
        rs = backend.request("/__rs/bridge/status", {"port": listener.port, "selected_root": selected_root,
                                                     "uefn_running": running["uefn"], "epic_url": epic_url})[1]
        py = json.loads(json.dumps(py))
        for key in _NOT_COMPARED:
            py.pop(key, None), rs.pop(key, None)
        return py, rs

    yield fetch, listener, running
    backend.close()
    listener.close()


@pytest.fixture
def up(both):
    """UEFN runs: both backends only read the listener then (``_uefn_closed``)."""
    both[2]["uefn"] = True
    return both


def _island(tmp_path, folder: str, mount: str):
    root = tmp_path / folder
    root.mkdir()
    (root / f"{folder}.uefnproject").write_text(json.dumps({"plugins": [{"name": mount, "bIsRoot": True}]}), encoding="utf-8")
    return root


def test_offline_with_uefn_closed_and_open(both) -> None:
    fetch, _listener, running = both
    py, rs = fetch()
    assert rs == py and rs["status_text"] == "Offline — open UEFN + deploy listener · UEFN MCP offline"
    running["uefn"] = True
    py, rs = fetch()
    assert rs == py and rs["uefn_running"] is True


def test_online_up_and_busy_and_held_by_a_popup(up) -> None:
    fetch, listener, _running = up
    listener.health = {"status": "ok", "uptime_sec": 65, "tick_age_sec": 0.2}
    py, rs = fetch()
    assert rs == py and rs["status_text"].startswith("Online · up 1m 05s")
    listener.health = {"status": "ok", "busy": True, "current_command": "spawn_actor", "tick_age_sec": 40}
    py, rs = fetch()
    assert rs == py and rs["wedged"] is False and "busy (editor command running · spawn_actor)" in rs["status_text"]
    listener.health = {**listener.health, "in_window_sec": 5}
    py, rs = fetch()
    assert rs == py and "held by a UEFN popup for 5 s" in rs["status_text"]


def test_a_stale_tick_twice_is_wedged(up) -> None:
    fetch, listener, _running = up
    listener.health = {"status": "ok", "tick_age_sec": 30}
    first = fetch()
    second = fetch()
    assert first[1] == first[0] and first[1]["wedged"] is False
    assert second[1] == second[0] and second[1]["wedged"] is True
    listener.health = {"status": "ok", "tick_age_sec": 1}
    py, rs = fetch()
    assert rs == py and rs["wedged"] is False


def test_the_island_match_by_its_mount(up, tmp_path) -> None:
    fetch, listener, _running = up
    island = _island(tmp_path, "MyIslandBJJ", "86ef2167-guid")
    for name, match in (("86ef2167-guid", True), ("MyIslandBJJ", True), ("OtherIsland", False), ("Temp", False)):  # Temp names no island: OtherIsland stands
        listener.health = {"status": "ok", "project_name": name}
        py, rs = fetch(str(island))
        assert rs == py and rs["project_match"] is match, name
    listener.health = {"status": "ok", "project_name": "OtherIsland", "island_dir": str(island / "Plugins" / "X")}
    py, rs = fetch(str(island))
    assert rs == py and rs["project_match"] is True  # by path


def test_a_nested_plugin_names_the_island(up, tmp_path) -> None:
    """The old layout's ``Plugins/<plugin>/<plugin>.uplugin`` stem is one of the island's names."""
    fetch, listener, _running = up
    island = _island(tmp_path, "OldIsland", "root-mount")
    (island / "Plugins" / "DarkPlugin").mkdir(parents=True)
    (island / "Plugins" / "DarkPlugin" / "DarkPlugin.uplugin").write_text("{}", encoding="utf-8")
    for name, match in (("DarkPlugin", True), ("darkplugin", True), ("Plugins", False)):
        listener.health = {"status": "ok", "project_name": name}
        py, rs = fetch(str(island))
        assert rs == py and rs["project_match"] is match, name


def test_a_folder_project_is_never_a_mismatch_and_the_island_is_remembered(up, tmp_path) -> None:
    fetch, listener, _running = up
    folder = tmp_path / "Repo"
    folder.mkdir()
    listener.health = {"status": "ok", "project_name": "SomeIsland", "project_dir": str(folder)}
    py, rs = fetch(str(folder))
    assert rs == py and rs["project_match"] is True and rs["uefn_project_name"] == "SomeIsland"
    listener.health = {"status": "ok"}  # this answer names no island: the last one stands
    py, rs = fetch(str(folder))
    assert rs == py and rs["uefn_project_name"] == "SomeIsland"

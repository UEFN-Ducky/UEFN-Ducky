"""The listener status, Rust's (``src/bridge/status.rs``) against Python's
``backend.bridge.status.fetch_listener_status`` on one stand-in listener on 127.0.0.1. Epic's
MCP is one stand-in port for both sides: closed, or held by the program a test names (UEFN,
Unreal Editor, something else). No UEFN process, real port or real island is read: islands
are temp folders."""

from __future__ import annotations

import json
import socket
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

import pytest

from .test_bridge import _rust_backend

# The app's version, and the URL each side names for an Epic MCP that is off.
_NOT_COMPARED = ("version", "epic_mcp_url")


class EpicPort:
    """A stand-in for Epic's MCP port: closed until ``listen``; ``owner`` is the program both
    sides take to hold it."""

    def __init__(self) -> None:
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))  # bound, not listening: a connect is refused
        self.url = f"http://127.0.0.1:{self.sock.getsockname()[1]}/mcp"
        self.open, self.owner = False, ""

    def listen(self, owner: str) -> None:
        if not self.open:
            self.sock.listen(64)
        self.open, self.owner = True, owner


@pytest.fixture
def epic_port():
    port = EpicPort()
    yield port
    port.sock.close()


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
def both(monkeypatch, tmp_path, epic_port):
    from backend.bridge import editor_presence, status
    from backend.mcp_plugins import epic

    listener = Listener()
    running = {"uefn": False}
    # Python's own probe, looking at the stand-in port instead of this PC's editors.
    monkeypatch.setattr(epic, "epic_mcp_url", lambda: epic_port.url)
    monkeypatch.setattr(epic, "epic_mcp_enabled", lambda: True)
    monkeypatch.setattr(epic, "_editor_may_listen", lambda _host: True)
    monkeypatch.setattr(epic, "tcp_probe_url", lambda url, **_k: epic_port.open and url == epic_port.url)
    monkeypatch.setattr(epic, "_port_owner", lambda _port: epic_port.owner)
    monkeypatch.setattr(epic, "_panel_project_root", lambda: "")
    monkeypatch.setattr("frontend.uefn_events.epic_status", lambda *_a, **_k: None)
    # The island's Beta Access switches are compared by the Rust unit tests: Rust reads them
    # as they are and no longer calls an enabled island's normal start a race.
    monkeypatch.setattr("frontend.uefn_project_beta.read_uefn_beta_access", lambda *_a, **_k: {})
    monkeypatch.setattr(editor_presence, "uefn_running", lambda: running["uefn"])
    monkeypatch.setattr(status, "_claim_python_sweep", lambda *_a: False)
    state = status.ListenerStatusState()
    backend = _rust_backend(monkeypatch, tmp_path)

    def fetch(selected_root: str = "") -> tuple[dict, dict]:
        epic.invalidate_epic_mcp_probe()
        py = status.fetch_listener_status(listener.port, state=state, selected_project_root=selected_root)
        rs = backend.request("/__rs/bridge/status", {"port": listener.port, "selected_root": selected_root, "uefn_running": running["uefn"],
                                                     "epic_url": epic_port.url, "epic_owner": epic_port.owner})[1]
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


def test_nothing_on_epics_port_says_unreachable_with_the_steps_that_turn_it_on(both, tmp_path) -> None:
    fetch, _listener, _running = both
    py, rs = fetch()
    assert rs == py and rs["epic_mcp_online"] is False and rs["epic_mcp_reason"] == "unreachable"
    assert len(rs["epic_mcp_setup_steps"]) == 4 and rs["epic_mcp_setup_steps"][0].startswith("Enable this island in Ducky")
    # An Unreal Engine project: its editor is Unreal Editor, and the steps are that editor's.
    game = tmp_path / "Game"
    game.mkdir()
    (game / "Game.uproject").write_text("{}", encoding="utf-8")
    py, rs = fetch(str(game))
    assert rs == py and rs["status_text"] == "Unreal project · Unreal Editor MCP offline"
    assert rs["epic_mcp_setup_steps"][0].startswith("In Unreal Editor 5.8 or newer")


def test_the_program_on_epics_port_decides_what_the_status_says(both, epic_port, tmp_path) -> None:
    fetch, _listener, _running = both
    island = _island(tmp_path, "Isle", "isle-mount")
    epic_port.listen("UnrealEditorFortnite-Win64-Shipping.exe")
    py, rs = fetch(str(island))
    assert rs == py and rs["epic_mcp_online"] is True and rs["epic_mcp_editor"] == "uefn" and rs["epic_mcp_setup_steps"] == []
    assert rs["status_text"].endswith(" · UEFN MCP online") and rs["selected_project_mount"] == "isle-mount"
    assert not [key for key in rs if "toolsets" in key]  # an old switch agents took for "MCP is off"
    # Unreal Editor on UEFN's port: an island's work is not sent there, and the steps say why.
    epic_port.listen("UnrealEditor.exe")
    py, rs = fetch(str(island))
    assert rs == py and rs["epic_mcp_online"] is False and rs["epic_mcp_reason"] == "other_editor" and rs["epic_mcp_editor"] == "unreal"
    assert rs["status_text"].endswith(" · MCP port held by Unreal Editor")
    assert rs["epic_mcp_setup_steps"][0].startswith("Port ") and "restart Unreal Editor once" in " ".join(rs["epic_mcp_setup_steps"])
    # No island selected: Unreal Editor is used where it is, with the note that it moves.
    py, rs = fetch()
    assert rs == py and rs["epic_mcp_online"] is True and rs["status_text"].endswith(" · Unreal Editor MCP online") and rs["epic_mcp_note"]
    # Any other program: its name.
    epic_port.listen("python.exe")
    py, rs = fetch(str(island))
    assert rs == py and rs["epic_mcp_reason"] == "port_taken" and rs["status_text"].endswith(" · MCP port taken by another program")
    assert "python.exe" in rs["epic_mcp_setup_steps"][0]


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

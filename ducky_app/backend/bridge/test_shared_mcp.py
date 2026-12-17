"""Shared MCP daemon: flag default, identity isolation, cancel, tools/list."""

from __future__ import annotations

import hashlib
import json
import os
import socket
import threading
import time
from pathlib import Path
from types import SimpleNamespace

import pytest

from backend.bridge import shared_mcp
from backend.uefn_plugins.plugin_host.testing import patch_host
from frontend import mcp_block
from frontend.settings import PanelSettings


@pytest.fixture(autouse=True)
def _outside_any_agent_host(monkeypatch):
    """Run from an agent host's shell, the slot env would point every state file at h<slot>."""
    monkeypatch.delenv(shared_mcp.SLOT_ENV, raising=False)
    # Off Windows with no UEFN route, UEFN-only names (the fake `ping`) are hidden and refused.
    monkeypatch.setenv("UEFN_DUCKY_UEFN_ROUTE", "local")


def _fake_tools() -> list[SimpleNamespace]:
    return [
        SimpleNamespace(
            name="ping",
            description="p",
            inputSchema={"type": "object", "properties": {}},
        ),
        SimpleNamespace(
            name="workspace_write_file",
            description="w",
            inputSchema={"type": "object"},
        ),
    ]


class FakeMcp:
    _ducky_skip_plugin_wait = True

    def __init__(self) -> None:
        self.seen: list[str] = []
        self.unblock = threading.Event()
        tools = _fake_tools()
        self._tool_manager = SimpleNamespace(_tools={t.name: t for t in tools})

    async def list_tools(self):
        return _fake_tools()

    async def call_tool(self, name, arguments):
        from backend.workspace.identity import current

        ctx = current()
        run_id = ctx.run_id if ctx else ""
        self.seen.append(run_id)
        if (arguments or {}).get("hold"):
            import asyncio

            await asyncio.sleep(20)
        if (arguments or {}).get("block"):
            # Blocks the daemon loop the way ducky_ask_user does. tools/list
            # must still return from the tool-manager snapshot.
            self.unblock.wait(30)
        return [{"type": "text", "text": f"{name}:{run_id}"}]


def _fingerprint(tools: list[dict]) -> str:
    blob = json.dumps(
        [(t.get("name"), t.get("inputSchema")) for t in tools],
        sort_keys=True,
        separators=(",", ":"),
    )
    return hashlib.sha256(blob.encode()).hexdigest()


def serve(mcp: FakeMcp, monkeypatch, tmp_path: Path) -> threading.Thread:
    """Run the shared daemon for *mcp* on a thread, its state file in *tmp_path*."""
    monkeypatch.setattr("frontend.settings.default_app_data_dir", lambda: tmp_path)
    shared_mcp.reset_for_tests()
    t = threading.Thread(target=shared_mcp.serve_daemon, args=(mcp,), daemon=True)
    t.start()
    shared_mcp.wait_ready(8.0)
    return t


def _hello(run_id: str, *, key=None, ready_s: float = 8.0):
    state = shared_mcp.wait_ready(ready_s)
    sock = shared_mcp.connect_and_hello(
        token=str(state["token"]),
        key=key or state["key"],
        identity={"run_id": run_id, "conv_id": f"c-{run_id}"},
        timeout_s=8,
        host=str(state.get("host") or "127.0.0.1"),
        port=int(state.get("port") or 0),
    )
    sock.settimeout(8.0)
    return sock

hello = _hello  # the public name other packages' tests import



def _rpc(handle: int, method: str, params: dict | None = None, req_id: int = 1) -> dict:
    shared_mcp.write_frame(
        handle, {"op": "mcp", "id": req_id, "method": method, "params": params or {}}
    )
    reply = shared_mcp.read_frame(handle)
    # A list_changed or progress notice can arrive first (no id): a client skips it.
    while reply.get("op") == "mcp" and "method" in reply and reply.get("id") != req_id:
        reply = shared_mcp.read_frame(handle)
    assert reply.get("op") == "mcp"
    if reply.get("error"):
        raise RuntimeError(reply["error"])
    return reply.get("result") or {}


def test_flag_default_on(monkeypatch) -> None:
    # On by default since Nov 4 2026: off, each running agent got its own ~0.6 GB tool server.
    monkeypatch.delenv("UEFN_DUCKY_SHARED_MCP", raising=False)
    monkeypatch.delenv(shared_mcp.SLOT_ENV, raising=False)
    assert shared_mcp.enabled(PanelSettings()) is True
    assert shared_mcp.enabled(PanelSettings(shared_mcp=False)) is False


def test_agent_hosts_share_one_server_each(monkeypatch, tmp_path) -> None:
    monkeypatch.delenv("UEFN_DUCKY_SHARED_MCP", raising=False)
    monkeypatch.setattr("frontend.settings.default_app_data_dir", lambda: tmp_path)
    monkeypatch.setenv(shared_mcp.SLOT_ENV, "2")
    assert shared_mcp.enabled(PanelSettings()) is True
    assert shared_mcp.state_path() == tmp_path / "shared_mcp-h2.json"
    monkeypatch.setenv(shared_mcp.SLOT_ENV, "5")
    assert shared_mcp.state_path() == tmp_path / "shared_mcp-h5.json"
    # The off switch still wins.
    monkeypatch.setenv("UEFN_DUCKY_SHARED_MCP", "0")
    assert shared_mcp.enabled() is False
    monkeypatch.delenv(shared_mcp.SLOT_ENV)
    assert shared_mcp.state_path() == tmp_path / "shared_mcp.json"


def test_flag_env_on(monkeypatch) -> None:
    monkeypatch.setenv("UEFN_DUCKY_SHARED_MCP", "1")
    assert shared_mcp.enabled() is True
    monkeypatch.setenv("UEFN_DUCKY_SHARED_MCP", "0")
    assert shared_mcp.enabled(PanelSettings(shared_mcp=True)) is False


def test_server_block_unchanged_when_flag_off(monkeypatch) -> None:
    monkeypatch.delenv("UEFN_DUCKY_SHARED_MCP", raising=False)
    block = mcp_block.build_uefn_server_block(PanelSettings())
    assert "DUCKY_SHARED_MCP" not in (block.get("env") or {})


def test_adapter_stops_stale_daemon_before_spawn(monkeypatch, tmp_path) -> None:
    """An older shared daemon must not keep answering a newer app."""
    from frontend import shared_mcp_adapter as ad

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))  # Linux app data reads XDG
    monkeypatch.setenv("UEFN_DUCKY_APP_VERSION", "9.9.9")
    state_dir = tmp_path / "UEFN-Ducky"
    state_dir.mkdir()
    path = state_dir / "shared_mcp.json"
    path.write_text(json.dumps({
        "host": "127.0.0.1",
        "port": 1,
        "token": "t",
        "key": {"version": "1.0.0", "port": "4200", "project": ""},
        "pid": 999999,
    }), encoding="utf-8")
    stopped: list[int] = []

    def _stop(pid: int) -> None:
        stopped.append(pid)
        path.unlink()

    spawned: list[list[str]] = []
    monkeypatch.setattr(ad, "_stop_bridge_pid", _stop)
    monkeypatch.setattr(ad, "_spawn_daemon", lambda args: spawned.append(args))
    assert ad.connect(["--port", "4200"], timeout_s=0.3) is None
    assert stopped == [999999]
    assert spawned == [["--port", "4200"]]


def test_adapter_falls_back_when_no_daemon(monkeypatch, tmp_path) -> None:
    """No daemon reachable -> run() is False so run_bridge continues dedicated."""
    from frontend import shared_mcp_adapter as ad

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))  # Linux app data reads XDG
    spawned: list[list[str]] = []
    monkeypatch.setattr(ad, "_spawn_daemon", lambda args: spawned.append(args))
    assert ad.connect(["--port", "4200"], timeout_s=0.3) is None
    assert spawned == [["--port", "4200"]]


def test_adapter_relays_to_daemon(monkeypatch, tmp_path) -> None:
    """Adapter hello + tools/list via the same frames the daemon speaks."""
    from frontend import shared_mcp_adapter as ad

    mcp = FakeMcp()
    thread = serve(mcp, monkeypatch, tmp_path)
    try:
        state = shared_mcp.wait_ready(8.0)
        sock = ad._try_hello({"host": state["host"], "port": state["port"], "token": state["token"], "key": state["key"]})
        assert sock is not None
        ad._write_frame(sock, {"op": "mcp", "id": 1, "method": "tools/list", "params": {}})
        reply = ad._read_frame(sock)
        assert [t["name"] for t in reply["result"]["tools"]] == ["ping", "workspace_write_file"]
        sock.close()
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_keys_compatible() -> None:
    a = {"version": "1.2.1", "port": "4200", "project": r"C:/Game"}
    b = {"version": "1.2.1", "port": "4200", "project": "c:/game"}
    assert shared_mcp.keys_compatible(a, b)
    assert not shared_mcp.keys_compatible(a, {**b, "port": "4201"})


def test_concurrent_run_ids_isolated(monkeypatch, tmp_path) -> None:
    mcp = FakeMcp()
    thread = serve(mcp, monkeypatch, tmp_path)
    try:
        a = _hello("run-a")
        b = _hello("run-b")
        ra = _rpc(a, "tools/call", {"name": "workspace_write_file", "arguments": {}}, 1)
        rb = _rpc(b, "tools/call", {"name": "workspace_write_file", "arguments": {}}, 1)
        texts = [
            (ra.get("content") or [{}])[0].get("text"),
            (rb.get("content") or [{}])[0].get("text"),
        ]
        assert texts == ["workspace_write_file:run-a", "workspace_write_file:run-b"]
        assert set(mcp.seen) == {"run-a", "run-b"}
        shared_mcp.write_frame(a, {"op": "bye"})
        shared_mcp.write_frame(b, {"op": "bye"})
        shared_mcp.close_handle(a)
        shared_mcp.close_handle(b)
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_many_agents_at_once_each_get_their_own_answers(monkeypatch, tmp_path) -> None:
    # A host's agents share one daemon: 8 clients x 20 calls at the same time, every
    # answer back to the client that asked, under its own identity, none lost or swapped.
    mcp = FakeMcp()
    thread = serve(mcp, monkeypatch, tmp_path)
    clients, calls = 8, 20
    got: dict[str, list[str]] = {}
    errors: list[BaseException] = []

    def agent(i: int) -> None:
        run = f"run-{i}"
        try:
            sock = _hello(run)
            texts = []
            for n in range(calls):
                reply = _rpc(sock, "tools/call", {"name": "workspace_write_file", "arguments": {}}, n + 1)
                texts.append((reply.get("content") or [{}])[0].get("text"))
            got[run] = texts
            shared_mcp.write_frame(sock, {"op": "bye"})
            shared_mcp.close_handle(sock)
        except BaseException as exc:  # noqa: BLE001 - reported below
            errors.append(exc)

    try:
        started = time.monotonic()
        workers = [threading.Thread(target=agent, args=(i,)) for i in range(clients)]
        for w in workers:
            w.start()
        for w in workers:
            w.join(timeout=30)
        assert not errors, errors
        assert time.monotonic() - started < 20
        assert set(got) == {f"run-{i}" for i in range(clients)}
        for run, texts in got.items():
            assert texts == [f"workspace_write_file:{run}"] * calls
        assert len(mcp.seen) == clients * calls
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_cancel_does_not_kill_other_client(monkeypatch, tmp_path) -> None:
    mcp = FakeMcp()
    thread = serve(mcp, monkeypatch, tmp_path)
    try:
        a = _hello("run-a")
        b = _hello("run-b")
        shared_mcp.write_frame(
            a,
            {
                "op": "mcp",
                "id": 7,
                "method": "tools/call",
                "params": {"name": "ping", "arguments": {"hold": True}},
            },
        )
        time.sleep(0.2)
        shared_mcp.write_frame(a, {"op": "cancel", "id": 7})
        # drain cancel ack + call result
        for _ in range(3):
            try:
                shared_mcp.read_frame(a)
            except Exception:
                break
        rb = _rpc(b, "tools/call", {"name": "ping", "arguments": {}}, 2)
        assert (rb.get("content") or [{}])[0].get("text") == "ping:run-b"
        shared_mcp.close_handle(a)
        shared_mcp.close_handle(b)
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_tools_list_fingerprint_stable(monkeypatch, tmp_path) -> None:
    mcp = FakeMcp()
    thread = serve(mcp, monkeypatch, tmp_path)
    try:
        a = _hello("run-a")
        b = _hello("run-b")
        la = _rpc(a, "tools/list")
        lb = _rpc(b, "tools/list")
        assert _fingerprint(la["tools"]) == _fingerprint(lb["tools"])
        assert [t["name"] for t in la["tools"]] == ["ping", "workspace_write_file"]
        shared_mcp.close_handle(a)
        shared_mcp.close_handle(b)
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_hello_rejects_incompatible_key(monkeypatch, tmp_path) -> None:
    mcp = FakeMcp()
    thread = serve(mcp, monkeypatch, tmp_path)
    try:
        state = shared_mcp.wait_ready(8.0)
        bad = {**state["key"], "port": "9999"}
        with pytest.raises(RuntimeError, match="key_mismatch"):
            shared_mcp.connect_and_hello(
                token=str(state["token"]),
                key=bad,
                identity={"run_id": "x"},
                timeout_s=4,
                host=str(state.get("host") or "127.0.0.1"),
                port=int(state.get("port") or 0),
            )
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_a_silent_or_oversized_client_is_dropped_before_its_hello(monkeypatch, tmp_path) -> None:
    import struct

    monkeypatch.setattr(shared_mcp, "_HELLO_TIMEOUT_S", 0.5)
    mcp = FakeMcp()
    thread = serve(mcp, monkeypatch, tmp_path)
    try:
        state = shared_mcp.wait_ready(8.0)
        address = (str(state.get("host") or "127.0.0.1"), int(state.get("port") or 0))
        silent = socket.create_connection(address, timeout=5)
        silent.settimeout(5)
        started = time.time()
        assert silent.recv(1) == b"", "a silent client is closed by the server"
        assert time.time() - started < 4
        silent.close()
        big = socket.create_connection(address, timeout=5)
        big.settimeout(5)
        big.sendall(struct.pack(">I", 1024 * 1024))  # a 1 MB frame before any hello
        assert big.recv(1) == b"", "an oversized pre-hello frame is refused"
        big.close()
        with pytest.raises(RuntimeError):
            shared_mcp.connect_and_hello(token="wrong", key=state["key"], identity={"run_id": "x"}, timeout_s=4, host=address[0], port=address[1])
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_ready_plugins_skip_the_long_wait(monkeypatch) -> None:
    """A loaded plugin host returns the catalog without the 45s/20s waits."""
    waited: list[float] = []

    def _wait(timeout: float = 45.0) -> bool:
        waited.append(float(timeout))
        return True

    patch_host(monkeypatch, "plugins_ready", lambda: True)
    monkeypatch.setattr("backend.bridge.plugin_gate.wait_until_plugins_loaded", _wait)
    monkeypatch.setattr(
        "backend.mcp_plugins.bridge_proxy.wait_until_nested_proxies_synced", _wait
    )
    tool = SimpleNamespace(name="ducky_plugin_scaffold", description="s", inputSchema={})
    mcp = SimpleNamespace(
        _ducky_skip_plugin_wait=False,
        _tool_manager=SimpleNamespace(_tools={tool.name: tool}),
    )
    rows = shared_mcp.list_tools_for_handshake(mcp)
    assert [t["name"] for t in rows] == ["ducky_plugin_scaffold"]
    assert waited == []


def test_tools_list_returns_while_a_call_blocks_the_loop(monkeypatch, tmp_path) -> None:
    mcp = FakeMcp()
    thread = serve(mcp, monkeypatch, tmp_path)
    try:
        a = _hello("run-a")
        b = _hello("run-b")
        shared_mcp.write_frame(
            a,
            {
                "op": "mcp",
                "id": 9,
                "method": "tools/call",
                "params": {"name": "ping", "arguments": {"block": True}},
            },
        )
        time.sleep(0.3)
        # The call stays blocked until the list is back, so an answer at all (within the
        # socket's 8 s) proves tools/list never waited for it; a 2 s budget timed the runner.
        listed = _rpc(b, "tools/list")
        assert [t["name"] for t in listed["tools"]] == ["ping", "workspace_write_file"]
        mcp.unblock.set()  # let the call finish so its thread does not write a closed socket
        try:
            shared_mcp.read_frame(a)
        except Exception:
            pass
        shared_mcp.close_handle(a)
        shared_mcp.close_handle(b)
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_gui_closed_daemon_lists_tools(monkeypatch, tmp_path) -> None:
    """No WebView: adapter can start the daemon and list tools."""
    mcp = FakeMcp()
    thread = serve(mcp, monkeypatch, tmp_path)
    try:
        h = _hello("headless")
        listed = _rpc(h, "tools/list")
        assert listed["tools"][0]["name"] == "ping"
        shared_mcp.close_handle(h)
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


class WaitingMcp(FakeMcp):
    """Two sync tools: one waits (on its thread) until another agent's call lands.

    That is run_workflow waiting for a workflow agent which itself needs a tool from
    the same daemon. On the daemon loop the first call blocked the second forever.
    """

    def __init__(self) -> None:
        super().__init__()
        self.answered = threading.Event()
        for name in ("run_workflow", "workspace_list_verse_errors"):
            self._tool_manager._tools[name] = SimpleNamespace(name=name, is_async=False)

    async def call_tool(self, name, arguments):
        from backend.workspace.identity import current

        run_id = current().run_id
        if name == "run_workflow":
            # FastMCP calls a sync tool inline: this is that body.
            assert self.answered.wait(5), "the workflow agent's tool call never ran"
        else:
            self.answered.set()
        return [{"type": "text", "text": f"{name}:{run_id}"}]


def test_a_sync_tool_waiting_on_another_agent_does_not_deadlock(monkeypatch, tmp_path) -> None:
    mcp = WaitingMcp()
    thread = serve(mcp, monkeypatch, tmp_path)
    try:
        caller = _hello("run-caller")
        agent = _hello("run-agent")
        shared_mcp.write_frame(
            caller,
            {"op": "mcp", "id": 1, "method": "tools/call", "params": {"name": "run_workflow", "arguments": {}}},
        )
        time.sleep(0.2)  # run_workflow is now waiting
        ra = _rpc(agent, "tools/call", {"name": "workspace_list_verse_errors", "arguments": {}}, 2)
        assert (ra.get("content") or [{}])[0].get("text") == "workspace_list_verse_errors:run-agent"
        rc = shared_mcp.read_frame(caller)
        assert (rc.get("result", {}).get("content") or [{}])[0].get("text") == "run_workflow:run-caller"
        shared_mcp.close_handle(caller)
        shared_mcp.close_handle(agent)
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_tools_keep_their_arguments_over_the_shared_bridge() -> None:
    from mcp.server.fastmcp import FastMCP

    mcp = FastMCP("t")
    mcp._ducky_skip_plugin_wait = True

    @mcp.tool()
    def make_plan(title: str, body: str = "") -> str:
        """Make a plan."""
        return title

    (row,) = shared_mcp.list_tools_for_handshake(mcp)
    schema = row["inputSchema"]
    assert set(schema["properties"]) == {"title", "body"}
    assert schema["required"] == ["title"]


def test_a_reconnect_inside_the_idle_window_keeps_the_server(monkeypatch, tmp_path) -> None:
    # 1.5 s: with 0.4 s a slow Intel Mac runner passed the whole window before run-2's hello (refused).
    monkeypatch.setattr(shared_mcp, "_IDLE_EXIT_S", 1.5)
    thread = serve(FakeMcp(), monkeypatch, tmp_path)
    try:
        first = _hello("run-1")
        shared_mcp.write_frame(first, {"op": "bye"})
        shared_mcp.close_handle(first)
        time.sleep(0.15)  # first client gone, idle timer running
        second = _hello("run-2")
        time.sleep(2.0)  # the old timer fires while run-2 is connected
        assert shared_mcp.serving()
        assert [t["name"] for t in _rpc(second, "tools/list")["tools"]] == ["ping", "workspace_write_file"]
        shared_mcp.write_frame(second, {"op": "bye"})
        shared_mcp.close_handle(second)
        thread.join(timeout=5)  # really idle now: it stops on its own
        assert not thread.is_alive()
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_a_workflow_run_started_here_keeps_the_server_past_idle(monkeypatch, tmp_path) -> None:
    """Nov 3 2026: a release started from chat (its thread lives in this server) died as
    "Stopped" when the server idled out 15 minutes after the agent's turn ended."""
    from backend.automations import runner

    monkeypatch.setattr(shared_mcp, "_IDLE_EXIT_S", 0.3)
    monkeypatch.setitem(runner._ACTIVE, "release", {"run1": threading.Event()})
    thread = serve(FakeMcp(), monkeypatch, tmp_path)
    try:
        sock = _hello("run-1")
        shared_mcp.write_frame(sock, {"op": "bye"})
        shared_mcp.close_handle(sock)
        time.sleep(1.2)  # several idle windows pass while the run goes on
        assert shared_mcp.serving() and thread.is_alive()
        runner._ACTIVE.pop("release")  # the run ends: the next idle window stops it
        thread.join(timeout=5)
        assert not thread.is_alive()
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_reconnects_keep_one_idle_timer(monkeypatch, tmp_path) -> None:
    """Every disconnect started a 15-minute idle timer thread that was never
    cancelled, so a team run piled up one sleeping thread per agent turn."""

    def idle_timers() -> list[threading.Thread]:
        return [
            t for t in threading.enumerate()
            if isinstance(t, threading.Timer) and t.function is shared_mcp._idle_expired and t.is_alive()
        ]

    thread = serve(FakeMcp(), monkeypatch, tmp_path)
    try:
        for n in range(30):
            sock = _hello(f"turn-{n}")
            shared_mcp.write_frame(sock, {"op": "bye"})
            shared_mcp.read_frame(sock)
            shared_mcp.close_handle(sock)
        deadline = time.monotonic() + 3
        while len(idle_timers()) > 1 and time.monotonic() < deadline:
            time.sleep(0.05)
        assert len(idle_timers()) <= 1, f"{len(idle_timers())} idle timers alive"
        assert shared_mcp.serving()
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)
        shared_mcp.reset_for_tests()


def _probe() -> None:
    """What the agent host's readiness gate does every turn: hello, then bye. Once the daemon
    has stopped, waiting 8 s for its state would add 8 s to the time it took to stop (macOS)."""
    sock = _hello("readiness", ready_s=0.5)
    shared_mcp.write_frame(sock, {"op": "bye"})
    shared_mcp.read_frame(sock)
    shared_mcp.close_handle(sock)


def test_readiness_hellos_do_not_keep_an_idle_daemon_alive(monkeypatch, tmp_path) -> None:
    """Nov 4 2026: a host's daemon with 0 agents stayed up for hours at ~700 MB because each
    turn's readiness hello restarted its idle window."""
    monkeypatch.setattr(shared_mcp, "_IDLE_EXIT_S", 0.6)
    # When the idle timer itself stopped it: a probe or a join slowed by a loaded Mac runner
    # (8.7 s of wall time) never counts against the daemon.
    stops: list[float] = []
    stop = shared_mcp.request_stop
    monkeypatch.setattr(shared_mcp, "request_stop", lambda *a, **k: (stops.append(time.monotonic()), stop(*a, **k))[1])
    thread = serve(FakeMcp(), monkeypatch, tmp_path)
    try:
        started = time.monotonic()
        while thread.is_alive() and time.monotonic() - started < 3.0:
            try:
                _probe()  # far more often than the idle window
            except (OSError, RuntimeError, EOFError):
                break  # it stopped between probes
            time.sleep(0.1)
        thread.join(timeout=10)
        assert not thread.is_alive()
        assert stops and stops[0] - started < 2.0  # one idle window after start, not never
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_a_daemon_with_a_connected_agent_stays_up(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr(shared_mcp, "_IDLE_EXIT_S", 0.3)
    thread = serve(FakeMcp(), monkeypatch, tmp_path)
    try:
        agent = _hello("run-1")
        _rpc(agent, "tools/list")
        _probe()  # a probe leaving must not stop the agent's daemon
        time.sleep(1.0)
        assert shared_mcp.serving() and thread.is_alive()
        assert [t["name"] for t in _rpc(agent, "tools/list", req_id=2)["tools"]] == ["ping", "workspace_write_file"]
        shared_mcp.write_frame(agent, {"op": "bye"})
        shared_mcp.close_handle(agent)
        thread.join(timeout=5)  # agent gone: one idle window later it stops
        assert not thread.is_alive()
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)


def test_an_adapter_never_stops_a_newer_daemon(monkeypatch) -> None:
    """An agent still on the old exe killing a newer daemon cut every newer agent off."""
    from frontend import shared_mcp_adapter as ad

    monkeypatch.setenv("UEFN_DUCKY_APP_VERSION", "1.2.360")
    assert ad._stale({"key": {"version": "1.2.361"}}) is False
    assert ad._stale({"key": {"version": "1.2.99"}}) is True
    assert ad._stale({"key": {"version": "1.2.360"}}) is False


def test_the_app_starts_the_daemon_outside_any_agent(monkeypatch) -> None:
    """The daemon is the app's child: stopping the agent that asked for it cannot kill it."""
    import subprocess

    monkeypatch.setenv("UEFN_DUCKY_SHARED_MCP", "1")
    monkeypatch.setenv("DUCKY_RUN_ID", "run-of-some-agent")
    monkeypatch.setenv("_PYI_ARCHIVE_FILE", "x")
    monkeypatch.setattr(shared_mcp, "_spawned_at", 0.0)
    monkeypatch.setattr(shared_mcp, "_daemon_answers", lambda: False)
    started: list[tuple[list[str], dict]] = []
    from backend.store import db

    db.connect()  # ducky.db's schema comes from a Ducky-Backend process: made before Popen is faked
    monkeypatch.setattr(subprocess, "Popen", lambda cmd, **kw: started.append((cmd, kw["env"])))

    assert shared_mcp.start_daemon_from_app() == {"ok": True, "started": True}
    cmd, env = started[0]
    assert cmd[-1] == "--shared-daemon" and "--adapter" not in cmd
    assert not any(k.startswith(("DUCKY_", "_PYI_")) for k in env)
    # A second agent asking while it boots does not start another one.
    assert shared_mcp.start_daemon_from_app()["starting"] is True
    assert len(started) == 1
    monkeypatch.setattr(shared_mcp, "_daemon_answers", lambda: True)
    monkeypatch.setattr(shared_mcp, "_spawned_at", 0.0)
    assert shared_mcp.start_daemon_from_app() == {"ok": True, "started": False}
    assert len(started) == 1


def test_an_adapter_asks_the_app_before_starting_the_daemon_itself(monkeypatch) -> None:
    from frontend import shared_mcp_adapter as ad

    flags: list[int] = []

    def _popen(cmd, **kw):
        flags.append(kw["creationflags"])
        if kw["creationflags"] & ad._CREATE_BREAKAWAY_FROM_JOB:
            raise PermissionError("job refuses breakaway")

    monkeypatch.setattr(ad.subprocess, "Popen", _popen)
    monkeypatch.setattr(ad, "_ask_app_to_start", lambda: True)
    ad._spawn_daemon(["--port", "4200"])
    assert flags == []
    monkeypatch.setattr(ad, "_ask_app_to_start", lambda: False)
    ad._spawn_daemon(["--port", "4200"])
    if os.name == "nt":
        assert len(flags) == 2
        assert flags[0] & ad._CREATE_BREAKAWAY_FROM_JOB
        assert not flags[1] & ad._CREATE_BREAKAWAY_FROM_JOB
    else:
        assert len(flags) == 1


class _FrameDaemon:
    """A daemon that answers the first ``answer`` requests, then holds the rest."""

    def __init__(self, state_dir: Path, name: str, answer: int) -> None:
        self.name = name
        self.answer = answer
        self.conns: list[socket.socket] = []
        self.listen = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.listen.bind(("127.0.0.1", 0))
        self.listen.listen(4)
        port = self.listen.getsockname()[1]
        (state_dir / "shared_mcp.json").write_text(json.dumps({
            "host": "127.0.0.1", "port": port, "token": "t",
            "key": {"version": "1.0.0", "port": "4200", "project": ""}, "pid": 0,
        }), encoding="utf-8")
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self) -> None:
        try:
            while True:
                conn, _ = self.listen.accept()
                self.conns.append(conn)
                threading.Thread(target=self._serve, args=(conn,), daemon=True).start()
        except OSError:
            return

    def _serve(self, conn: socket.socket) -> None:
        try:
            shared_mcp.read_frame(conn)
            shared_mcp.write_frame(conn, {"op": "hello_ok"})
            while True:
                msg = shared_mcp.read_frame(conn)
                if msg.get("op") != "mcp" or self.answer <= 0:
                    continue
                self.answer -= 1
                shared_mcp.write_frame(conn, {"op": "mcp", "id": msg["id"], "result": {"from": self.name}})
        except (OSError, EOFError, ValueError):
            return

    def kill(self) -> None:
        try:
            self.listen.shutdown(socket.SHUT_RDWR)  # Linux: wakes the blocked accept()
        except OSError:
            pass
        self.listen.close()
        for conn in self.conns:
            try:
                conn.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            conn.close()


def test_an_adapter_reconnects_when_the_daemon_dies(monkeypatch, tmp_path) -> None:
    """Agents never restart an MCP server: the adapter must outlive its daemon."""
    from frontend import shared_mcp_adapter as ad

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))  # Linux app data reads XDG
    monkeypatch.setenv("UEFN_DUCKY_APP_VERSION", "1.0.0")
    state_dir = tmp_path / "UEFN-Ducky"
    state_dir.mkdir()
    first = _FrameDaemon(state_dir, "first", answer=1)
    replacements: list[_FrameDaemon] = []
    monkeypatch.setattr(
        ad, "_spawn_daemon", lambda args: replacements.append(_FrameDaemon(state_dir, "second", answer=9))
    )
    monkeypatch.setattr(ad.os, "_exit", lambda code: pytest.fail("adapter gave up"))

    in_r, in_w = os.pipe()
    out_r, out_w = os.pipe()
    stdin, stdout = os.fdopen(in_r, "rb", buffering=0), os.fdopen(out_w, "wb", buffering=0)
    monkeypatch.setattr(ad.sys, "stdin", SimpleNamespace(buffer=stdin))
    monkeypatch.setattr(ad.sys, "stdout", SimpleNamespace(buffer=stdout))
    writer = os.fdopen(in_w, "wb", buffering=0)
    reader = os.fdopen(out_r, "rb", buffering=0)
    replies: list[dict] = []

    def _read_replies() -> None:
        buf = b""
        while chunk := reader.read(65536):
            buf += chunk
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                replies.append(json.loads(line))

    replying = threading.Thread(target=_read_replies, daemon=True)
    replying.start()
    relay = threading.Thread(target=ad.run, args=(["--port", "4200"],), daemon=True)
    relay.start()

    def _send(msg: dict) -> None:
        writer.write(json.dumps(msg).encode() + b"\n")

    def _wait_for(n: int) -> dict:
        deadline = time.time() + 8
        while len(replies) < n and time.time() < deadline:
            time.sleep(0.02)
        return {r["id"]: r for r in replies}

    try:
        _send({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})
        _wait_for(1)
        _send({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "x", "arguments": {}}})
        _send({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}})
        time.sleep(0.3)  # both held by the first daemon
        first.kill()
        by_id = _wait_for(3)
        assert by_id[1]["result"] == {"from": "first"}
        assert by_id[2]["result"]["isError"] is True
        assert "restarted" in by_id[2]["result"]["content"][0]["text"]
        assert by_id[3]["result"] == {"from": "second"}  # resent to the new daemon
        _send({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "x", "arguments": {}}})
        assert _wait_for(4)[4]["result"] == {"from": "second"}
    finally:
        writer.close()
        relay.join(timeout=5)
        stdin.close()
        stdout.close()  # the reader sees the end
        replying.join(timeout=5)
        reader.close()
        for daemon in replacements:
            daemon.kill()
    assert not relay.is_alive()
    assert len(replacements) == 1  # closing stdin did not start another daemon


def test_an_adapter_outlives_a_long_ducky_restart(monkeypatch, tmp_path) -> None:
    """Nov 11 2026: Ducky updated itself, no tool server answered within 30 s, the adapter
    exited, and the open Codex session had no Ducky tools until Codex was restarted."""
    from frontend import shared_mcp_adapter as ad

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))  # Linux app data reads XDG
    monkeypatch.setenv("UEFN_DUCKY_APP_VERSION", "1.0.0")
    state_dir = tmp_path / "UEFN-Ducky"
    state_dir.mkdir()
    first = _FrameDaemon(state_dir, "first", answer=1)
    asked: list[list[str]] = []
    app_asks: list[int] = []
    monkeypatch.setattr(ad, "_spawn_daemon", lambda args: asked.append(args))  # the app is down: nothing starts
    monkeypatch.setattr(ad, "_ask_app_to_start", lambda: app_asks.append(1) and False)  # nobody answers
    monkeypatch.setattr(ad, "_FIRST_WAIT_S", 0.3)
    monkeypatch.setattr(ad, "_ASK_EVERY_S", 0.2)
    monkeypatch.setattr(ad, "_WATCH_S", 20.0)
    monkeypatch.setattr(ad, "_HOLD_CALL_S", 0.2)
    monkeypatch.setattr(ad.os, "_exit", lambda code: pytest.fail("adapter gave up"))

    in_r, in_w = os.pipe()
    out_r, out_w = os.pipe()
    stdin, stdout = os.fdopen(in_r, "rb", buffering=0), os.fdopen(out_w, "wb", buffering=0)
    monkeypatch.setattr(ad.sys, "stdin", SimpleNamespace(buffer=stdin))
    monkeypatch.setattr(ad.sys, "stdout", SimpleNamespace(buffer=stdout))
    writer = os.fdopen(in_w, "wb", buffering=0)
    reader = os.fdopen(out_r, "rb", buffering=0)
    replies: list[dict] = []

    def _read_replies() -> None:
        buf = b""
        while chunk := reader.read(65536):
            buf += chunk
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                replies.append(json.loads(line))

    replying = threading.Thread(target=_read_replies, daemon=True)
    replying.start()
    relay = threading.Thread(target=ad.run, args=(["--port", "4200"],), daemon=True)
    relay.start()

    def _send(msg: dict) -> None:
        writer.write(json.dumps(msg).encode() + b"\n")

    def _wait_for(n: int) -> dict:
        deadline = time.time() + 8
        while len(replies) < n and time.time() < deadline:
            time.sleep(0.02)
        return {r["id"]: r for r in replies}

    second: _FrameDaemon | None = None
    try:
        _send({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})
        _wait_for(1)
        first.kill()  # Ducky closes to update itself
        time.sleep(0.8)  # past the first wait: no tool server yet, and the adapter is still here
        assert relay.is_alive()
        _send({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "x", "arguments": {}}})
        down = _wait_for(2)[2]
        assert down["result"]["isError"] is True and "not running or is restarting" in down["result"]["content"][0]["text"]
        _send({"jsonrpc": "2.0", "id": 3, "method": "tools/list", "params": {}})  # waits for the server
        time.sleep(0.3)
        assert 3 not in {r["id"] for r in replies}
        deadline = time.time() + 30  # a try at a dead port takes Windows about 2 s
        while len(app_asks) < 2 and time.time() < deadline:
            time.sleep(0.05)

        second = _FrameDaemon(state_dir, "second", answer=9)  # the updated app starts its own
        assert _wait_for(3)[3]["result"] == {"from": "second"}
        _send({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "x", "arguments": {}}})
        assert _wait_for(4)[4]["result"] == {"from": "second"}
    finally:
        writer.close()
        relay.join(timeout=5)
        stdin.close()
        stdout.close()  # the reader sees the end
        replying.join(timeout=5)
        reader.close()
        if second is not None:
            second.kill()
    assert not relay.is_alive()
    assert len(asked) == 1  # started one from here once, not once per try
    assert len(app_asks) >= 2  # and kept asking a running app, which is cheap


def test_an_adapter_keeps_asking_a_running_app_that_said_starting(monkeypatch, tmp_path) -> None:
    """Seen live Nov 12 2026: the app answers "starting" for 45 s after it started a tool server,
    also when that one has since died. One ask and a two-minute wait left agents without tools
    for 150 s; asking every few seconds gets the next one as soon as the app starts it."""
    from frontend import shared_mcp_adapter as ad

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))  # Linux app data reads XDG
    monkeypatch.setenv("UEFN_DUCKY_APP_VERSION", "1.0.0")
    state_dir = tmp_path / "UEFN-Ducky"
    state_dir.mkdir()
    first = _FrameDaemon(state_dir, "first", answer=1)
    replacements: list[_FrameDaemon] = []
    asks: list[int] = []

    def app_start() -> bool:
        asks.append(1)
        if len(asks) == 3:  # the hold is over: the app starts one now
            replacements.append(_FrameDaemon(state_dir, "second", answer=9))
        return True  # {"ok": true, "starting": true} until then

    monkeypatch.setattr(ad, "_spawn_daemon", lambda args: app_start())
    monkeypatch.setattr(ad, "_ask_app_to_start", app_start)
    monkeypatch.setattr(ad, "_FIRST_WAIT_S", 0.3)
    monkeypatch.setattr(ad, "_ASK_EVERY_S", 0.2)
    monkeypatch.setattr(ad, "_HOLD_CALL_S", 0.2)
    monkeypatch.setattr(ad.os, "_exit", lambda code: pytest.fail("adapter gave up"))

    in_r, in_w = os.pipe()
    out_r, out_w = os.pipe()
    stdin, stdout = os.fdopen(in_r, "rb", buffering=0), os.fdopen(out_w, "wb", buffering=0)
    monkeypatch.setattr(ad.sys, "stdin", SimpleNamespace(buffer=stdin))
    monkeypatch.setattr(ad.sys, "stdout", SimpleNamespace(buffer=stdout))
    writer = os.fdopen(in_w, "wb", buffering=0)
    reader = os.fdopen(out_r, "rb", buffering=0)
    replies: list[dict] = []

    def _read_replies() -> None:
        buf = b""
        while chunk := reader.read(65536):
            buf += chunk
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                replies.append(json.loads(line))

    replying = threading.Thread(target=_read_replies, daemon=True)
    replying.start()
    relay = threading.Thread(target=ad.run, args=(["--port", "4200"],), daemon=True)
    relay.start()
    try:
        writer.write(json.dumps({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}).encode() + b"\n")
        deadline = time.time() + 8
        while len(replies) < 1 and time.time() < deadline:
            time.sleep(0.02)
        first.kill()
        writer.write(json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}).encode() + b"\n")
        deadline = time.time() + 40  # a try at a dead port takes Windows about 2 s
        while len(replies) < 2 and time.time() < deadline:
            time.sleep(0.02)
        assert {r["id"]: r for r in replies}[2]["result"] == {"from": "second"}
    finally:
        writer.close()
        relay.join(timeout=5)
        stdin.close()
        stdout.close()  # the reader sees the end
        replying.join(timeout=5)
        reader.close()
        for daemon in replacements:
            daemon.kill()
    assert len(asks) == 3 and len(replacements) == 1  # joined as soon as the app started one


def test_an_adapter_asks_the_app_on_the_port_it_moved_to(monkeypatch, tmp_path) -> None:
    """A restarted app may sit on another port pair: the port file names it."""
    from frontend import shared_mcp_adapter as ad

    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))  # Linux app data reads XDG
    monkeypatch.delenv("UEFN_DUCKY_PANEL_PORT", raising=False)
    monkeypatch.setattr(ad, "_PANEL_PORT", 4199)
    assert ad._panel_port() == 4199  # no port file: the port it started with
    (tmp_path / "UEFN-Ducky").mkdir()
    (tmp_path / "UEFN-Ducky" / "panel_port.json").write_text(json.dumps({"port": 4300}), encoding="utf-8")
    assert ad._panel_port() == 4299
    monkeypatch.setenv("UEFN_DUCKY_PANEL_PORT", "4568")  # a pinned test or sandbox port wins
    assert ad._panel_port() == 4199


@pytest.mark.skipif(os.name != "nt", reason="Windows process tree")
def test_stopping_an_agent_leaves_the_shared_daemon_running(monkeypatch, tmp_path) -> None:
    import subprocess
    import sys

    import psutil

    from backend.agent.coding_agents import proc_exec

    marker = tmp_path / "daemon.pid"
    code = (
        "import subprocess, sys, time\n"
        "p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])\n"
        f"open({str(marker)!r}, 'w').write(str(p.pid))\n"
        "time.sleep(60)\n"
    )
    agent = subprocess.Popen([sys.executable, "-c", code])
    deadline = time.time() + 10
    while not (marker.exists() and marker.read_text()) and time.time() < deadline:
        time.sleep(0.05)
    daemon_pid = int(marker.read_text())
    monkeypatch.setattr(proc_exec, "_shared_daemon_pid", lambda: daemon_pid)
    try:
        proc_exec._kill_windows_tree(agent.pid)
        agent.wait(timeout=5)
        assert psutil.Process(daemon_pid).is_running()
    finally:
        subprocess.run(["taskkill", "/PID", str(daemon_pid), "/F"], capture_output=True)


# --- tool_stuck names the real wait (Oct 24 2026: every stack ended in windows_events _poll)


def _sync_sleeps_in_a_worker() -> None:
    time.sleep(0.8)


async def _async_sleeps() -> None:
    import asyncio

    await asyncio.sleep(0.8)


class _StuckMcp:
    _ducky_skip_plugin_wait = True
    SYNC = {"sync_sleeper", "forwarded", "ducky_terminal_run"}

    def __init__(self) -> None:
        names = self.SYNC | {"async_sleeper", "ducky_call_tool"}
        self._tool_manager = SimpleNamespace(_tools={
            n: SimpleNamespace(name=n, is_async=n not in self.SYNC, inputSchema={}) for n in names
        })

    async def list_tools(self):
        return list(self._tool_manager._tools.values())

    async def call_tool(self, name, arguments):
        import asyncio

        from backend.panel import rpc

        if name == "sync_sleeper":
            # Like ProtectedFastMCP.call_tool: the sync tool's coroutine awaits a worker thread.
            await asyncio.to_thread(_sync_sleeps_in_a_worker)
        elif name in ("async_sleeper", "ducky_call_tool"):
            await _async_sleeps()
        else:
            rpc.panel_rpc("ask_user", {"questions": []}, timeout=10)
        return [{"type": "text", "text": f"{name} done"}]


@pytest.fixture
def stuck_events(monkeypatch):
    from backend.panel import rpc
    from backend.store.repos import events

    from backend.bridge import stuck_watch

    monkeypatch.setattr(stuck_watch, "STUCK_REPORT_S", 0.2)
    monkeypatch.setattr(shared_mcp, "_calling_mode", lambda ident: "agent")

    def fake_http(method, url, body, timeout):
        if method == "POST":
            return {"pending": True, "request_id": "req-7"}
        time.sleep(0.8)
        return {"result": {"ok": True}}

    monkeypatch.setattr(rpc, "_http", fake_http)

    def run(name: str, arguments: dict | None = None) -> dict:
        import asyncio

        ident = shared_mcp.identity_from_payload({"run_id": "r", "conv_id": "450a3ccd-chat", "coding_agent": "claude_code"})
        result = asyncio.run(shared_mcp._call_tool(_StuckMcp(), name, arguments or {}, ident))
        assert result["content"][0]["text"] == f"{name} done"
        row = events.newest("tool_stuck", limit=1)[0]
        assert row["source"] == (arguments or {}).get("name", name)
        payload = row["payload"]
        assert payload["conv_id"] == "450a3ccd-chat" and payload["coding_agent"] == "claude_code"
        assert payload["seconds"] == pytest.approx(0.2)
        assert "_poll" not in payload["stack"], payload["stack"]
        return {**payload, "message": row["message"]}

    return run


def test_stuck_sync_tool_names_its_worker_thread(stuck_events) -> None:
    payload = stuck_events("sync_sleeper")
    assert "_sync_sleeps_in_a_worker" in payload["stack"]
    assert "call_tool" in payload["stack"]
    assert "waiting_on" not in payload


def test_stuck_async_tool_names_its_await(stuck_events) -> None:
    payload = stuck_events("async_sleeper")
    assert "_async_sleeps" in payload["stack"]


def test_stuck_forwarded_tool_names_the_panel_rpc(stuck_events) -> None:
    payload = stuck_events("forwarded")
    assert payload["waiting_on"] == {"panel_rpc": "ask_user", "request_id": "req-7"}
    assert "panel_rpc ask_user" in payload["message"]


@pytest.fixture
def stuck_tracked(monkeypatch):
    from frontend import usage_stats

    seen: list[str] = []
    monkeypatch.setattr(usage_stats, "stuck", lambda agent, seconds, tool="", where="": seen.append(tool))
    return seen


def _watch_epic(monkeypatch, seconds: float, waits: dict) -> list:
    import asyncio

    from backend.bridge import call_limits, stuck_watch
    from frontend import usage_stats

    monkeypatch.setattr(stuck_watch, "STUCK_REPORT_S", 0.1)
    monkeypatch.setattr(stuck_watch, "EPIC_GRACE_S", 0.2)
    monkeypatch.setattr(call_limits, "epic_call_limit", lambda heavy: 0.2)
    seen: list = []
    monkeypatch.setattr(usage_stats, "stuck", lambda agent, s, tool="", where="": seen.append((tool, where)))

    async def run():
        async def answer():
            await asyncio.sleep(seconds)
            return "ok"

        ident = SimpleNamespace(coding_agent="claude_code", conv_id="c")
        return await stuck_watch._watched(asyncio.ensure_future(answer()), "unreal__call_tool", {}, ident, waits, {})

    assert asyncio.run(run()) == "ok"
    return seen


def test_stuck_epic_call_answered_at_its_deadline_is_not_counted(monkeypatch) -> None:
    assert _watch_epic(monkeypatch, 0.3, {}) == []  # past the old 0.1 s check, inside deadline + grace


def test_stuck_epic_call_names_where_it_waits(monkeypatch) -> None:
    assert _watch_epic(monkeypatch, 0.6, {}) == [("unreal__call_tool", "lease")]
    assert _watch_epic(monkeypatch, 0.6, {"where": "sequence"}) == [("unreal__call_tool", "sequence")]


def test_stuck_call_tool_names_the_inner_tool(stuck_events, stuck_tracked) -> None:
    payload = stuck_events("ducky_call_tool", {"name": "roblox_call", "arguments": {}})
    assert payload["tool"] == "roblox_call" and payload["message"].startswith("roblox_call ")
    assert stuck_tracked == ["roblox_call"]


def test_stuck_call_tool_running_a_question_waits_by_design(stuck_events, stuck_tracked) -> None:
    payload = stuck_events("ducky_call_tool", {"name": "ducky_ask_user", "arguments": {}})
    assert payload["tool"] == "ducky_ask_user"
    assert stuck_tracked == []


def test_stuck_report_skips_an_idle_plugin_pool_loop(stuck_events) -> None:
    import asyncio

    loop = asyncio.new_event_loop()
    pool = threading.Thread(target=loop.run_forever, name="mcp-plugin-pool", daemon=True)
    pool.start()
    try:
        payload = stuck_events("async_sleeper")
    finally:
        loop.call_soon_threadsafe(loop.stop)
        pool.join(5)
        loop.close()
    assert "mcp-plugin-pool" not in payload["stack"]
    assert "_async_sleeps" in payload["stack"]


def test_stuck_terminal_run_says_it_waits_for_the_approval_card(stuck_events) -> None:
    payload = stuck_events("ducky_terminal_run")
    assert payload["phase"] == "approval card"
    assert payload["message"] == "ducky_terminal_run: waiting_on approval card (conv 450a3ccd, 0 s)"


def _bye(sock) -> None:
    shared_mcp.write_frame(sock, {"op": "bye"})
    shared_mcp.read_frame(sock)
    shared_mcp.close_handle(sock)


def _wait_clients(n: int) -> None:
    deadline = time.monotonic() + 5
    while shared_mcp._clients != n and time.monotonic() < deadline:
        time.sleep(0.02)
    assert shared_mcp._clients == n


def test_an_idle_daemon_exits_after_three_minutes_and_removes_its_state(monkeypatch, tmp_path) -> None:
    """Nov 5 2026: with 15 minutes, a 0-client daemon sat at 0.7-0.9 GB between turns."""
    assert shared_mcp._IDLE_EXIT_S == 180.0
    thread = serve(FakeMcp(), monkeypatch, tmp_path)
    state = tmp_path / "shared_mcp.json"
    try:
        assert state.exists()
        sock = _hello("run-1")
        _rpc(sock, "tools/list")
        _bye(sock)
        _wait_clients(0)
        with shared_mcp._clients_lock:
            gen = shared_mcp._idle_gen
            shared_mcp._last_traffic = time.monotonic() - 181.0  # three minutes pass
        shared_mcp._idle_expired(gen)
        thread.join(timeout=5)
        assert not thread.is_alive()
        assert not state.exists()
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)
        shared_mcp.reset_for_tests()


def test_a_client_during_the_countdown_cancels_it(monkeypatch, tmp_path) -> None:
    thread = serve(FakeMcp(), monkeypatch, tmp_path)
    try:
        first = _hello("run-1")
        _rpc(first, "tools/list")
        _bye(first)
        _wait_clients(0)
        assert shared_mcp._idle_timer is not None  # the countdown runs
        second = _hello("run-2")
        _wait_clients(1)
        assert shared_mcp._idle_timer is None  # the new client cancelled it
        with shared_mcp._clients_lock:
            gen = shared_mcp._idle_gen
            shared_mcp._last_traffic = time.monotonic() - 181.0
        shared_mcp._idle_expired(gen)  # a timer that fired anyway does not stop it
        assert shared_mcp.serving() and thread.is_alive()
        assert [t["name"] for t in _rpc(second, "tools/list")["tools"]] == ["ping", "workspace_write_file"]
        _bye(second)
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)
        shared_mcp.reset_for_tests()


def test_memory_report_op_answers_and_is_not_traffic(monkeypatch, tmp_path) -> None:
    from frontend import memory_report

    asked: list[dict] = []
    monkeypatch.setattr(memory_report, "report",
                        lambda **kw: asked.append(kw) or {"process": {"private_mb": 80.0}})
    thread = serve(FakeMcp(), monkeypatch, tmp_path)
    try:
        sock = _hello("probe")
        before = shared_mcp._last_traffic
        shared_mcp.write_frame(sock, {"op": "memory_report", "top": 5, "walk_budget_s": 2})
        reply = shared_mcp.read_frame(sock)
        assert reply == {"op": "memory_report", "report": {"process": {"private_mb": 80.0}}}
        assert asked == [{"collect": True, "top": 5, "walk_budget_s": 2.0}]
        assert shared_mcp._last_traffic == before  # never keeps an idle daemon up
        _bye(sock)
    finally:
        shared_mcp.request_stop()
        thread.join(timeout=6)
        shared_mcp.reset_for_tests()


def test_host_agents_only_ever_start_their_hosts_daemon(monkeypatch, tmp_path) -> None:
    """The app's unslotted daemon idled at 0 clients and 722 MB while every agent ran in a host."""
    import subprocess

    from frontend import shared_mcp_adapter as ad

    monkeypatch.delenv("UEFN_DUCKY_SHARED_MCP", raising=False)
    monkeypatch.setenv(shared_mcp.SLOT_ENV, "3")
    monkeypatch.setattr("frontend.settings.default_app_data_dir", lambda: tmp_path)
    monkeypatch.setattr(shared_mcp, "_spawned_at", 0.0)
    monkeypatch.setattr(shared_mcp, "_daemon_answers", lambda: False)
    started: list[dict] = []
    from backend.store import db

    db.connect()  # ducky.db's schema comes from a Ducky-Backend process: made before Popen is faked
    monkeypatch.setattr(subprocess, "Popen", lambda cmd, **kw: started.append(kw["env"]))
    monkeypatch.setattr(ad, "_ask_app_to_start", lambda: pytest.fail("asked the app"))
    monkeypatch.setattr(ad.subprocess, "Popen", lambda cmd, **kw: started.append(kw["env"]))

    assert shared_mcp.start_daemon_from_app()["started"] is True  # the host's readiness gate
    ad._spawn_daemon(["--port", "4200"])  # its agent's adapter: the host serves, it starts nothing
    assert [env[shared_mcp.SLOT_ENV] for env in started] == ["3"]
    assert shared_mcp.state_path().name == "shared_mcp-h3.json"
    assert not (tmp_path / "shared_mcp.json").exists()


def test_tool_servers_load_numpy_with_one_blas_thread(monkeypatch) -> None:
    """Nov 5 2026: OpenBLAS committed 32 MB per CPU thread on numpy's import, 480 MB of the
    daemon's 573 MB private memory on a 16-thread PC (86 MB with one thread)."""
    from frontend import launcher

    monkeypatch.delenv("OPENBLAS_NUM_THREADS", raising=False)
    launcher.limit_blas_threads()
    assert os.environ["OPENBLAS_NUM_THREADS"] == "1"
    monkeypatch.setenv("OPENBLAS_NUM_THREADS", "4")
    launcher.limit_blas_threads()
    assert os.environ["OPENBLAS_NUM_THREADS"] == "4"  # the person's own setting wins


def test_a_failed_call_says_whether_it_exited_was_refused_or_broke(monkeypatch) -> None:
    """anj7w3p9d2f6y / ant6p2k9w3x7d: a test's exit 1 and a plan rule's refusal counted as crashes."""
    from frontend import usage_stats

    rows: list[dict] = []
    monkeypatch.setattr(usage_stats, "enabled", lambda: True)
    monkeypatch.setattr(usage_stats, "track", lambda name, **props: rows.append(props) if name == "tool.call" else None)

    def call(tool: str, text: str) -> None:
        result = {"content": [{"type": "text", "text": text}], "isError": True}
        shared_mcp._usage_tool_done(tool, False, time.monotonic(), None, {}, result)

    call("ducky_terminal_run", "Command failed (exit code 1). Output: 3 failed")
    call("ducky_plan_update_node", "That step belongs to Seat 2: only its owner ticks it")
    call("spawn_actor", "Traceback (most recent call last)")
    assert [(r["tool"], r["why"]) for r in rows] == [
        ("ducky_terminal_run", "exit_code"), ("ducky_plan_update_node", "refused"), ("spawn_actor", "error")]


def test_a_sync_tool_called_through_ducky_call_tool_leaves_the_loop_to_other_agents(monkeypatch) -> None:
    """Nov 18 2026: one chat's road_network_pipeline (45-78 s, called through ducky_call_tool)
    ran on the server's one loop. Two file edits of another chat waited 54 s for it, and that
    chat's next turn started only when the call returned."""
    import asyncio
    import contextvars
    import threading
    import time
    from types import SimpleNamespace

    from backend.agent import tool_lanes
    from backend.uefn_plugins.plugin_host import tool_registry

    who: contextvars.ContextVar[str] = contextvars.ContextVar("who", default="")
    seen: list[tuple[str, str, str]] = []

    class Mcp:
        _tool_manager = SimpleNamespace(_tools={
            name: SimpleNamespace(is_async=False) for name in ("city_a", "city_b", "other_c", "core_d")})

        async def call_tool(self, name: str, args: dict):
            seen.append((name, who.get(), threading.current_thread().name))
            time.sleep(0.5)  # FastMCP calls a sync tool's function right here, start to finish
            return name

    owners = {"city_a": "city", "city_b": "city", "other_c": "other"}
    monkeypatch.setattr(tool_registry, "plugin_for_tool", lambda name: owners.get(name, "ducky"))
    monkeypatch.setattr(shared_mcp, "_shared_serving", True)
    mcp = Mcp()

    async def four_calls() -> tuple[list[str], float, list[float]]:
        loop = asyncio.get_running_loop()
        who.set("chat-1")
        gaps: list[float] = []
        over = asyncio.Event()

        async def another_agent() -> None:  # anything else that needs this loop
            last = loop.time()
            while not over.is_set():
                await asyncio.sleep(0.02)
                gaps.append(loop.time() - last)
                last = loop.time()

        beat = asyncio.ensure_future(another_agent())
        began = loop.time()
        results = await asyncio.gather(*(tool_lanes.call_registered_tool(mcp, name, {}) for name in owners.keys() | {"core_d"}))
        took = loop.time() - began
        over.set()
        await beat
        return sorted(results), took, [g for g in gaps if g >= 0.35]

    results, took, stalls = asyncio.run(four_calls())
    assert results == ["city_a", "city_b", "core_d", "other_c"]
    # The loop kept running; it stood still 0.5 s per call before. One stall is a preempted runner
    # (an Intel Mac read 0.92 s); no call ran on the loop's thread is the exact check below.
    assert len(stalls) <= 1, stalls
    # One plugin's calls still run one after another (1.0 s for the two); the rest run beside them.
    assert 0.9 <= took < 1.8, took
    thread_of = {name: thread for name, _who, thread in seen}
    assert thread_of["city_a"] == thread_of["city_b"] != thread_of["other_c"]
    assert len(set(thread_of.values())) == 3
    assert threading.current_thread().name not in thread_of.values()
    assert {agent for _name, agent, _thread in seen} == {"chat-1"}  # each call still runs as its agent

    # A process that serves one agent keeps calling the tool where it always did.
    monkeypatch.setattr(shared_mcp, "_shared_serving", False)
    seen.clear()
    assert asyncio.run(tool_lanes.call_registered_tool(mcp, "city_a", {})) == "city_a"
    assert seen[0][2] == threading.current_thread().name


def _listed_bytes(mcp) -> bytes:
    body = shared_mcp._handle_mcp(mcp, {"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}},
                                  shared_mcp.identity_from_payload({}), 1)
    return json.dumps(body, ensure_ascii=False, separators=(",", ":")).encode()


def test_the_cached_list_is_byte_identical(monkeypatch) -> None:
    from backend.workspace import ai_ignore

    monkeypatch.setattr(ai_ignore, "current_policy", lambda: SimpleNamespace(strict=False))
    mcp = FakeMcp()
    shared_mcp.reset_for_tests()
    _listed_bytes(mcp)  # its first imports may move the revision once
    first = _listed_bytes(mcp)  # built
    built = []
    with monkeypatch.context() as m:  # not undo(): that also drops the fixture's UEFN route
        m.setattr(shared_mcp, "_tool_row", lambda t: built.append(t) or {})
        assert _listed_bytes(mcp) == first and built == []  # served from the cache, same bytes
    shared_mcp.reset_for_tests()
    assert _listed_bytes(mcp) == first  # and a fresh build matches it
    # A policy change moves no revision, yet the list follows it.
    monkeypatch.setattr(ai_ignore, "current_policy", lambda: SimpleNamespace(strict=True))
    strict = [t["name"] for t in json.loads(_listed_bytes(mcp))["tools"]]
    assert strict == [n for n in ("ping", "workspace_write_file") if n in ai_ignore.SAFE_TOOLS] != ["ping", "workspace_write_file"]


def test_a_new_revision_rebuilds_the_list(monkeypatch) -> None:
    from backend.workspace import ai_ignore

    monkeypatch.setattr(ai_ignore, "current_policy", lambda: SimpleNamespace(strict=False))
    mcp = FakeMcp()
    shared_mcp.reset_for_tests()
    before = json.loads(_listed_bytes(mcp))
    # Edited in place (bridge_proxy's descriptions): no new object, only the revision moves.
    mcp._tool_manager._tools["ping"].inputSchema["properties"]["x"] = {"type": "string"}
    assert json.loads(_listed_bytes(mcp)) == before  # same revision: still the cached list
    shared_mcp.bump_catalog_revision()
    after = json.loads(_listed_bytes(mcp))
    assert after["tools"][0]["inputSchema"]["properties"] == {"x": {"type": "string"}}
    assert after["_meta"]["revision"] != before["_meta"]["revision"]
    for _ in range(10):
        shared_mcp.bump_catalog_revision()
        _listed_bytes(mcp)
    assert len(shared_mcp._listed_cache) <= shared_mcp._LISTED_MAX


def test_two_writers_of_the_state_file_never_collide(monkeypatch, tmp_path) -> None:
    monkeypatch.setattr(shared_mcp, "state_path", lambda: tmp_path / "shared_mcp-h0.json")
    errors: list[BaseException] = []
    bad_reads: list[str] = []
    done = threading.Event()

    def write(n: int) -> None:
        try:
            for i in range(50):
                shared_mcp._write_state(f"t{n}-{i}", {"k": "v"}, host="127.0.0.1", port=40000 + n)
        except BaseException as exc:  # noqa: BLE001 — the test reports it
            errors.append(exc)

    from frontend.atomic_json import read_text_shared

    def read() -> None:
        # Reads the way read_state does: a reader holding the file open must never
        # make a writer's replace fail (it did with a plain open() on Windows).
        while not done.is_set():
            try:
                text = read_text_shared(tmp_path / "shared_mcp-h0.json")
            except FileNotFoundError:
                continue  # the first write has not landed yet
            try:
                json.loads(text)
            except ValueError:
                bad_reads.append(text)

    reader = threading.Thread(target=read, daemon=True)
    reader.start()
    writers = [threading.Thread(target=write, args=(n,)) for n in range(8)]
    for w in writers:
        w.start()
    for w in writers:
        w.join(60)
    done.set()
    reader.join(5)
    assert errors == [] and bad_reads == []
    assert shared_mcp.read_state()["host"] == "127.0.0.1"
    assert not list(tmp_path.glob("*.tmp"))  # no temp left behind


def test_a_write_lands_while_a_reader_holds_the_state_file_open(monkeypatch, tmp_path) -> None:
    """Windows CI: os.replace over a file a reader held open (even with FILE_SHARE_DELETE)
    failed with PermissionError after all its retries."""
    path = tmp_path / "shared_mcp-h0.json"
    monkeypatch.setattr(shared_mcp, "state_path", lambda: path)
    shared_mcp._write_state("first", {"k": "v"}, host="127.0.0.1", port=1)
    if os.name == "nt":
        import _winapi

        held = _winapi.CreateFile(str(path), _winapi.GENERIC_READ, 0x7, 0, _winapi.OPEN_EXISTING, 0, 0)
        release = lambda: _winapi.CloseHandle(held)  # noqa: E731
    else:
        held = open(path, "rb")  # noqa: SIM115
        release = held.close
    try:
        began = time.monotonic()
        shared_mcp._write_state("second", {"k": "v"}, host="127.0.0.1", port=2)
        assert time.monotonic() - began < 1.0  # no retry loop waiting on the reader
    finally:
        release()
    assert shared_mcp.read_state()["token"] == "second"
    assert not list(tmp_path.glob("*.tmp"))

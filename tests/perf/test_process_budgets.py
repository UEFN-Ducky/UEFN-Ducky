"""Memory budgets per Ducky helper process: a release fails when one grows.

Each helper role starts from source in a fresh subprocess (isolated AppData, test ports),
is brought to ready, idles, and is measured as private bytes (``PrivateUsage``), the same
number Task Manager's "Commit size" shows. A 100-call soak then checks nothing piles up per call.
"""

from __future__ import annotations

import ctypes
import os
import subprocess
import sys
import threading
import time
from ctypes import wintypes
from pathlib import Path
from typing import Any

import pytest

pytestmark = [
    pytest.mark.slow,
    pytest.mark.skipif(sys.platform != "win32", reason="private bytes are read with the Win32 API"),
]

MB = 1024 * 1024
# Budgets (private bytes). Measured from source, no plugins installed: agent host 27 MB at
# ready (idle, no turn run yet; Dec 10 2026). The old shared daemon process is gone
# (bf593e2d): agents' tools run on an agent host thread and ``Ducky-Backend mcp`` only
# relays to it.
AGENT_HOST_BUDGET_MB = 60
SOAK_GROWTH_MB = 50
SOAK_CALLS = 100
IDLE_S = 20.0
READY_TIMEOUT_S = 120.0

_DUCKY_APP = Path(__file__).resolve().parents[2] / "ducky_app"
# The interpreter itself. A venv's ``python.exe`` on Windows is a 1 MB launcher that runs the
# real one as its child, so the process a test started would read as 1 MB whatever it loads.
# Tests start the real one and ``_child_env`` hands it the venv, as the launcher does (and
# multiprocessing's spawn).
# Elsewhere a venv's python is a link to the real one, and it alone knows the venv's packages.
PYTHON = (getattr(sys, "_base_executable", None) if sys.platform == "win32" else None) or sys.executable


class _Counters(ctypes.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD),
        ("PageFaultCount", wintypes.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
        ("PrivateUsage", ctypes.c_size_t),
    ]


def private_mb(pid: int) -> float:
    """PrivateUsage of a process, in MB."""
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    psapi = ctypes.WinDLL("psapi", use_last_error=True)
    kernel32.OpenProcess.restype = wintypes.HANDLE
    handle = kernel32.OpenProcess(0x0400 | 0x0010, False, pid)  # QUERY_INFORMATION | VM_READ
    if not handle:
        raise OSError(ctypes.get_last_error(), f"OpenProcess({pid}) failed")
    try:
        counters = _Counters()
        counters.cb = ctypes.sizeof(counters)
        if not psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb):
            raise OSError(ctypes.get_last_error(), "GetProcessMemoryInfo failed")
        return counters.PrivateUsage / MB
    finally:
        kernel32.CloseHandle(handle)


def _child_env(**extra: str) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("DUCKY_")}
    for key in ("OPENBLAS_NUM_THREADS", "UEFN_DUCKY_SHARED_MCP_SLOT", "UEFN_DUCKY_PROCESS_ROLE", "UEFN_DUCKY_MCP_BRIDGE", "PYTEST_CURRENT_TEST"):
        env.pop(key, None)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    if PYTHON != sys.executable:
        env["__PYVENV_LAUNCHER__"] = sys.executable
    env.update(extra)
    return env


def _spawn(args: list[str], env: dict[str, str], log: Path) -> subprocess.Popen[bytes]:
    out = open(log, "wb")  # noqa: SIM115 — closed when the test ends the process
    proc = subprocess.Popen(
        [PYTHON, "-m", "frontend", *args],
        cwd=str(_DUCKY_APP),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=out,
        stderr=subprocess.STDOUT,
        creationflags=subprocess.CREATE_NO_WINDOW,
    )
    proc._budget_log = out  # type: ignore[attr-defined]
    return proc


def _stop(proc: subprocess.Popen[bytes]) -> None:
    if proc.poll() is None:
        proc.kill()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pass
    log = getattr(proc, "_budget_log", None)
    if log is not None:
        log.close()


def _tail(path: Path) -> str:
    try:
        return path.read_text(encoding="utf-8", errors="replace")[-2000:]
    except OSError:
        return ""


def _report(role: str, value: float, budget: float) -> None:
    print(f"{role}: {value:.0f} MB private (budget {budget:.0f} MB)")


# What a process may hold at the end of its perf run (private MB). The Dec 10 2026 session
# reached backend 517 and plugin host 742 with nothing failing; readings on that day's fixes:
# - backend (test_backend_memory): 37 after 200 loads of a 5 MB chat, 69 at its peak
# - plugin host (test_host_soak): stub chat 68, long chat 133, file edits 149, tool calls 72
# - a fresh plugin host (test_host_imports), no plugins installed: 67
BACKEND_BUDGET_MB = 150
PLUGIN_HOST_BUDGET_MB = 200
FRESH_HOST_BUDGET_MB = 100
# A big project (test_big_project): 12 agents side by side, 300 steps each, twice in the same
# processes. The budgets above were green on Dec 25 2026 while the person's host held 1,640 MB and
# the backend 1,030. `round`: what a process holds after round two above what it held after round
# one. A leak grows with every round; memory blocks that Python keeps broken up do not (Dec 27 2026:
# 99 of the 177 MB a host kept were such free blocks, and nothing in it held more than 6). So the
# host's end above its start, `growth`, may be far larger than its second round.
BIG_PROJECT_LIMITS = {
    "host_mb": 600, "host_round_mb": 50, "host_growth_mb": 250, "backend_mb": 400, "backend_round_mb": 30,
    "disk_mb_s": 2, "wait_ms": 100,
}


def within_budget(role: str, value: float, budget: float) -> None:
    """Print the reading, then fail when it is over *budget* (or too small to be the process)."""
    _report(role, value, budget)
    assert value >= 5, f"{role}: {value:.1f} MB is a launcher's size, not the process that was meant"
    assert value <= budget, f"{role}: {value:.0f} MB private, budget {budget:.0f} MB"


# ── agent host (it also serves its agents' Ducky tools: frontend/agent_host/tool_server.py) ──


def _start_agent_host(tmp_path: Path) -> tuple[subprocess.Popen[bytes], Any]:
    from frontend.agent_host import protocol
    from frontend.agent_host.supervisor import APP_OPS, KEY_ENV

    key = os.urandom(32)
    tag = f"budget-{os.urandom(3).hex()}"
    listener = protocol.listen(tag, key)
    env = _child_env(**{KEY_ENV: key.hex(), "UEFN_DUCKY_SHARED_MCP_SLOT": "97"})
    proc = _spawn(["agent-host", "--slot", "97", "--pipe", protocol.pipe_name(tag)], env, tmp_path / "host.log")
    box: dict[str, Any] = {}

    def _accept() -> None:
        try:
            box["conn"] = listener.accept()
        except Exception as exc:  # noqa: BLE001 — reported below
            box["error"] = exc

    t = threading.Thread(target=_accept, daemon=True)
    t.start()
    t.join(READY_TIMEOUT_S)
    listener.close()
    if "conn" not in box:
        _stop(proc)
        pytest.fail(f"agent host never connected ({box.get('error')}):\n{_tail(tmp_path / 'host.log')}")
    channel = protocol.Channel(
        box["conn"], send_ops=APP_OPS, recv_ops=protocol.HOST_OPS, on_frame=lambda _f: None,
        on_closed=lambda _r: None, dead_after_s=protocol.DEAD_AFTER_S, alive=lambda: proc.poll() is None,
    ).start()
    return proc, channel


def test_agent_host_idle_budget(tmp_path: Path) -> None:
    proc, channel = _start_agent_host(tmp_path)
    try:
        time.sleep(IDLE_S)
        assert proc.poll() is None, _tail(tmp_path / "host.log")
        ready = private_mb(proc.pid)
        within_budget("agent host at ready", ready, AGENT_HOST_BUDGET_MB)

        for i in range(SOAK_CALLS):  # fake calls: cancels for chats this host never ran
            channel.send("cancel", conv_id=f"budget-probe-{i}", run_id=f"budget-run-{i}")
        time.sleep(3.0)
        assert proc.poll() is None, _tail(tmp_path / "host.log")
        after = private_mb(proc.pid)
        _report(f"agent host after {SOAK_CALLS} calls", after, ready + SOAK_GROWTH_MB)
        assert after <= ready + SOAK_GROWTH_MB, f"agent host grew {after - ready:.0f} MB over {SOAK_CALLS} calls"
    finally:
        try:
            channel.send("shutdown")
            time.sleep(0.5)
            channel.close("test done")
        except Exception:  # noqa: BLE001
            pass
        _stop(proc)


# ── app window imports (no UI) ───────────────────────────────────────────────────────────

APP_IMPORT_BUDGET_MB = 120  # 71 MB on Dec 10 2026
_APP_IMPORTS = (
    "frontend.launcher",  # the frozen EXE's entry: caps BLAS threads at import
    "frontend.settings",
    "backend.server",
    "backend.tools",
    "backend.search.query",
    "backend.search.embedder",
    "numpy",
    "frontend.ui_web.panel_api",
)
_APP_SCRIPT = r"""
import importlib, json, os, sys, time
failed = {}
for name in sys.argv[1:]:
    try:
        importlib.import_module(name)
    except Exception as exc:
        failed[name] = f"{type(exc).__name__}: {exc}"
time.sleep(3)
print(json.dumps({"blas": os.environ.get("OPENBLAS_NUM_THREADS"), "numpy": "numpy" in sys.modules, "failed": failed}), flush=True)
time.sleep(600)
"""


def test_app_imports_stay_under_budget_with_blas_capped(tmp_path: Path) -> None:
    import json

    log = tmp_path / "app.log"
    out = open(log, "wb")  # noqa: SIM115
    proc = subprocess.Popen(
        [PYTHON, "-c", _APP_SCRIPT, *_APP_IMPORTS],
        cwd=str(_DUCKY_APP), env=_child_env(), stdin=subprocess.DEVNULL, stdout=out,
        stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
    )
    try:
        deadline = time.monotonic() + READY_TIMEOUT_S
        report: dict[str, Any] | None = None
        while time.monotonic() < deadline and report is None:
            if proc.poll() is not None:
                pytest.fail(f"app import probe exited ({proc.returncode}):\n{_tail(log)}")
            for line in _tail(log).splitlines():
                if line.startswith("{") and '"blas"' in line:
                    report = json.loads(line)
            time.sleep(0.2)
        assert report is not None, _tail(log)
        assert report["blas"] == "1" and report["numpy"], report
        used = private_mb(proc.pid)
        within_budget(f"app imports (failed: {sorted(report['failed'])})", used, APP_IMPORT_BUDGET_MB)
    finally:
        proc.kill()
        proc.wait(timeout=10)
        out.close()


def test_private_mb_reads_this_process() -> None:
    assert 1 < private_mb(os.getpid()) < 64 * 1024


# ── plugin host: tool calls through its embedded tool server leave nothing behind ────────

PLUGIN_HOST_CALLS = 300
THREAD_GROWTH = 10
SOCKET_GROWTH = 5
_TARGET = Path(__file__).resolve().parents[2] / "native_launcher" / "target"


def backend_exe() -> Path | None:
    """Ducky-Backend as CI builds it (``DUCKY_BACKEND_EXE``) or a local build."""
    given = os.environ.get("DUCKY_BACKEND_EXE")
    found = [Path(given)] if given else []
    name = "Ducky-Backend.exe" if sys.platform == "win32" else "Ducky-Backend"
    found += [_TARGET / profile / name for profile in ("backend", "release", "debug")]
    return next((exe for exe in found if exe.is_file()), None)


def _closed_port() -> str:
    import socket

    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return str(sock.getsockname()[1])


# Switches every nested MCP server off in the test's own ducky.db (Store → MCPs, the person's
# own toggle), then prints what is still on. Epic's row is on by default and points at
# 127.0.0.1:8000: with UEFN open the host would connect to the person's editor.
_NO_NESTED_SERVERS = r"""
from backend.mcp_plugins.store import get_enabled_plugin_ids, set_mcp_server_enabled
for sid in get_enabled_plugin_ids():
    set_mcp_server_enabled(sid, False)
print("enabled:", ",".join(get_enabled_plugin_ids()))
"""


def _isolated(tmp_path: Path, exe: Path, **extra: str) -> dict[str, str]:
    """A child env on *tmp_path*'s AppData that reaches nothing of the person's: closed app and
    listener ports, and no nested MCP server (so no Epic MCP of an open editor)."""
    closed = _closed_port()
    env = _child_env(
        LOCALAPPDATA=str(tmp_path), DUCKY_TESTS_ISOLATED_APPDATA="1", DUCKY_BACKEND_EXE=str(exe),
        DUCKY_WORKFLOW_SCHEDULER="off", DUCKY_TEAM_NOTICES="off", UEFN_DUCKY_DOCUMENTS_DIR=str(tmp_path / "Documents"),
        UEFN_DUCKY_PORT=closed, UEFN_DUCKY_LISTENER_PORT=closed, **extra,
    )
    off = subprocess.run(
        [PYTHON, "-c", _NO_NESTED_SERVERS], cwd=str(_DUCKY_APP), env=env, capture_output=True, text=True,
        encoding="utf-8", errors="replace", timeout=READY_TIMEOUT_S, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    lines = off.stdout.strip().splitlines()
    assert off.returncode == 0 and lines and lines[-1] == "enabled:", (
        f"nested MCP servers still on in the test's ducky.db:\n{off.stdout[-2000:]}\n{off.stderr[-2000:]}"
    )
    return env


def _stand_in_listener() -> Any:
    """A local HTTP server that answers every listener call at once (started; ``.server_port``,
    ``.posts`` counts the POSTs it answered).

    With UEFN running the host's ``ping`` really connects to the listener port, and Windows
    refuses a closed port only after ~2 s of retries: 305 pings took past the 10-minute test
    timeout. With UEFN closed (a CI runner) the host refuses without a connect, so the test
    also sets ``UEFN_DUCKY_ALWAYS_PROBE_LISTENER``: each call then takes the same short path to
    this server either way, and never reaches the person's editor.
    """
    import json
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

    class _Answer(BaseHTTPRequestHandler):
        def _reply(self, payload: dict[str, Any]) -> None:
            body = json.dumps(payload).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self) -> None:  # noqa: N802 — http.server's name; the listener's health
            self._reply({"status": "ok", "busy": False, "queue_size": 0})

        def do_POST(self) -> None:  # noqa: N802
            self.rfile.read(int(self.headers.get("Content-Length") or 0))
            self.server.posts += 1  # type: ignore[attr-defined]
            self._reply({"success": True, "result": {"ok": True, "stand_in": True}})

        def log_message(self, *_args: Any) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), _Answer)
    server.daemon_threads = True
    server.posts = 0  # type: ignore[attr-defined]
    threading.Thread(target=server.serve_forever, daemon=True, name="stand-in-listener").start()
    return server


def test_plugin_host_tool_calls_leak_no_threads_or_sockets(tmp_path: Path) -> None:
    import json
    import socket
    import struct

    import psutil

    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: its `migrate` makes the host's ducky.db")
    env = _isolated(tmp_path, exe, UEFN_DUCKY_SHARED_MCP_SLOT="96")
    listener = _stand_in_listener()
    env["UEFN_DUCKY_PORT"] = env["UEFN_DUCKY_LISTENER_PORT"] = str(listener.server_port)
    # Connect whether or not a UEFN process runs: on a runner with none the host refused every
    # ping before it reached the stand-in (bridge/client.py, editor_presence.uefn_running).
    env["UEFN_DUCKY_ALWAYS_PROBE_LISTENER"] = "1"
    log = tmp_path / "plugin-host.log"
    out = open(log, "wb")  # noqa: SIM115
    proc = subprocess.Popen(
        [PYTHON, "-m", "backend.uefn_plugins.plugin_host.sidecar"], cwd=str(_DUCKY_APP), env=env,
        stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
    )
    sock: socket.socket | None = None

    def frame(payload: dict[str, Any]) -> None:
        raw = json.dumps(payload).encode()
        sock.sendall(struct.pack(">I", len(raw)) + raw)

    def read() -> dict[str, Any]:
        def exact(n: int) -> bytes:
            buf = b""
            while len(buf) < n:
                chunk = sock.recv(n - len(buf))
                if not chunk:
                    raise EOFError("the tool server closed the link")
                buf += chunk
            return buf

        (n,) = struct.unpack(">I", exact(4))
        return json.loads(exact(n))

    def call(i: int) -> None:
        frame({"op": "mcp", "id": i, "method": "tools/call", "params": {"name": "ping", "arguments": {}}})
        while True:
            reply = read()
            if reply.get("op") == "mcp" and reply.get("id") == i:
                return

    try:
        deadline = time.monotonic() + READY_TIMEOUT_S
        state = None
        while state is None and time.monotonic() < deadline:
            assert proc.poll() is None, _tail(log)
            for path in tmp_path.rglob("shared_mcp-h96.json"):
                try:
                    state = json.loads(path.read_text(encoding="utf-8"))
                except (OSError, ValueError):
                    pass
            time.sleep(0.25)
        assert state, f"the plugin host's tool server never started:\n{_tail(log)}"
        sock = socket.create_connection((state.get("host") or "127.0.0.1", int(state["port"])), timeout=60)
        frame({"op": "hello", "token": state["token"], "key": state.get("key") or {}, "identity": {}})
        assert read().get("op") == "hello_ok"
        host = psutil.Process(proc.pid)
        for i in range(5):  # the first calls import and start pools
            call(i)
        time.sleep(1.0)
        threads, sockets = host.num_threads(), len(host.net_connections(kind="tcp"))
        for i in range(5, 5 + PLUGIN_HOST_CALLS):
            call(i)
        time.sleep(2.0)
        threads_after, sockets_after = host.num_threads(), len(host.net_connections(kind="tcp"))
        print(f"plugin host after {PLUGIN_HOST_CALLS} calls: {threads_after} threads (start {threads}), "
              f"{sockets_after} sockets (start {sockets}), {private_mb(proc.pid):.0f} MB private")
        assert threads_after <= threads + THREAD_GROWTH, f"threads {threads} -> {threads_after}"
        assert sockets_after <= sockets + SOCKET_GROWTH, f"sockets {sockets} -> {sockets_after}"
        # The host caches ping replies, so most calls never POST: one is enough to show the port.
        assert listener.posts > 0, "the host's pings went past the stand-in listener"
        out.flush()
        host_log = log.read_text(encoding="utf-8", errors="replace")
        assert ":8000/mcp" not in host_log, f"the isolated host reached an editor's Epic MCP:\n{host_log[-2000:]}"
    finally:
        if sock is not None:
            try:
                frame({"op": "bye"})
            except OSError:
                pass
            sock.close()
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=10)
        if proc.stdin is not None:
            proc.stdin.close()
        out.close()
        listener.shutdown()
        listener.server_close()


# ── the backend at rest uses next to no CPU ──────────────────────────────────────────────

IDLE_CPU_S = 60.0
IDLE_CPU_PERCENT = 5.0


def test_backend_idles_under_five_percent_of_a_core(tmp_path: Path) -> None:
    import psutil

    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built")
    log = tmp_path / "backend.log"
    out = open(log, "wb")  # noqa: SIM115
    proc = subprocess.Popen(
        [str(exe), "--port", "0"], cwd=str(tmp_path), env=_isolated(tmp_path, exe),
        stdin=subprocess.PIPE, stdout=out, stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
    )
    try:
        time.sleep(15.0)  # start-up work (open, migrate, first scans) is not idle
        assert proc.poll() is None, _tail(log)
        backend = psutil.Process(proc.pid)
        start = backend.cpu_times()
        time.sleep(IDLE_CPU_S)
        end = backend.cpu_times()
        used = (end.user + end.system - start.user - start.system) / IDLE_CPU_S * 100.0
        print(f"backend idle {IDLE_CPU_S:.0f} s: {used:.2f}% of one core (budget {IDLE_CPU_PERCENT:.0f}%), "
              f"{private_mb(proc.pid):.0f} MB private")
        assert used < IDLE_CPU_PERCENT, f"backend idles at {used:.1f}% of a core"
    finally:
        if proc.stdin is not None:
            proc.stdin.close()  # the launcher went away: the backend ends
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=10)
        out.close()


# ── a walled sandbox at rest (S9.11.5, S9.26.3): `pytest tests/perf -m slow -k sandbox` ──
#
# With one walled sandbox open and no command running, Ducky has no helper
# (`sandbox-exec`), relay (`sandbox-relay`) or engine process, and reopening the
# sandbox wakes nothing. After the last image run the engine stops within the idle
# time (Settings `sandbox_idle_stop_minutes`, 10 by default) plus a minute. Engine
# processes that ran before a test started are the control: never counted, never touched.

SANDBOX_HELPERS = ("sandbox-exec", "sandbox-relay")
ENGINE_NAMES = {
    "podman.exe", "podman", "gvproxy.exe", "gvproxy", "win-sshproxy.exe", "vfkit", "krunkit",
    "qemu-system-x86_64", "qemu-system-aarch64", "vmmemwsl", "vmmem",
}
SANDBOX_IDLE_S = 20.0
REOPENS = 10
ENGINE_IDLE_STOP_S = 10 * 60 + 60  # the default idle time plus a minute
IMAGE = "docker.io/library/alpine:3.20"
IMAGE_RUN_TIMEOUT_S = 20 * 60.0  # a first run downloads the engine, machine and image


def engine_pids() -> set[int]:
    import psutil

    pids = set()
    for p in psutil.process_iter(["name"]):
        if str(p.info.get("name") or "").lower() in ENGINE_NAMES:
            pids.add(p.pid)
    return pids


def sandbox_children(pid: int) -> list[str]:
    """The backend's descendants that are a walled helper, relay or engine."""
    import psutil

    found = []
    for child in psutil.Process(pid).children(recursive=True):
        try:
            name, cmdline = child.name().lower(), " ".join(child.cmdline())
        except psutil.Error:
            continue  # it ended while we looked
        if name in ENGINE_NAMES or any(word in cmdline for word in SANDBOX_HELPERS):
            found.append(f"{child.pid} {name} {cmdline[:200]}")
    return found


class _Backend:
    """An isolated Ducky-Backend (as the launcher starts it) and its MCP route."""

    def __init__(self, tmp_path: Path) -> None:
        import json

        exe = backend_exe()
        if exe is None:
            pytest.skip("Ducky-Backend is not built")
        self.log = tmp_path / "backend.log"
        self._out = open(self.log, "wb")  # noqa: SIM115 — closed in stop()
        self.proc = subprocess.Popen(
            [str(exe), "--port", "0"], cwd=str(tmp_path), env=_isolated(tmp_path, exe),
            stdin=subprocess.PIPE, stdout=self._out, stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
        )
        self.session: str | None = None
        self._ids = 0
        self.token = ""  # an isolated backend never publishes /mcp: its hello hands over the token
        deadline, self.port = time.monotonic() + READY_TIMEOUT_S, 0
        while not self.port:
            if self.proc.poll() is not None or time.monotonic() > deadline:
                self.stop()
                pytest.fail(f"the backend never said hello:\n{_tail(self.log)}")
            for line in _tail(self.log).splitlines():
                if line.startswith("{") and '"hello"' in line:
                    hello = json.loads(line)
                    self.port, self.token = int(hello["port"]), hello.get("mcp_token", "")
            time.sleep(0.2)
        try:
            self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "perf", "version": "1"}})
        except BaseException:
            self.stop()  # the caller never gets a backend to stop: a leaked one fails a later test
            raise

    def rpc(self, method: str, params: dict[str, Any], timeout: float = 120.0) -> dict[str, Any]:
        import json
        import urllib.request

        self._ids += 1
        headers = {"Content-Type": "application/json", "Accept": "application/json, text/event-stream",
                   "X-Ducky-Mcp-Token": self.token}
        if self.session:
            headers["Mcp-Session-Id"] = self.session
        body = json.dumps({"jsonrpc": "2.0", "id": self._ids, "method": method, "params": params}).encode()
        req = urllib.request.Request(f"http://127.0.0.1:{self.port}/mcp", data=body, headers=headers, method="POST")
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            self.session = resp.headers.get("Mcp-Session-Id") or self.session
            text = resp.read().decode("utf-8", "replace")
        for chunk in [text, *(line[5:] for line in text.splitlines() if line.startswith("data:"))]:
            try:
                msg = json.loads(chunk)
            except ValueError:
                continue
            if msg.get("id") == self._ids:
                assert "error" not in msg, f"{method}: {msg['error']}"
                return msg["result"]
        raise AssertionError(f"{method}: no answer in {text[:500]!r}")

    def tool(self, name: str, args: dict[str, Any], timeout: float = 120.0) -> str:
        result = self.rpc("tools/call", {"name": name, "arguments": args}, timeout)
        text = "\n".join(str(c.get("text", "")) for c in result.get("content", []))
        assert not result.get("isError"), f"{name} refused: {text[:1000]}\n{_tail(self.log)}"
        return text

    def stop(self) -> None:
        """Ends this backend and only its own descendants."""
        import psutil

        try:
            owned = psutil.Process(self.proc.pid).children(recursive=True)
        except psutil.Error:
            owned = []
        if self.proc.stdin is not None:
            self.proc.stdin.close()
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=10)
        for child in owned:
            try:
                child.kill()
            except psutil.Error:
                pass
        self._out.close()


def test_sandbox_idle_starts_no_helper_relay_or_engine(tmp_path: Path) -> None:
    before = engine_pids()
    backend = _Backend(tmp_path)
    try:
        backend.tool("sandbox_open", {})
        time.sleep(SANDBOX_IDLE_S)
        assert backend.proc.poll() is None, _tail(backend.log)
        leftovers = sandbox_children(backend.proc.pid)
        assert not leftovers, "an idle walled sandbox keeps processes:\n" + "\n".join(leftovers)
        started = engine_pids() - before
        assert not started, f"the engine started with nothing to run: pids {sorted(started)}"
        print(f"idle walled sandbox: no helper, relay or engine after {SANDBOX_IDLE_S:.0f} s")
    finally:
        backend.stop()


def test_sandbox_reopening_wakes_no_engine_and_samples_nothing(tmp_path: Path) -> None:
    import psutil

    before = engine_pids()
    backend = _Backend(tmp_path)
    try:
        for _ in range(REOPENS):  # the inventory, read again and again
            backend.tool("sandbox_open", {})
        time.sleep(5.0)
        host = psutil.Process(backend.proc.pid)
        start = host.cpu_times()
        time.sleep(IDLE_CPU_S)
        end = host.cpu_times()
        used = (end.user + end.system - start.user - start.system) / IDLE_CPU_S * 100.0
        print(f"after {REOPENS} reopens, backend idle {IDLE_CPU_S:.0f} s: {used:.2f}% of one core")
        assert used < IDLE_CPU_PERCENT, f"a stopped sandbox still samples: backend at {used:.1f}% of a core"
        assert not sandbox_children(backend.proc.pid), sandbox_children(backend.proc.pid)
        started = engine_pids() - before
        assert not started, f"reopening the sandbox woke the engine: pids {sorted(started)}"
    finally:
        backend.stop()


def test_sandbox_engine_stops_within_idle_time_plus_a_minute(tmp_path: Path) -> None:
    import shutil

    if shutil.which("podman") is None:
        pytest.skip("no Podman on this PC: the engine stop is checked where Podman runs; "
                    "the first-run download is S9.11.6, timed in the final run")
    before = engine_pids()
    if before:
        pytest.skip(f"an engine was already running (pids {sorted(before)}): its stop can't be told from Ducky's")
    backend = _Backend(tmp_path)
    try:
        backend.tool("sandbox_open", {})
        for attempt in ("first", "second"):  # S9.11.6: the first image run, then a warm one
            started = time.monotonic()
            text = backend.tool("sandbox_run", {"command": "echo hi", "image": IMAGE}, timeout=IMAGE_RUN_TIMEOUT_S)
            print(f"{attempt} image run: {time.monotonic() - started:.1f} s")
            assert "hi" in text, text[:1000]
        assert engine_pids(), "an image ran but no engine process was seen"
        last_use = time.monotonic()
        while engine_pids() and time.monotonic() - last_use < ENGINE_IDLE_STOP_S:
            time.sleep(10.0)
        left = engine_pids()
        print(f"engine after the last use: {'stopped' if not left else 'still running'} at {time.monotonic() - last_use:.0f} s")
        assert not left, f"the engine still runs {ENGINE_IDLE_STOP_S} s after the last use: pids {sorted(left)}"
        assert not sandbox_children(backend.proc.pid), sandbox_children(backend.proc.pid)
    finally:
        backend.stop()


def test_sandbox_cases_are_discoverable() -> None:
    """`-k sandbox` must never match nothing: an empty match is no pass."""
    cases = [name for name in globals() if name.startswith("test_") and "sandbox" in name]
    assert len(cases) >= 4, cases

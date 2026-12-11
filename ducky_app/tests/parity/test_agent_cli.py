"""Coding-agent CLIs: the Rust supervisor (`src/agent/cli/`) runs a fake CLI the way
`proc_exec.run_streaming_process` does, and its MCP config is stamped the same.

The fake replays a recorded event stream; Stop and the time limit end it and what it
started; a backend that dies takes its CLIs with it.
"""

from __future__ import annotations

import json
import os
import sys
import threading
import time
from pathlib import Path
from typing import Any

import pytest

from .parity_harness import RustBackend, backend_exe

ROLE = "UEFN_DUCKY_PROCESS_ROLE"

FAKE = r"""
import json, os, subprocess, sys, time
spec = json.loads(sys.argv[1])
for line in spec.get("lines", []):
    print(line, flush=True)
if spec.get("err"):
    sys.stderr.write(spec["err"])
    sys.stderr.flush()
if spec.get("echo"):
    for line in sys.stdin:
        print("got " + line.rstrip("\n"), flush=True)
for name in spec.get("env", []):
    print(name + "=" + repr(os.environ.get(name)), flush=True)
if spec.get("child"):
    kid = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    with open(spec["child"], "w") as out:
        out.write(str(kid.pid))
time.sleep(spec.get("sleep", 0))
sys.exit(spec.get("code", 0))
"""

EVENTS = [
    json.dumps({"type": "system", "subtype": "init", "session_id": "s1"}),
    json.dumps({"type": "assistant", "message": {"content": [{"type": "text", "text": "héllo ✓"}]}}),
    "",
    json.dumps({"type": "tool_use", "name": "workspace_read_file", "input": {"path": "a.txt"}}),
    "not json at all",
    json.dumps({"type": "result", "subtype": "success", "usage": {"input_tokens": 12}}),
]

CASES: dict[str, dict[str, Any]] = {
    "a recorded stream": {"fake": {"lines": EVENTS, "err": "warn: slow\nsecond line\n", "code": 3}},
    "the prompt on stdin": {"fake": {"echo": True}, "stdin": "first\nsecond é\n"},
    "long output keeps its tails": {"fake": {"lines": [f"{n:03d}" + "x" * 300 for n in range(30)], "err": "e" * 9000 + "\n"}},
    "the role stays home and extra env goes in": {"fake": {"env": [ROLE, "DUCKY_RUN_ID"]}, "env": {"DUCKY_RUN_ID": "r1", "": "skipped"}},
    "an empty stream": {"fake": {}},
}


def _argv(fake: dict[str, Any]) -> list[str]:
    return [sys.executable, "-c", FAKE, json.dumps(fake)]


def _alive(pid: int) -> bool:
    if os.name == "nt":
        import ctypes

        kernel = ctypes.windll.kernel32
        kernel.OpenProcess.restype = ctypes.c_void_p
        kernel.GetExitCodeProcess.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_ulong)]
        kernel.CloseHandle.argtypes = [ctypes.c_void_p]
        handle = kernel.OpenProcess(0x1000, False, pid)
        if not handle:
            return False
        code = ctypes.c_ulong()
        ok = kernel.GetExitCodeProcess(handle, ctypes.byref(code))
        kernel.CloseHandle(handle)
        return bool(ok) and code.value == 259  # STILL_ACTIVE
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _gone(pids: list[int], within_s: float) -> bool:
    deadline = time.monotonic() + within_s
    while time.monotonic() < deadline:
        if not any(_alive(pid) for pid in pids):
            return True
        time.sleep(0.1)
    return False


@pytest.fixture
def rust(monkeypatch, tmp_path):
    exe = backend_exe()
    if exe is None:
        pytest.skip("Ducky-Backend is not built: run `cargo build -p backend` in native_launcher/")
    monkeypatch.setenv("LOCALAPPDATA", str(tmp_path))
    monkeypatch.setenv("DUCKY_TESTS_ISOLATED_APPDATA", "1")
    monkeypatch.setenv(ROLE, "agent-host")  # both backends' CLIs must lose it
    backend = RustBackend(exe)
    yield backend
    backend.close()  # a backend a test crashed still has its pipes open


def _python(case: dict[str, Any], cwd: Path, conv_id: str) -> dict[str, Any]:
    from backend.agent.coding_agents import proc_exec

    lines: list[str] = []
    cancel = threading.Event()
    if case.get("cancel_after_s") is not None:
        threading.Timer(case["cancel_after_s"], cancel.set).start()
    began = time.monotonic()
    result = proc_exec.run_streaming_process(
        argv=_argv(case["fake"]),
        cwd=str(cwd),
        env_extra=case.get("env") or {},
        conv_id=conv_id,
        on_line=lines.append,
        timeout_s=case.get("timeout_s", 0),
        cancel=cancel,
        stdin_data=case.get("stdin"),
    )
    outcome = {
        "returncode": result.returncode,
        "timed_out": result.timed_out,
        "cancelled": result.cancelled,
        "stderr_tail": result.stderr_tail,
        "stdout_lines": result.stdout_lines,
        "raw_tail": result.raw_tail,
    }
    return {"lines": lines, "outcome": outcome, "elapsed_s": time.monotonic() - began}


def _rust(backend: RustBackend, case: dict[str, Any], cwd: Path, conv_id: str) -> dict[str, Any]:
    body = {
        "argv": _argv(case["fake"]),
        "cwd": str(cwd),
        "env": case.get("env") or {},
        "conv_id": conv_id,
        "timeout_s": case.get("timeout_s", 0),
        "stdin": case.get("stdin"),
        "cancel_after_s": case.get("cancel_after_s"),
    }
    status, reply = backend.request("/__rs/cli/run", body)
    assert status == 200 and reply.get("ok") is True, reply
    return reply


@pytest.mark.parametrize("name", list(CASES))
def test_a_cli_run_answers_the_same(rust, tmp_path, monkeypatch, name) -> None:
    monkeypatch.setenv(ROLE, "agent-host")
    case = CASES[name]
    want = _python(case, tmp_path, f"py-{name}")
    got = _rust(rust, case, tmp_path, f"rs-{name}")
    assert got["lines"] == want["lines"]
    assert got["outcome"] == want["outcome"]


def test_stop_during_a_long_tool_call_frees_the_chat_within_two_seconds(rust, tmp_path) -> None:
    marker = tmp_path / "child.pid"
    case = {"fake": {"lines": EVENTS[:2], "child": str(marker), "sleep": 60}, "cancel_after_s": 1.5}
    got = _rust(rust, case, tmp_path, "rs-stop")
    assert got["outcome"]["cancelled"] is True and got["outcome"]["timed_out"] is False
    assert got["elapsed_s"] < 1.5 + 2.0, got["elapsed_s"]
    assert got["lines"] == EVENTS[:2]
    assert _gone([int(marker.read_text())], 2.0), "what the CLI started outlived Stop"


def test_the_time_limit_ends_it_like_python(rust, tmp_path) -> None:
    # 3 s, not 1: under the whole suite's parallel load a stand-in's first line could come after
    # a 1 s limit (Dec 11 2026: one failure in a -n auto run, none alone).
    case = {"fake": {"lines": ["working"], "sleep": 60}, "timeout_s": 3}
    want = _python(case, tmp_path, "py-limit")
    got = _rust(rust, case, tmp_path, "rs-limit")
    for side in (want, got):
        assert side["outcome"]["timed_out"] is True and side["outcome"]["cancelled"] is False
        assert side["lines"] == ["working"], side
    assert got["elapsed_s"] < 3 + 2.0, got["elapsed_s"]


# ponytail: macOS has no parent-death signal; a CLI there ends at its next write to the closed pipe.
# A kqueue NOTE_EXIT watch on the backend's pid would end it at once.
@pytest.mark.skipif(sys.platform == "darwin", reason="macOS has no parent-death signal")
def test_a_backend_crash_leaves_no_cli_behind(rust, tmp_path) -> None:
    marker = tmp_path / "child.pid"
    status, reply = rust.request("/__rs/cli/start", {"argv": _argv({"child": str(marker), "sleep": 60}), "conv_id": "rs-crash"})
    assert status == 200 and reply.get("ok") is True, reply
    deadline = time.monotonic() + 10
    while not marker.is_file() or not marker.read_text():
        assert time.monotonic() < deadline, "the fake never started its child"
        time.sleep(0.05)
    pids = [int(reply["pid"]), int(marker.read_text())]
    assert all(_alive(pid) for pid in pids)
    rust.proc.kill()  # no clean shutdown: the crash case
    rust.proc.wait(timeout=10)
    # ponytail: off Windows the parent-death signal reaches the CLI only, not what it
    # started (Python's posix_popen has the same edge); the job object covers the tree.
    assert _gone(pids if os.name == "nt" else pids[:1], 5.0), "a CLI outlived the backend"


IDENTITY = {"DUCKY_RUN_ID": "run-7", "DUCKY_CONV_ID": "c-1", "DUCKY_PROFILE_ID": "", "DUCKY_CODING_AGENT": "ducky"}
SERVERS = [
    {"uefn": {"type": "stdio", "command": "ducky.exe", "args": ["--mcp"], "env": {"A": "1"}}},
    {"uefn": {"type": "stdio", "command": "node", "args": ["host.mjs"], "env": {"DUCKY_BRIDGE_ARGV": json.dumps(["ducky.exe", "--mcp", "é"])}}},
    {"uefn": {"type": "stdio", "command": "ducky.exe"}},
]


class _Identity:
    def __init__(self, env: dict[str, str]) -> None:
        self.env, self.run_id = env, env.get("DUCKY_RUN_ID", "")

    def to_env(self) -> dict[str, str]:
        return dict(self.env)


@pytest.mark.parametrize("servers", SERVERS)
@pytest.mark.parametrize("identity", [IDENTITY, None, {"DUCKY_RUN_ID": ""}])
@pytest.mark.parametrize("conv_id", ["", "conv-123"])
def test_the_mcp_server_is_stamped_the_same(rust, servers, identity, conv_id) -> None:
    from backend.agent.coding_agents import mcp_inject

    want = mcp_inject.stamp_mcp_identity(json.loads(json.dumps(servers["uefn"])), _Identity(identity) if identity is not None else None, conv_id)
    status, reply = rust.request("/__rs/cli/stamp", {"uefn": servers["uefn"], "identity": identity, "conv_id": conv_id})
    assert status == 200 and reply.get("ok") is True, reply
    assert reply["uefn"] == want


@pytest.mark.parametrize("host_env", [{}, {"DUCKY_HOST_PIPE": "pipe-1", "A": "2"}])
def test_the_mcp_config_matches(rust, monkeypatch, tmp_path, host_env) -> None:
    from backend.agent.coding_agents import mcp_inject

    monkeypatch.setattr(mcp_inject, "build_uefn_mcp_servers", lambda settings=None: json.loads(json.dumps(SERVERS[0])))
    monkeypatch.setattr(mcp_inject, "coding_agents_tmp_dir", lambda: tmp_path)
    extra = {"other": {"command": "x"}}
    path = mcp_inject.write_uefn_mcp_config(conv_id="conv-123", settings=object(), extra_servers=extra, identity=_Identity(IDENTITY), uefn_env=host_env)
    want = json.loads(path.read_text(encoding="utf-8"))
    status, reply = rust.request("/__rs/cli/config", {"servers": SERVERS[0], "conv_id": "conv-123", "identity": IDENTITY, "extra": extra, "host_env": host_env})
    assert status == 200 and reply.get("ok") is True, reply
    assert reply["payload"] == want

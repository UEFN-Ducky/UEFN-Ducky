"""The plugin sidecar's contract, on a real ``--plugin-host`` process (``sidecar.rs`` is the
other end): it says hello, answers by id, refuses what it doesn't know, and a killed host
leaves the caller an error instead of a hang."""

from __future__ import annotations

import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

APP = Path(__file__).resolve().parents[2]


@pytest.fixture
def host(tmp_path):
    env = {**os.environ, "LOCALAPPDATA": str(tmp_path), "DUCKY_TESTS_ISOLATED_APPDATA": "1", "PYTHONPATH": str(APP)}
    with subprocess.Popen(
        [sys.executable, "-m", "backend.uefn_plugins.plugin_host.sidecar", "--plugin-host", "--skip", "nothing"],
        cwd=APP, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
    ) as proc:  # its exit closes the pipes and reaps it
        yield proc
        proc.kill()


def _ask(proc, request: dict) -> dict:
    proc.stdin.write(json.dumps(request) + "\n")
    proc.stdin.flush()
    while True:
        row = json.loads(proc.stdout.readline())
        if row.get("id") == request["id"]:
            return row


def test_hello_status_and_refusals(host) -> None:
    hello = _ask(host, {"id": 1, "op": "hello"})
    assert hello["ok"] and hello["result"]["protocol"] == 1 and hello["result"]["skip"] == ["nothing"]
    # asked right after start: the tool server's thread may still be importing (sidecar._status)
    assert set(_ask(host, {"id": 2, "op": "status"})["result"]) == {"ui_ready", "ready", "tools_idle_s", "busy", "working", "keep_alive"}
    assert _ask(host, {"id": 3, "op": "nope"}) == {"id": 3, "ok": False, "error": "unknown op: 'nope'"}
    refused = _ask(host, {"id": 4, "op": "call_tool", "name": "no_such_tool", "arguments": {}})
    assert refused["ok"] is False and "no_such_tool" in refused["error"]


def test_gateway_connected_on_a_host_without_gateways(host) -> None:
    # gateway_connected (plugins/mod.rs) reads this shape; no plugin here, no key saved.
    got = _ask(host, {"id": 1, "op": "gateway_connected", "provider": "openai"})
    assert got == {"id": 1, "ok": True, "result": {"connected": False, "registered": False}}
    dirs = _ask(host, {"id": 2, "op": "skills_dirs"})
    assert dirs == {"id": 2, "ok": True, "result": {"dirs": []}}


def test_a_killed_host_ends_its_pipe(host) -> None:
    assert _ask(host, {"id": 1, "op": "hello"})["ok"]
    host.kill()
    host.wait(10)
    assert host.stdout.readline() == ""  # the reader sees the end: sidecar.rs answers STOPPED

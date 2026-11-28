"""The old-bridge check (``src/bridge/bridge_version.rs``) and the stuck-call watch
(``src/bridge/stuck_watch.rs``) against Python's ``backend.bridge.bridge_version`` and
``backend.bridge.stuck_watch``. Registries are temp folders; no process is ever stopped (the
Rust side gets no process list and a recording kill) and nothing exits."""

from __future__ import annotations

import json
import os

import pytest

from backend.bridge import bridge_version as bv
from backend.bridge import stuck_watch

from .test_bridge import _rust_backend

OLD, NEW = "1.2.467", "1.2.470"


@pytest.fixture
def backend(monkeypatch, tmp_path):
    bv.reset_for_tests()
    rs = _rust_backend(monkeypatch, tmp_path)
    yield lambda op, **body: rs.request("/__rs/bridge/version", {"op": op, **body})[1]
    rs.close()
    bv.reset_for_tests()


@pytest.mark.parametrize("version,than", [(OLD, NEW), (NEW, NEW), ("1.2", "1.2.1"), ("1.2.0", "1.2"),
                                          ("1.2.9-beta", "1.2.10"), ("", NEW), (OLD, "")])
def test_versions_order_the_same(backend, version, than) -> None:
    assert backend("is_older", version=version, than=than) == bv.is_older(version, than)
    assert backend("version_tuple", version=version) == list(bv.version_tuple(version))


def test_the_refusal_reads_the_same(backend) -> None:
    assert backend("outdated_reason", version=OLD, than=NEW) == bv.outdated_reason(OLD, NEW)


def test_an_older_bridge_refuses_and_a_current_one_registers(backend, tmp_path) -> None:
    # The Rust backend's own pid is the live app here: its record, written by Rust.
    root = tmp_path / "bridges"
    assert backend("note_app", root=str(root), version=NEW) is True
    app = backend("running_app", root=str(root))
    assert app["version"] == NEW and app["role"] == "app"
    assert bv.running_app(root=root)["pid"] == app["pid"]

    refused = backend("ensure_current", root=str(root), role="tool_server", version=OLD)["refused"]
    with pytest.raises(Exception) as py:
        bv.ensure_current(role="tool_server", version=OLD, root=root, exit_fn=lambda: None)
    assert refused == str(py.value) == bv.outdated_reason(OLD, NEW)

    assert backend("ensure_current", root=str(root), role="tool_server", version=NEW) == {"refused": None}
    records = backend("registered", root=str(root))
    assert [r["pid"] for r in records] == [app["pid"]] and records[0]["role"] == "tool_server"


def test_no_app_running_leaves_the_bridge_up(backend, tmp_path) -> None:
    root = tmp_path / "bridges"
    root.mkdir()
    (root / bv.APP_FILE).write_text(json.dumps({"pid": 999_999, "version": NEW}), encoding="utf-8")
    assert backend("running_app", root=str(root)) is None and bv.running_app(root=root) is None
    assert backend("ensure_current", root=str(root), role="tool_server", version=OLD) == {"refused": None}


def test_dead_and_reused_records_are_dropped_never_killed(backend, tmp_path) -> None:
    root = tmp_path / "bridges"
    root.mkdir()
    # 999999 does not run; this test process runs, but started long after the record says.
    (root / "999999.json").write_text(json.dumps({"pid": 999_999, "version": OLD, "create_time": 1.0}), encoding="utf-8")
    (root / f"{os.getpid()}.json").write_text(json.dumps({"pid": os.getpid(), "version": OLD, "create_time": 1.0}),
                                             encoding="utf-8")
    assert backend("stop_old", root=str(root), version=NEW) == {"stopped": [], "killed": []}
    assert list(root.glob("*.json")) == []


@pytest.mark.parametrize("tool,limit", [("workspace_read_file", 30.0), ("run_workflow", None), ("slow_render", 900.0)])
def test_the_first_check_is_the_same(monkeypatch, tmp_path, tool, limit) -> None:
    rs = _rust_backend(monkeypatch, tmp_path)
    try:
        got = rs.request("/__rs/bridge/stuck", {"tool": tool, "limit": limit, "seconds": 120.4,
                                                "identity": {"conv_id": "0123456789ab", "coding_agent": "codex"}})[1]
    finally:
        rs.close()
    assert got["first_check"] == stuck_watch._first_check(tool, limit, {})
    assert got["message"] == f"{tool} still running after 120 s" and got["payload"]["tool"] == tool
    assert got["counts"] is (tool != "run_workflow")


def test_a_terminal_run_says_it_is_running_a_command(monkeypatch, tmp_path) -> None:
    rs = _rust_backend(monkeypatch, tmp_path)
    try:
        got = rs.request("/__rs/bridge/stuck", {"tool": "ducky_terminal_run", "seconds": 120.4,
                                                "identity": {"conv_id": "0123456789ab"}})[1]
    finally:
        rs.close()
    assert got["message"] == "ducky_terminal_run: waiting_on running command (conv 01234567, 120 s)"
    assert got["payload"]["phase"] == "running command" and got["counts"] is False

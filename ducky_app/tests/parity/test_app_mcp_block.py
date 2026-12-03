"""The agents' MCP config: an own run's tool server is ``Ducky-Backend mcp``, and no
switch sends it back to the Python bridge."""

from __future__ import annotations

from types import SimpleNamespace

from frontend import mcp_block


def _settings(**fields):
    return SimpleNamespace(**{"uefn_project_root": "", **fields})


def test_an_own_run_starts_ducky_backend_mcp(tmp_path, monkeypatch) -> None:
    exe = tmp_path / "Ducky-Backend.exe"
    exe.write_bytes(b"")
    monkeypatch.setenv("DUCKY_BACKEND_EXE", str(exe))
    for own_run in (True, False):  # IDE configs too, as mcp/ide.rs writes them
        block = mcp_block.build_uefn_server_block(_settings(), own_run=own_run)
        assert (block["type"], block["command"], block["args"]) == ("stdio", str(exe), ["mcp"])
        assert block["env"]["UEFN_DUCKY_PORT"]


def test_the_old_python_runner_switch_is_ignored(tmp_path, monkeypatch) -> None:
    exe = tmp_path / "Ducky-Backend.exe"
    exe.write_bytes(b"")
    monkeypatch.setenv("DUCKY_BACKEND_EXE", str(exe))
    monkeypatch.setenv("DUCKY_AGENT_RUNNER", "python")
    block = mcp_block.build_uefn_server_block(_settings(agent_runner="python"), own_run=True)
    assert (block["command"], block["args"]) == (str(exe), ["mcp"])

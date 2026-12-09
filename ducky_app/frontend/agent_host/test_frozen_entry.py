"""The installed EXE starts at frontend.launcher.main: ``--plugin-host`` runs the plugin host, never a second app."""

from __future__ import annotations

import sys
from types import SimpleNamespace

import pytest

from frontend import launcher


def test_plugin_host_argv_runs_the_sidecar_not_the_app(monkeypatch):
    """``Ducky-Backend`` starts its plugin host as ``UEFN-Ducky.exe --plugin-host``."""
    from backend.uefn_plugins.plugin_host import sidecar

    got = []
    monkeypatch.setattr(sys, "argv", ["UEFN-Ducky.exe", "--plugin-host", "--skip", "blender"])
    monkeypatch.setattr(sidecar, "main", lambda argv: got.append(argv) or 0)
    monkeypatch.setattr(launcher, "scrub_pyinstaller_boot_env", lambda: None)
    monkeypatch.setitem(sys.modules, "truststore", SimpleNamespace(inject_into_ssl=lambda: None))

    def _app(*_a, **_k):
        raise AssertionError("--plugin-host booted the app instead of the plugin host")

    for name in ("_start_launcher", "_hand_off_to_newest", "run_bridge"):
        monkeypatch.setattr(launcher, name, _app)
    with pytest.raises(SystemExit) as ended:
        launcher.main()
    assert ended.value.code == 0
    assert got == [["--plugin-host", "--skip", "blender"]]


@pytest.mark.parametrize("args", [["-m", "pytest", "-q"], ["-I", "-c", "print(1)"], ["-c", "x"]])
def test_python_style_args_never_boot_a_second_ducky(monkeypatch, args):
    """The release check ran 'UEFN-Ducky.exe -m pytest': a second Ducky with its logo splash
    popped up mid-chat, handed off to the open one and exited 0, read as tests passed."""
    monkeypatch.setattr(sys, "argv", ["UEFN-Ducky.exe", *args])

    def _app(*_a, **_k):
        raise AssertionError("a python-style call started Ducky")

    for name in ("scrub_pyinstaller_boot_env", "_hand_off_to_newest", "run_bridge"):
        monkeypatch.setattr(launcher, name, _app)
    with pytest.raises(SystemExit) as ended:
        launcher.main()
    assert ended.value.code == 2


def test_old_bridge_configs_run_ducky_backend_mcp(tmp_path, monkeypatch):
    """IDE configs still naming ``UEFN-Ducky(-Bridge).exe bridge --port N`` get Rust's MCP server."""
    import subprocess

    backend = tmp_path / "Ducky-Backend.exe"
    backend.write_bytes(b"MZ")
    monkeypatch.setenv("DUCKY_BACKEND_EXE", str(backend))
    monkeypatch.setattr(sys, "argv", ["UEFN-Ducky-Bridge.exe", "bridge", "--port", "4201", "--adapter",
                                      "--ducky-run-id", "run-a"])
    ran = []
    monkeypatch.setattr(subprocess, "call", lambda cmd, env: ran.append((cmd, env)) or 0)
    assert launcher.run_bridge() == 0
    (cmd, env), = ran
    assert cmd == [str(backend), "mcp"]
    assert env["UEFN_DUCKY_PORT"] == "4201" and env["DUCKY_RUN_ID"] == "run-a"
    backend.unlink()
    assert launcher.run_bridge() == 1  # no Ducky-Backend: a clear failure, never the old Python bridge


def test_the_python_app_in_host_finds_the_install_one_folder_up(tmp_path, monkeypatch):
    """The launcher is the install's UEFN-Ducky.exe; the Python app runs from host/."""
    monkeypatch.delenv("DUCKY_BACKEND_EXE", raising=False)
    suffix = ".exe" if sys.platform == "win32" else ""
    monkeypatch.setattr(sys, "executable", str(tmp_path / "host" / "UEFN-Ducky.exe"))
    assert launcher.app_dir() == tmp_path
    assert launcher._backend_exe() == tmp_path / f"Ducky-Backend{suffix}"
    # The older layout: everything beside the Python app.
    monkeypatch.setattr(sys, "executable", str(tmp_path / "UEFN-Ducky.exe"))
    assert launcher.app_dir() == tmp_path
    assert launcher.app_dir(str(tmp_path / "app" / "UEFN-Ducky.exe")) == tmp_path / "app"


def test_ducky_options_and_files_are_not_python_style():
    for argv in (["x"], ["x", "--backend"], ["x", "--background"], ["x", "C:/a/b.verse"],
                 ["x", "uefn-ducky://store"], ["x", "agent-host"], ["x", "-"]):
        assert not launcher.python_style_call(argv)


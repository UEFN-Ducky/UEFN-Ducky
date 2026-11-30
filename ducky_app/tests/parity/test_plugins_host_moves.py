"""Modules moved into the plugin host: the old ``backend.uefn_plugins.<name>`` path is the
same module object, so imports, monkeypatching and ``python -m`` keep working."""
from __future__ import annotations

import importlib
import subprocess
import sys
from pathlib import Path

import pytest

DUCKY_APP = Path(__file__).resolve().parents[2]

MOVED = ["compile", "cpu_check", "one_module", "release_platforms", "plugin_lint",
         "plugin_app_events", "vendor", "personal_paths", "data_shape", "store_manifest",
         "vcs_engine", "chat_view", "loader_platform", "webview", "ui_kit", "general_storage"]


@pytest.mark.parametrize("name", MOVED)
def test_old_path_is_the_host_module(name):
    old = importlib.import_module(f"backend.uefn_plugins.{name}")
    new = importlib.import_module(f"backend.uefn_plugins.plugin_host.{name}")
    assert old is new
    assert Path(new.__file__).parent.name == "plugin_host"


def test_from_import_and_monkeypatch_reach_the_host_module(monkeypatch):
    from backend.uefn_plugins import compile as old
    from backend.uefn_plugins.plugin_host import compile as new
    from backend.uefn_plugins.cpu_check import pe_machine

    assert pe_machine is importlib.import_module("backend.uefn_plugins.plugin_host.cpu_check").pe_machine
    monkeypatch.setattr(old, "COMPILED_MIN_APP", "9.9.9")
    assert new.COMPILED_MIN_APP == "9.9.9"


def test_plugin_lint_alias_keeps_private_names():
    # tick_gate imports the private `_Backend` through the old path.
    from backend.uefn_plugins.plugin_lint import _Backend, check_manifest
    from backend.uefn_plugins.plugin_host import plugin_lint

    assert _Backend is plugin_lint._Backend and check_manifest is plugin_lint.check_manifest


def test_release_platforms_repo_root_is_still_the_repo():
    from backend.uefn_plugins.plugin_host import release_platforms as rp

    assert (rp.DUCKY_REPO / "ducky_app" / "backend" / "uefn_plugins").is_dir()


@pytest.mark.parametrize("name", ["compile", "release_platforms"])
def test_python_dash_m_old_path_runs_main(name):
    out = subprocess.run([sys.executable, "-m", f"backend.uefn_plugins.{name}", "--help"],
                         cwd=DUCKY_APP, capture_output=True, text=True, timeout=120)
    assert out.returncode == 0, out.stderr
    assert "usage" in out.stdout.lower()

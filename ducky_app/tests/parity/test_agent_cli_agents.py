"""Coding agents' names, settings, CLI lookup and git lock cleanup: Rust (`agent/cli/agents.rs`,
`git_locks.rs`) answers as `coding_agents/base.py`, `settings_helpers.py` and
`git_lock_cleanup.py` do, on the same plugin registry.
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from .test_agent_cli import rust  # noqa: F401 — the Rust backend fixture

REGISTRY: dict[str, Any] = {
    "rows": [
        {"id": "Claude-Code", "label": "Claude Code", "plugin_id": "Anthropic"},
        {"id": "codex", "label": "", "plugin_id": "openai"},
        {"id": "codex"},
        {"id": "ghost_agent", "label": "Ghost"},
        {"id": ""},
        "not a row",
    ],
    "registrations": {
        "claude_code": {"aliases": ["claude", "Claude-CLI"], "settings_defaults": {"permission_mode": "auto", "cli_path": "/opt/claude"}},
        "codex": {"aliases": ["openai_codex"]},
    },
}
SAVED: dict[str, Any] = {
    "codex": {"enabled": False, "cli_path": None, "default_args": "--fast"},
    "claude_code": {"default_args": "", "extra": 3},
    "Retired-One": {"cli_path": "/x"},
    "bad": "not a row",
}
NAMES = ["claude", "Claude-CLI", "CLAUDE_CODE", "codex", "openai-codex", "ghost_agent", "embedded", "default",
         "", "nobody", "open code", "Ducky", None]
PATCH = {"Codex": {"enabled": 1, "default_args": None, "permission_mode": "ask"}, "claude_code": {"cli_path": "/c"},
         "nobody": {"enabled": True}, "ghost_agent": {"enabled": False}, "codex_bad": "x"}
MODES = [None, "", "Ask", " plan ", "agent", "build", 3]


@pytest.fixture
def python_registry(monkeypatch):
    from backend.uefn_plugins.plugin_host import boot, gateways, ui_registry
    from frontend.settings import PanelSettings

    regs = REGISTRY["registrations"]
    monkeypatch.setattr(gateways, "get_coding_agent_registration", lambda aid: regs.get(aid))
    monkeypatch.setattr(gateways, "registered_coding_agent_ids", lambda: list(regs))
    monkeypatch.setattr(ui_registry, "get_contributions", lambda: {"llm_coding_agents": REGISTRY["rows"]})
    monkeypatch.setattr(boot, "plugins_ready", lambda: True)
    monkeypatch.setattr(PanelSettings, "load", staticmethod(lambda: SimpleNamespace(coding_agents=SAVED)))


def _python() -> dict[str, Any]:
    from backend.agent.coding_agents import base, settings_helpers

    settings = SimpleNamespace(coding_agents=SAVED)
    modes = []
    for mode in MODES:
        try:
            modes.append({"mode": base.normalize_coding_mode(mode)})
        except ValueError as exc:
            modes.append({"error": str(exc)})
    return {
        "contributed": list(base.contributed_coding_agents()),
        "normalized": [base.normalize_coding_agent(name) for name in NAMES],
        "labels": [base.coding_agent_label(name or "") for name in NAMES],
        "plugin_ids": [base.coding_agent_plugin_id(name or "") for name in NAMES],
        "cfgs": [settings_helpers.coding_agent_cfg(settings, name or "") for name in NAMES],
        "dict": settings_helpers.coding_agents_dict(settings),
        "patched": settings_helpers.patch_coding_agents(SAVED, PATCH),
        "instant": base._instant_detect_payload(),
        "modes": modes,
    }


def test_agent_names_and_settings_answer_the_same(rust, python_registry) -> None:  # noqa: F811
    want = _python()
    registry = {"rows": REGISTRY["rows"], "registrations": {aid: {"aliases": reg.get("aliases", []), "settings_defaults": reg.get("settings_defaults", {})} for aid, reg in REGISTRY["registrations"].items()}}
    registry["rows"] = [row for row in registry["rows"] if isinstance(row, dict)]  # the host hands over rows only
    status, got = rust.request("/__rs/cli/agents", {"registry": registry, "saved": SAVED, "names": NAMES, "patch": PATCH, "modes": MODES})
    assert status == 200 and got.pop("ok") is True, got
    for key, value in want.items():
        assert got[key] == json.loads(json.dumps(value)), key


@pytest.fixture
def python_on_path(monkeypatch):
    """This Python's folder first on PATH, before the Rust backend starts with it."""
    monkeypatch.setenv("PATH", str(Path(sys.executable).parent) + os.pathsep + os.environ.get("PATH", ""))


def test_a_cli_is_found_like_shutil_which(python_on_path, rust, tmp_path) -> None:  # noqa: F811
    from backend.agent.coding_agents.base import which_cli

    real = Path(sys.executable)
    cases = [
        ("definitely-not-a-cli-7f3", ""),
        ("x", str(real)),
        ("x", str(tmp_path / "missing.exe")),
        (real.stem, ""),
    ]
    for name, override in cases:
        want = which_cli(name, override)
        status, got = rust.request("/__rs/cli/which", {"name": name, "override": override})
        assert status == 200 and got["ok"] is True
        if not want:
            assert got["path"] == "", (name, override, got)
        else:
            assert got["path"] and Path(got["path"]).resolve() == Path(want).resolve(), (name, override, got, want)


def _repo(root: Path) -> Path:
    git = root / "repo" / ".git"
    (git / "refs" / "heads" / "team").mkdir(parents=True)
    (git / "index.lock").write_text("")
    (git / "HEAD.lock").write_text("")
    (git / "refs" / "heads" / "team" / "main.lock").write_text("")
    (root / "repo" / "src").mkdir()
    return root / "repo"


def test_git_locks_are_found_and_cleaned_the_same(rust, tmp_path) -> None:  # noqa: F811
    from backend.agent.coding_agents import git_lock_cleanup

    repo = _repo(tmp_path / "py")
    want_top = git_lock_cleanup.repo_top(repo / "src")
    want_locks = sorted(str(p) for p in git_lock_cleanup.lock_files(repo))
    rust_repo = _repo(tmp_path / "rs")
    status, got = rust.request("/__rs/cli/git_locks", {"repo": str(rust_repo / "src"), "clean": False})
    assert status == 200 and got["ok"] is True
    assert Path(got["top"]).resolve() == rust_repo.resolve() and want_top.resolve() == repo.resolve()
    status, got = rust.request("/__rs/cli/git_locks", {"repo": str(rust_repo), "clean": True})
    assert sorted(Path(p).relative_to(rust_repo).as_posix() for p in got["locks"]) == sorted(Path(p).relative_to(repo).as_posix() for p in want_locks)
    # Rust keeps the locks while any git runs on the PC; none runs in this test.
    assert len(got["removed"]) in (0, 3)
    if got["removed"]:
        assert not any((rust_repo / ".git" / name).exists() for name in ("index.lock", "HEAD.lock"))

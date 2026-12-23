"""backend.plugin_api: every name resolves, and every module Store plugins import is behind one."""

from __future__ import annotations

import importlib
from pathlib import Path

import pytest

from backend import plugin_api

PLUGIN_IMPORTS = Path(__file__).parent / "uefn_plugins" / "plugin_imports.txt"
# Package parents plugins only reach through a submodule (``from backend.store import db``).
PARENT_ONLY = {
    "backend.agent.video",
    "backend.automations",
    "backend.sandbox",
    "backend.store",
    "backend.store.repos",
    "backend.tools.panel",
    "backend.uefn_plugins",
    "backend.uefn_plugins.plugin_host",
    "backend.workspace",
    "frontend.ui_web",
    "frontend.ui_web.agent_turns",
}
# Modules whose names plugin_api takes from the real module instead: re-export shims, and the Vim
# plugin's fallback for an app without plugin_api (its get_state asks Ducky-Backend now).
SHIMS = {"backend.skills.store", "frontend.ui_web.verse_editor.editor_state_registry"}


@pytest.mark.parametrize("name", plugin_api.__all__)
def test_name_resolves(name):
    module, attr = plugin_api._NAMES[name]
    value = getattr(plugin_api, name)
    expected = importlib.import_module(module)
    assert value is (expected if attr is None else getattr(expected, attr))


def test_every_plugin_module_is_covered():
    covered = {module for module, _ in plugin_api._NAMES.values()}
    listed = {ln.strip() for ln in PLUGIN_IMPORTS.read_text(encoding="utf-8").splitlines() if ln.strip()}
    missing = sorted(m for m in listed - covered - PARENT_ONLY - SHIMS if not m.rpartition(".")[2].startswith("test_"))
    assert not missing, "plugin_imports.txt lists these; add their names to backend/plugin_api.py:\n" + "\n".join(missing)


def test_unknown_name_is_attribute_error():
    with pytest.raises(AttributeError):
        plugin_api.nothing_here  # noqa: B018

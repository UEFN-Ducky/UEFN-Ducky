"""Tool groups and categories: both backends put every tool in the same built-in group and
catalog category, filter and toggle the Ducky group the same way, and spot a Tester ducky
from the same profile text."""

from __future__ import annotations

import dataclasses
from types import SimpleNamespace

from backend.agent import builtin_toolsets as bt
from backend.agent.toolsets.categories import TOOLS, testing
from frontend.settings import PanelSettings
from frontend.ui_web import mcp_catalog

_EXTRA = ["ping", "dismiss_uefn_modal", "ducky_unknown", "workspace_zzz", "blender__x", "", "take_high_res_screenshot"]
_NAMES = sorted(TOOLS | testing.TOOLS) + _EXTRA
_TOOLS = [{"name": n} for n in ["ducky_get_status", "workspace_read_file", "ping", "execute_python", "spawn_actor", "plugin__x"]]
_FILTERS = [[_TOOLS, ["builtin_ducky"]], [_TOOLS, []], [_TOOLS, ["builtin_uefn", "x"]]]
_TOGGLES = [
    [[], "builtin_ducky", False], [["builtin_ducky"], "builtin_ducky", False], [["builtin_ducky", "old"], "builtin_ducky", True],
    [["builtin_uefn", "builtin_ducky"], "builtin_uefn", False], [[], "nope", True],
]
_ROWS = [[], ["builtin_ducky"], ["builtin_uefn"]]
_TESTERS = [["", ""], ["Runs verse_test_run", ""], ["", "tester_ things"], ["uses session_status daily", ""], ["builder", "levels"]]


def test_groups_and_categories_match(rust_store, monkeypatch) -> None:
    status, ours = rust_store.request("/__rs/agent/turn/categories", {
        "names": _NAMES, "filters": _FILTERS, "toggles": _TOGGLES, "rows": _ROWS, "testers": _TESTERS,
    })
    assert status == 200, ours
    assert ours["groups"] == [bt.builtin_group_for_tool(n) for n in _NAMES]
    cats = mcp_catalog._tool_category_map()
    assert ours["categories"] == [list(cats[n]) if n in cats else None for n in _NAMES]

    filtered = []
    for tools, enabled in _FILTERS:
        bt.set_active_builtin_groups(enabled)
        try:
            kept = bt.filter_builtin_tools([SimpleNamespace(**t) for t in tools])
        finally:
            bt.set_active_builtin_groups(None)
        filtered.append([{"name": t.name} for t in kept])
    assert ours["filters"] == filtered

    monkeypatch.setattr(PanelSettings, "save", lambda self: None)
    answers = []
    for disabled, group, enabled in _TOGGLES:
        base = dataclasses.replace(PanelSettings(), disabled_builtin_toolsets=list(disabled))
        monkeypatch.setattr(PanelSettings, "load", staticmethod(lambda b=base: b))
        try:
            answers.append(bt.set_builtin_group_enabled(group, enabled))
        except ValueError as e:
            answers.append({"error": str(e)})
    assert ours["toggles"] == answers

    rows = []
    for disabled in _ROWS:
        base = dataclasses.replace(PanelSettings(), disabled_builtin_toolsets=list(disabled))
        monkeypatch.setattr(PanelSettings, "load", staticmethod(lambda b=base: b))
        rows.append(bt.builtin_group_rows())
    assert ours["rows"] == rows
    assert ours["testers"] == [testing.is_tester_conv(SimpleNamespace(ducky_personality=p, when_to_use=w)) for p, w in _TESTERS]

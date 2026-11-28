"""Tool selection and the Ask/Plan gate: both backends send the same floor, call the same
names plan-safe, and refuse or allow the same calls with the same reasons."""

from __future__ import annotations

from types import SimpleNamespace

from backend.agent import toolsets
from backend.agent.toolsets import plan_safe

_TOOLS = ["shutdown", "web_search", "ducky_create_plan", "workspace_write_file", "get_project_info",
          "listener_command", "ducky_call_tool", "web_search", "blender__set_material", "workspace_list_dir"]
_NAMES = ["", " web_fetch ", "ducky_read_tool_spill", "plugin_planner", "destroy_entity", "plugin_wipe",
          "reload_listener", "meshy_balance", "srv__meshy_status", "blender__take_high_res_screenshot",
          "create_prop", "blender__create_prop", "get_ik_rig_info", "find_clear_area", "meshy_rig",
          "foo_rig", "thing_list", "x__model_info", "y__state_status", "blender__apply_modifier",
          "srv__thing_set_value", "z__scene_overview", "discord_read_messages", "discord_list_users",
          "list_things", "validate_mesh", "random_tool", "srv__retarget_preset_info"]
_CATALOG = {
    "workspace_read_file": {}, "workspace_write_file": {}, "ducky_call_tool": {}, "ducky_get_tools": {},
    "ducky_create_plan": {}, "ducky_permission_prompt": {}, "project_memory_get": {}, "workspace_find": {},
    "srv__get_thing": {"annotations": {"readOnlyHint": True, "destructiveHint": False}},
    "srv__get_other": {"annotations": {"readOnlyHint": True}},
    "srv__run_query": {"annotations": {"readOnlyHint": True, "destructiveHint": False}},
    "srv__get_code": {"inputSchema": {"properties": {"source_code": {}}}, "annotations": {"readOnlyHint": True, "destructiveHint": False}},
    "srv__edit_note": {"annotations": {"readOnlyHint": True, "destructiveHint": False}},
}
_CALLS = [
    ["ask", "workspace_read_file", {}, False],
    ["ask", "workspace_write_file", {}, False],
    ["plan", "workspace_write_file", {}, False],
    ["plan", "ducky_create_plan", {}, False],
    ["ask", "ducky_create_plan", {}, False],
    ["agent", "anything", {}, False],
    ["bogus", "workspace_read_file", {}, False],
    ["ask", "nope", {}, False],
    ["ask", "workspace_read_file", [], False],
    ["ask", "ducky_call_tool", {"name": "srv__get_thing", "arguments": {}}, False],
    ["ask", "ducky_call_tool", {"name": "srv__get_thing"}, False],
    ["ask", "ducky_call_tool", {"name": "ducky_get_tools", "arguments": {}}, False],
    ["ask", "ducky_call_tool", {"name": "ducky_call_tool", "arguments": {"name": "x", "arguments": {}}}, False],
    ["ask", "ducky_call_tool", {}, True],
    ["ask", "srv__get_thing", {"code": "1"}, False],
    ["ask", "srv__get_other", {}, False],
    ["ask", "srv__run_query", {}, False],
    ["ask", "srv__get_code", {}, False],
    ["ask", "srv__edit_note", {}, False],
    ["ask", "mcp__uefn__workspace_read_file", {}, False],
    ["ask", "ducky_memory_get", {}, False],
    ["ask", "mcp-x-find", {}, False],
    ["ask", "ducky_permission_prompt", {"tool_name": "Read", "input": {"file": "a"}}, False],
    ["plan", "ducky_permission_prompt", {"tool_name": "workspace_write_file", "input": {}}, False],
    ["ask", "ducky_permission_prompt", {"tool_name": "srv__get_thing", "input": "x"}, False],
]
_HISTORY = [
    {"role": "user", "content": "  first  "},
    {"role": "assistant", "content": "spawn a material", "blocks": [{"name": "ducky_call_tool", "arguments": {"name": "blender_status"}}, "x", {"name": " "}]},
    *({"role": "user", "content": f"turn {n}"} for n in range(9)),
    {"role": "user", "content": ["not text"], "blocks": [{"name": "web_search", "arguments": "bad"}, {"name": "ducky_call_tool", "arguments": {"name": ""}}]},
]


def test_toolsets_match(rust_store, monkeypatch) -> None:
    plugin_plan, plugin_destructive = ["plugin_planner"], ["plugin_wipe"]
    monkeypatch.setattr(plan_safe, "_plugin_declared_plan_tools", lambda: frozenset(plugin_plan))
    monkeypatch.setattr(plan_safe, "_is_destructive_name", lambda n: n in toolsets.DESTRUCTIVE_TOOLS or n in plugin_destructive)
    catalog = {name: SimpleNamespace(**tool) for name, tool in _CATALOG.items()}
    tools = [SimpleNamespace(name=n) for n in _TOOLS]
    status, ours = rust_store.request("/__rs/agent/turn/toolsets", {
        "tools": [{"name": n} for n in _TOOLS], "names": _NAMES, "catalog": _CATALOG, "calls": _CALLS,
        "plugin_plan": plugin_plan, "plugin_destructive": plugin_destructive,
        "user_message": " hello ", "history": _HISTORY,
    })
    assert status == 200
    # Python walks a frozenset, so only the members compare; Rust keeps catalog order.
    assert set(ours.pop("core")) == {t.name for t in toolsets.select_tools(tools)}
    assert set(ours.pop("plan")) == {t.name for t in toolsets.select_tools(tools, plan_only=True)}
    assert sorted(ours.pop("used")) == sorted(toolsets.tools_used_in_history(_HISTORY))
    assert ours == {
        "plan_safe": [plan_safe.is_plan_safe_tool(n) for n in _NAMES],
        "gate": [[plan_safe.mode_tool_block_reason(m, n, a, catalog, discovery=d), plan_safe.mode_permission_answer(m, n, a, catalog)] for m, n, a, d in _CALLS],
        "context": toolsets.selection_context_text(" hello ", history=_HISTORY),
    }

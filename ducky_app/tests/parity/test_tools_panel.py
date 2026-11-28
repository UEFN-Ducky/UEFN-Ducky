"""Panel tools on both backends: the same call on the same plan gives the same reply.

Each call starts from one saved plan, run by Python, then saved again and run by Rust; the
replies and the plans they leave are compared (new step ids and nudge times aside).
"""

from __future__ import annotations

import copy
import json
from typing import Any

import pytest

from .test_tools_core import first_text, project, python_call, rust_call  # noqa: F401 - project is a fixture

CHAT = "c-plan-tools-7c1f3"
PLAN: dict[str, Any] = {
    "id": "plan7c1f3", "kind": "project", "chat_id": CHAT, "title": "Ship it", "overview": "", "body_markdown": "",
    "status": "open",
    "nodes": [
        {"id": "s1", "content": "Build", "status": "in_progress", "kind": "subplan", "body_markdown": "Builds it.", "children": [
            {"id": "a1", "content": "Write the parser", "status": "completed", "kind": "step", "body_markdown": "done", "children": []},
            {"id": "a2", "content": "Write the tests", "status": "in_progress", "kind": "step", "body_markdown": "", "children": []},
        ]},
        {"id": "v1", "content": "Verify the build", "status": "pending", "kind": "step", "body_markdown": "", "children": [],
         "after": ["s1"]},
    ],
}


def _reset() -> None:
    import backend.tools.panel.ducky_panel_plans  # noqa: F401 - registers the plan tools
    from backend.agent.coding_agents import plans
    from backend.tools.panel import ducky_panel

    plans.save_plan(copy.deepcopy(PLAN), ducky_panel._project_root())


def _stored() -> dict[str, Any]:
    from backend.agent.coding_agents import plans
    from backend.tools.panel import ducky_panel

    return plans.load_plan(CHAT, ducky_panel._project_root()) or {}


def _scrub(value: Any, known: set[str]) -> Any:
    """New step, plan and template ids read "new"; nudge and save times are dropped."""
    if isinstance(value, dict):
        return {k: ("new" if k in ("id", "plan_id", "template_id") and isinstance(v, str) and v not in known
                    else _scrub(v, known))
                for k, v in value.items() if k not in ("nudged_at", "updated_at", "created_at", "team_reports")}
    if isinstance(value, list):
        return [_scrub(v, known) for v in value]
    if isinstance(value, str):
        for word in value.split("`"):
            if len(word) == 10 and word.isalnum() and word not in known:
                value = value.replace(word, "new")
        return value
    return value


KNOWN = {"plan7c1f3", CHAT, "s1", "a1", "a2", "v1", "demo-getting-started", "verify-loop"}


def _both(rust: Any, root: Any, name: str, args: dict[str, Any], chat: bool = True) -> dict[str, Any]:
    args = {"chat_id": CHAT, **args} if chat else args
    _reset()
    theirs = json.loads(first_text(python_call(name, args)))
    their_plan = _stored()
    _reset()
    ours = rust_call(rust, root, name, args)
    assert not ours.get("isError"), ours
    ours = json.loads(first_text(ours))
    assert _scrub(ours, KNOWN) == _scrub(theirs, KNOWN), f"{name}({args}):\nrust   {ours}\npython {theirs}"
    assert _scrub(_stored().get("nodes"), KNOWN) == _scrub(their_plan.get("nodes"), KNOWN)
    return theirs


@pytest.mark.parametrize("args", [
    {}, {"outline": True}, {"section": "1.2"}, {"section": "build"}, {"section": "a2"}, {"section": "nope"}, {"pretty": True},
])
def test_get_plan(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_get_plan", args)


@pytest.mark.parametrize("args", [
    {"content": "Fix the lint", "parent_id": "s1", "body_markdown": "**Files:** `a.py`. **Done when:** it passes."},
    {"content": "Top step", "index": 0, "after": ["a1"]},
    {"content": "Under a title", "parent_id": "Build"},
    {"content": "Nowhere", "parent_id": "missing"},
    {"content": "Waits wrong", "after": ["zz"]},
    {"content": "   "},
])
def test_plan_add_node(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_plan_add_node", args)


@pytest.mark.parametrize("args", [
    {"node_id": "a2", "status": "completed", "body_markdown": "tests pass"},
    {"node_id": "v1", "status": "in_progress"},
    {"node_id": "a2", "content": "Write more tests", "after": []},
    {"node_id": "a1", "status": "pending"},
    {"node_id": "a1", "status": "completed", "body_markdown": "done"},
    {"node_id": "s1", "status": "completed"},
    {"node_id": "a2", "assignee": "", "planned_assignee": "some-ducky"},
    {"node_id": "a2", "body_markdown": "x" * 300},
])
def test_plan_update_node(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_plan_update_node", args)


@pytest.mark.parametrize("args", [{"node_id": "a1"}, {"node_id": "s1"}, {"node_id": "zz"}])
def test_plan_delete_node(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_plan_delete_node", args)


@pytest.mark.parametrize("args", [
    {"node_id": "v1", "parent_id": "s1", "index": 0},
    {"node_id": "a2", "index": 0},
    {"node_id": "s1", "parent_id": "a1"},
    {"node_id": "zz", "parent_id": ""},
])
def test_plan_move_node(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_plan_move_node", args)


NEW_NODES = [
    {"content": "Build", "body_markdown": "**Files:** `a.py`.", "children": [{"content": "Parse", "body_markdown": "Do: parse."}]},
    {"content": "Ship it"},
]


@pytest.mark.parametrize("args", [
    {"title": "New plan", "nodes": NEW_NODES},
    {"overview": "Make the  thing\nwork well."},
    {"nodes": NEW_NODES, "full": True},
    {"todos": [{"content": "t1"}, {"content": "t2", "status": "completed"}]},
])
def test_create_plan(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_create_plan", args)


@pytest.mark.parametrize("args", [
    {"title": "Renamed"},
    {"status": "finished", "reason": "no longer needed"},
    {"nodes": NEW_NODES},
    {"todos": [{"id": "a2", "status": "completed"}]},
    {"full": True, "body_markdown": "More words."},
    {"nodes": []},
])
def test_update_plan(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_update_plan", args)


@pytest.mark.parametrize("name,args", [
    ("ducky_list_plan_templates", {}),
    ("ducky_get_plan_template", {"template_id": "verify-loop"}),
    ("ducky_get_plan_template", {"template_id": "nope"}),
    ("ducky_create_plan_template", {"title": "Reusable", "nodes": NEW_NODES}),
    ("ducky_create_plan_template", {"title": ""}),
    ("ducky_update_plan_template", {"template_id": "demo-getting-started", "overview": "Short demo."}),
    ("ducky_update_plan_template", {"template_id": "nope", "title": "x"}),
])
def test_plan_templates(project, rust_store, name, args) -> None:
    _both(rust_store, project, name, args, chat=False)


@pytest.mark.parametrize("args", [{"template_id": "verify-loop"}, {"template_id": "nope"}])
def test_instantiate_plan_template(project, rust_store, args) -> None:
    _both(rust_store, project, "ducky_instantiate_plan_template", args)


def test_list_plans(project, rust_store) -> None:
    _both(rust_store, project, "ducky_list_plans", {}, chat=False)


def test_a_big_new_plan_goes_to_python(project, rust_store) -> None:
    sections = [{"content": f"S{i}", "children": [{"content": "x"}]} for i in range(3)]
    status, reply = rust_store.request("/__rs/tools/call/ducky_create_plan", {
        "args": {"chat_id": CHAT, "nodes": sections}, "identity": {"project_root": str(project)},
    })
    assert status == 200 and reply == {"error": "ducky_create_plan is not a Rust tool"}


def test_a_group_members_completed_tick_goes_to_python(project, rust_store) -> None:
    status, reply = rust_store.request("/__rs/tools/call/ducky_plan_update_node", {
        "args": {"chat_id": CHAT, "node_id": "a2", "status": "completed"},
        "identity": {"project_root": str(project), "conv_id": "m1", "group_id": "g1"},
    })
    assert status == 200 and reply == {"error": "ducky_plan_update_node is not a Rust tool"}

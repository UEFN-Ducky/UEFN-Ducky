"""Panel Task tools: the plan / handoff / verify containers of the active project."""

from __future__ import annotations

from backend.server import mcp
from backend.util.json_util import tool_json


def _project_root() -> str:
    # Looked up on ducky_panel at call time: it owns the helper and tests patch it there.
    from backend.tools.panel import ducky_panel

    return ducky_panel._project_root()


@mcp.tool()
def ducky_list_tasks(pretty: bool = False) -> str:
    """List UEFN-Ducky Tasks (plan/handoff/verify containers) for the active project."""
    from backend.agent.coding_agents.epic import list_tasks

    return tool_json({"tasks": list_tasks(_project_root())}, pretty=pretty)


@mcp.tool()
def ducky_create_task(title: str, goal: str = "", pretty: bool = False) -> str:
    """Create a Task with a goal/spec for Plan → Handoff → Verify workflows."""
    from backend.agent.coding_agents.epic import create_task

    return tool_json(create_task(title, goal=goal, project_root=_project_root()), pretty=pretty)


@mcp.tool()
def ducky_add_task_phase(task_id: str, title: str, plan: str = "", pretty: bool = False) -> str:
    """Add a phase (with optional detailed plan) to a Task."""
    from backend.agent.coding_agents.epic import add_phase

    return tool_json(add_phase(task_id, title, plan=plan, project_root=_project_root()), pretty=pretty)


@mcp.tool()
def ducky_task_handoff(task_id: str, phase_id: str = "", pretty: bool = False) -> str:
    """Build a handoff prompt for a Task phase (pass to ducky_spawn_chat / coding agents)."""
    from backend.agent.coding_agents.epic import build_handoff_prompt

    return tool_json(
        {"ok": True, "prompt": build_handoff_prompt(task_id, phase_id=phase_id, project_root=_project_root())},
        pretty=pretty,
    )


@mcp.tool()
def ducky_verify_task(
    task_id: str,
    implementation_summary: str,
    phase_id: str = "",
    pretty: bool = False,
) -> str:
    """Verify an implementation summary against the Task/phase plan; writes a review artifact."""
    from backend.agent.coding_agents.epic import verify_against_plan

    return tool_json(
        verify_against_plan(
            task_id,
            phase_id=phase_id,
            implementation_summary=implementation_summary,
            project_root=_project_root(),
        ),
        pretty=pretty,
    )

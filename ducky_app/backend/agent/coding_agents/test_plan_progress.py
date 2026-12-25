"""Progress counts real steps only: no titles, and no cancelled step."""
import pytest
from backend.agent.coding_agents import plans
from backend.agent.coding_agents.test_plan_assignment import team  # noqa: F401  (fixture)


@pytest.mark.parametrize("legacy", [False, True])
def test_progress_excludes_cancelled_steps(legacy):
    nodes = [{"id": str(i), "content": str(i), "status": status} for i, status in
             enumerate(["completed", "cancelled", "pending", "in_progress"])]
    plan = {"todos": nodes} if legacy else {"nodes": [dict(nodes[0], children=nodes[1:])]}
    # An old plan's todos are all steps; in the tree the first node is a title.
    done = 1 if legacy else 0
    assert plans.todo_progress(plan) == {
        "total": 2 + done, "completed": done, "cancelled": 1, "pending": 1, "in_progress": 1,
    }


def test_only_real_steps_count(monkeypatch):
    # The same plan is counted in tree.rs and planOutlineNav.test.ts.
    from backend.agent.coding_agents import session_refresh
    from backend.agent.coding_agents.team_plan_events import progress_line

    def step(sid, status):
        return {"id": sid, "content": sid.upper(), "status": status, "children": []}

    plan = {"nodes": [
        {"id": "t1", "content": "First", "status": "completed", "children": [step("a", "completed"), step("b", "cancelled")]},
        {"id": "t2", "content": "Second", "status": "in_progress",
         "children": [step("c", "completed"), step("d", "in_progress"), step("e", "pending")]},
    ]}
    assert plans.todo_progress(plan) == {"total": 4, "completed": 2, "cancelled": 1, "pending": 1, "in_progress": 1}
    one = plans.todo_progress({"nodes": [plan["nodes"][0]["children"][0]]})
    assert (one["completed"], one["total"]) == (1, 1)
    assert progress_line(plan["nodes"][0]) == "All 1 steps done"
    assert progress_line(plan["nodes"][1]) == "Progress: 1/3 steps (33%) · next: D"
    assert progress_line(step("x", "cancelled")) == "Every step was cancelled"
    monkeypatch.setattr(plans, "load_plan", lambda conv_id: plan)
    assert session_refresh._plan_outline("c") == [
        "2 of 4 steps done. Open steps:", "- 2.2 in_progress: D", "- 2.3 pending: E"]


@pytest.mark.parametrize("plan,cancelled", [(None, 0), ({"nodes": []}, 0),
    ({"nodes": [{"status": "cancelled"}]}, 1)])
def test_no_active_steps_has_zero_total(plan, cancelled):
    assert plans.todo_progress(plan) == {
        "total": 0, "completed": 0, "cancelled": cancelled, "pending": 0, "in_progress": 0,
    }


def test_group_and_member_views_share_completed_denominator(team):
    plans.update_node("coord", "a", assignee="group-a", project_root=team)
    plans.update_node("coord", "a2", status="cancelled", project_root=team)
    plans.update_node("coord", "a1", status="completed", project_root=team)
    for chat in ("group-a", "builder"):
        view = plans.assigned_plan_view(chat, project_root=team)
        assert plans.todo_progress(view) == {
            "total": 1, "completed": 1, "cancelled": 1, "pending": 0, "in_progress": 0,
        }
    progress = plans.todo_progress(plans.load_plan("coord", team))
    assert progress["total"] == 2 and progress["completed"] == 1

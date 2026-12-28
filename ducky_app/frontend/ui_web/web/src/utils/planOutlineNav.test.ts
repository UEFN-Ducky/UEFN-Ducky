import { describe, expect, it } from "vitest";
import type { ChatPlan, PlanNode } from "../types/panel";
import { findNodePath, planAtFocus, progressForNodes } from "./planOutlineNav";

const nodes: PlanNode[] = [
  {
    id: "a",
    content: "Combat",
    status: "pending",
    children: [
      {
        id: "a1",
        content: "Damage",
        status: "completed",
        children: [{ id: "a1a", content: "Knockback", status: "pending", children: [] }],
      },
    ],
  },
  { id: "b", content: "Arena", status: "pending", children: [] },
];

const plan: ChatPlan = {
  id: "p1",
  chat_id: "c1",
  title: "Arena Duel",
  overview: "Fight",
  body_markdown: "# Body",
  nodes,
  todos: [],
};

describe("findNodePath", () => {
  it("returns path to nested node", () => {
    expect(findNodePath(nodes, "a1a")?.map((n) => n.id)).toEqual(["a", "a1", "a1a"]);
  });
});

describe("planAtFocus", () => {
  it("roots the view at a subplan", () => {
    const view = planAtFocus(plan, "a");
    expect(view.title).toBe("Combat");
    expect(view.nodes?.map((n) => n.id)).toEqual(["a1"]);
    expect(view.overview).toBe("");
  });
});

describe("progressForNodes", () => {
  it("counts the steps of the whole subtree, never the titles", () => {
    const p = progressForNodes(nodes);
    expect(p.total).toBe(2);
    expect(p.completed).toBe(0);
  });

  // The same plan is counted in tree.rs and test_plan_progress.py.
  it("counts 4 of a plan with 2 titles and 5 steps, 1 of them cancelled", () => {
    const step = (id: string, status: PlanNode["status"]): PlanNode => ({ id, content: id, status, children: [] });
    const two: PlanNode[] = [
      { id: "t1", content: "First", status: "completed", children: [step("a", "completed"), step("b", "cancelled")] },
      { id: "t2", content: "Second", status: "in_progress",
        children: [step("c", "completed"), step("d", "in_progress"), step("e", "pending")] },
    ];
    expect(progressForNodes(two)).toEqual({ total: 4, completed: 2, cancelled: 1, in_progress: 1, pending: 1 });
    expect(progressForNodes([step("a", "completed")])).toMatchObject({ total: 1, completed: 1 });
  });
});

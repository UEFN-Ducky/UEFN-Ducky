import { beforeEach, describe, expect, it, vi } from "vitest";

const h = vi.hoisted(() => ({ suggestion: null as unknown, opened: [] as unknown[] }));
vi.mock("../hooks/usePanelApi", () => ({
  getApi: () => ({ swarm_suggest: async () => ({ ok: true, suggestion: h.suggestion }) }),
  isRemote: () => false,
}));
vi.mock("../navigation/openPlanTab", () => ({ requestOpenPlanTab: (req: unknown) => h.opened.push(req) }));

import { commandsForScope, matchSlashCommand, type SlashCommandContext } from "./slashCommands";

function run(text: string) {
  const sent: string[] = [];
  const reports: string[] = [];
  const hit = matchSlashCommand(text, commandsForScope({ codingAgent: "claude_code", isGroup: false }))!;
  const ctx = {
    chatId: "lead", argument: hit.argument, setAgentMode: () => {}, openModelPicker: () => {},
    captureSnip: () => {}, showHelp: () => {}, send: (t: string) => sent.push(t), report: (m: string) => reports.push(m),
  } satisfies SlashCommandContext;
  return { done: Promise.resolve(hit.command.run(ctx)), sent, reports };
}

describe("/swarm", () => {
  beforeEach(() => {
    h.suggestion = null;
    h.opened = [];
  });

  it("is offered in a solo chat's command list", () => {
    expect(commandsForScope({ codingAgent: "", isGroup: false }).map((c) => c.name)).toContain("swarm");
  });

  it("alone opens the plan's swarm card", async () => {
    h.suggestion = { seats: [{}, {}] };
    const r = run("/swarm");
    await r.done;
    expect(h.opened).toEqual([{ chatId: "lead", swarm: true }]);
    expect(r.sent).toEqual([]);
  });

  it("alone with no plan to swarm says how to start one", async () => {
    const r = run("/swarm");
    await r.done;
    expect(h.opened).toEqual([]);
    expect(r.reports[0]).toContain("/swarm <goal>");
  });

  it("with a goal asks the ducky to swarm the plan from its sub plans", async () => {
    const r = run("/swarm ship the shop");
    await r.done;
    expect(r.sent).toHaveLength(1);
    expect(r.sent[0]).toContain("from_plan=true");
    expect(r.sent[0]).toContain("Goal: ship the shop");
  });

  it("with a goal asks for the schedule review before the build", async () => {
    // Dec 13 2026: a lead's hand-made review (file owners, interfaces first, tests last, the
    // longest chain cut) is what every /swarm does now.
    const r = run("/swarm ship the shop");
    await r.done;
    for (const part of ["one owner per file", '"Split:"', '"Hand-off:"', "longest chain", "one last phase", "`schedule`", "only then confirm"]) {
      expect(r.sent[0]).toContain(part);
    }
  });
});

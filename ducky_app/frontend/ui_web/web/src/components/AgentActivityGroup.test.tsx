// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../showme/ShowMeService", async (original) => ({
  ...(await original<typeof import("../showme/ShowMeService")>()),
  playShowMe: vi.fn(async () => ({ ok: true, shown: true, missing: false, target: "x" })),
}));

import { playShowMe } from "../showme/ShowMeService";
import type { ChatMessage } from "../types/panel";
import type { ActivityItem } from "../utils/chatMessageGroups";
import { AgentActivityGroup } from "./AgentActivityGroup";

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

const tool = (id: string, name: string, args: Record<string, unknown>, status = "success"): ActivityItem => {
  const intent = { role: "tool", content: "", tool: { name, arguments: args, status: "pending" } } as unknown as ChatMessage;
  const result = { role: status === "success" ? "success" : "error", content: "", tool: { name, arguments: args, status, result: "{}" } } as unknown as ChatMessage;
  return { kind: "tool", id, intent, result };
};

describe("Show me in a folded thought group", () => {
  it("keeps a Show me button visible without unfolding, also for a coding agent's wrapped call", async () => {
    const items: ActivityItem[] = [
      { kind: "thinking", id: "t1", text: "Looking for audio settings", isStreaming: false } as unknown as ActivityItem,
      tool("a", "ducky_ui_list_targets", { route: "settings" }),
      tool("b", "CallMcpTool", { toolName: "mcp__uefn__ducky_ui_show", args: { target: "settings.tab.audio", navigate: "settings.audio", title: "Audio settings", body: "Mic and speakers." } }),
    ];
    render(<AgentActivityGroup items={items} />);
    expect(screen.getByRole("button", { name: /Looking for audio settings · 2 tools/ }).getAttribute("aria-expanded")).toBe("false");
    const button = screen.getByRole("button", { name: "Show me: Audio settings" });
    fireEvent.click(button);
    await waitFor(() => expect(playShowMe).toHaveBeenCalledWith(expect.objectContaining({ target: "settings.tab.audio", navigate: "settings.audio" })));
  });

  it("shows no button for other tools or a Show me still running", () => {
    render(<AgentActivityGroup items={[tool("a", "web_search", { q: "x" }), { ...tool("b", "ducky_ui_show", { target: "a.b", title: "Later" }), result: null } as ActivityItem]} />);
    expect(screen.queryByRole("group", { name: "Show me" })).toBeNull();
  });
});


describe("a folded group's title", () => {
  const thought = (text: string): ActivityItem => ({ kind: "thinking", id: "th", text });
  const label = () => document.querySelector(".agent-activity-group-label")?.textContent ?? "";

  it("is its thought's first line, then the tool count", () => {
    render(<AgentActivityGroup items={[thought("I'm checking the save query.\nMore text"), tool("a", "Read", {}), tool("b", "Grep", {})]} />);
    expect(label()).toBe("I'm checking the save query. · 2 tools");
  });

  it("drops the markdown marks and keeps code as written", () => {
    render(<AgentActivityGroup items={[thought("\n- **Now** `upsert_run_message` in _both_ stores, `src/**/*.rs`\nthen the tests"), tool("a", "Read", {})]} />);
    expect(label()).toBe("Now upsert_run_message in both stores, src/**/*.rs · 1 tool");
  });

  it("cuts a long first line at 80 characters", () => {
    render(<AgentActivityGroup items={[thought("word ".repeat(40)), tool("a", "Read", {})]} />);
    const title = label().replace(" · 1 tool", "");
    expect(title.length).toBeLessThanOrEqual(80);
    expect(title.endsWith("word…")).toBe(true);
  });

  it("keeps the old label for a group with no thought, a live group, and a thought with no words", () => {
    render(<AgentActivityGroup items={[tool("a", "Read", {}), tool("b", "Grep", {})]} />);
    expect(label()).toBe("2 tools");
    cleanup();
    const running = { ...tool("b", "Grep", {}), result: null } as ActivityItem;
    render(<AgentActivityGroup items={[thought("Reading the store"), tool("a", "Read", {}), running]} />);
    expect(label()).toBe("Running tools… 1/2");
    cleanup();
    render(<AgentActivityGroup items={[thought("**\n"), tool("a", "Read", {})]} />);
    expect(label()).toBe("Thought process · 1 tool");
  });
});

it("uses terminal intent status even without a separate result and omits tool Stop controls", () => {
  const item = tool("terminal", "Read", {});
  if (item.kind !== "tool") throw new Error("expected tool");
  item.result = null;
  item.intent.tool!.status = "cancelled";
  render(<AgentActivityGroup items={[item]} />);
  expect(screen.queryByText(/Running tools/)).toBeNull();
  expect(screen.queryByRole("button", { name: /Stop/ })).toBeNull();
});

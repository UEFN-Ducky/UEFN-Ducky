// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../showme/ShowMeService", async (original) => ({
  ...(await original<typeof import("../showme/ShowMeService")>()),
  playShowMe: vi.fn(async () => ({ ok: true, shown: true, missing: false, target: "x" })),
}));

import { playShowMe } from "../showme/ShowMeService";
import { ChatCollapseScopeProvider } from "../hooks/useChatCollapseState";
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
    expect(screen.getByRole("button", { name: /^Looking for audio settings/ }).getAttribute("aria-expanded")).toBe("false");
    const button = screen.getByRole("button", { name: "Show me: Audio settings" });
    fireEvent.click(button);
    await waitFor(() => expect(playShowMe).toHaveBeenCalledWith(expect.objectContaining({ target: "settings.tab.audio", navigate: "settings.audio" })));
  });

  it("shows no button for other tools or a Show me still running", () => {
    render(<AgentActivityGroup items={[tool("a", "web_search", { q: "x" }), { ...tool("b", "ducky_ui_show", { target: "a.b", title: "Later" }), result: null } as ActivityItem]} />);
    expect(screen.queryByRole("group", { name: "Show me" })).toBeNull();
  });
});


describe("a group's title", () => {
  const thought = (text: string): ActivityItem => ({ kind: "thinking", id: "th", text });
  const label = () => document.querySelector(".agent-activity-group-label")?.textContent ?? "";
  const counts = () => Array.from(document.querySelectorAll(".agent-activity-group-meta"), (n) => n.textContent);

  it("is its thought's first line; the tool count shows once, on the right, folded or open", () => {
    render(
      <ChatCollapseScopeProvider scope="title-count">
        <AgentActivityGroup items={[thought("I'm checking the save query.\nMore text"), tool("a", "Read", {}), tool("b", "Grep", {})]} />
      </ChatCollapseScopeProvider>,
    );
    expect(label()).toBe("I'm checking the save query.");
    expect(counts()).toEqual(["2"]);
    const meta = document.querySelector(".agent-activity-group-meta");
    expect(document.querySelector(".agent-activity-group-label")?.nextElementSibling).toBe(meta);
    fireEvent.click(screen.getByRole("button", { name: /^I'm checking the save query/ }));
    expect(counts()).toEqual(["2"]);
  });

  it("drops the markdown marks and keeps code as written", () => {
    render(<AgentActivityGroup items={[thought("\n- **Now** `upsert_run_message` in _both_ stores, `src/**/*.rs`\nthen the tests"), tool("a", "Read", {})]} />);
    expect(label()).toBe("Now upsert_run_message in both stores, src/**/*.rs");
  });

  it("shows a long first line whole", () => {
    const long = `${"I'm writing the saves.py cache so each checkpoint only counts the in-flight row, ".repeat(3)}and reuses the rest.`;
    render(<AgentActivityGroup items={[thought(long), tool("a", "Read", {}), tool("b", "Grep", {}), tool("c", "Bash", {})]} />);
    expect(long.length).toBeGreaterThan(200);
    expect(label()).toBe(long);
    expect(counts()).toEqual(["3"]);
  });

  it("with no thought says what its first tool did, never a bare tool count", () => {
    render(<AgentActivityGroup items={[tool("a", "workspace_read_file", { path: "C:/r/ducky_app/chats/saves.py" }), tool("b", "Grep", { pattern: "x" })]} />);
    expect(label()).toBe("Read file · saves.py");
    expect(counts()).toEqual(["2"]);
    cleanup();
    render(<AgentActivityGroup items={[thought("**\n"), { ...tool("a", "workspace_read_file", { path: "a/b.ts" }), result: null } as ActivityItem]} />);
    expect(label()).toBe("Reading b.ts");
  });

  it("keeps the thought's words while its tools run; a thought still streaming reads Thinking…", () => {
    const running = { ...tool("b", "Grep", {}), result: null } as ActivityItem;
    render(<AgentActivityGroup items={[thought("Reading the store"), tool("a", "Read", {}), running]} />);
    expect(label()).toBe("Reading the store");
    expect(counts()).toEqual(["2"]);
    cleanup();
    render(<AgentActivityGroup items={[{ kind: "thinking", id: "stream", text: "Pondering the cache", isStreaming: true, startedAt: Date.now() }]} />);
    expect(label()).toBe("Thinking…");
    expect(counts()).toEqual([]);
    expect(document.querySelector(".agent-activity-group-live-thought")?.textContent).toContain("Pondering the cache");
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

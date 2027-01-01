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

describe("Show me in a thought group", () => {
  it("shows the Show me button inside the opened group, also for a coding agent's wrapped call", async () => {
    const items: ActivityItem[] = [
      { kind: "thinking", id: "t1", text: "Looking for audio settings", isStreaming: false } as unknown as ActivityItem,
      tool("a", "ducky_ui_list_targets", { route: "settings" }),
      tool("b", "CallMcpTool", { toolName: "mcp__uefn__ducky_ui_show", args: { target: "settings.tab.audio", navigate: "settings.audio", title: "Audio settings", body: "Mic and speakers." } }),
    ];
    render(<AgentActivityGroup items={items} />);
    const header = document.querySelector<HTMLButtonElement>(".agent-activity-group-header")!;
    expect(header.getAttribute("aria-expanded")).toBe("false");
    expect(screen.queryByRole("button", { name: "Show me: Audio settings" })).toBeNull();
    fireEvent.click(header);
    fireEvent.click(screen.getByRole("group", { name: "Show me" }).querySelector("button")!);
    await waitFor(() => expect(playShowMe).toHaveBeenCalledWith(expect.objectContaining({ target: "settings.tab.audio", navigate: "settings.audio" })));
  });

  it("shows no button for other tools or a Show me still running", () => {
    render(<AgentActivityGroup items={[tool("a", "web_search", { q: "x" }), { ...tool("b", "ducky_ui_show", { target: "a.b", title: "Later" }), result: null } as ActivityItem]} />);
    fireEvent.click(document.querySelector(".agent-activity-group-header")!);
    expect(screen.queryByRole("group", { name: "Show me" })).toBeNull();
  });
});

describe("opening what a tool worked on", () => {
  const openGroup = () => fireEvent.click(document.querySelector(".agent-activity-group-header")!);

  it("one tool: one press shows it, and Open brings up its file at the line read", () => {
    const onOpenFile = vi.fn();
    render(
      <ChatCollapseScopeProvider scope="one-tool">
        <AgentActivityGroup items={[tool("a", "Read", { file_path: "C:/box/web/uwindow.js", offset: 40, limit: 20 })]} onOpenFile={onOpenFile} />
      </ChatCollapseScopeProvider>,
    );
    openGroup();
    expect(document.querySelector(".tool-execution-card-toggle")?.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(screen.getByRole("button", { name: "Open uwindow.js in a tab" }));
    expect(onOpenFile).toHaveBeenCalledWith("C:/box/web/uwindow.js", "uwindow.js", { line: 40 });
  });

  it("several tools stay folded rows, and a read that failed or a deleted file has nothing to open", () => {
    render(
      <ChatCollapseScopeProvider scope="two-tools">
        <AgentActivityGroup
          items={[tool("a", "Read", { file_path: "C:/a.ts" }, "error"), tool("b", "workspace_delete_file", { path: "b.ts" })]}
          onOpenFile={vi.fn()}
        />
      </ChatCollapseScopeProvider>,
    );
    openGroup();
    const rows = [...document.querySelectorAll(".tool-execution-card-toggle")];
    expect(rows.map((row) => row.getAttribute("aria-expanded"))).toEqual(["false", "false"]);
    expect(screen.queryByRole("button", { name: /in a tab/ })).toBeNull();
  });

  it("a read of several files lists each as a link", () => {
    const onOpenFile = vi.fn();
    render(
      <ChatCollapseScopeProvider scope="many-files">
        <AgentActivityGroup items={[tool("a", "mcp__uefn__workspace_read_files", { paths: ["C:/r/a.ts", "C:/r/b.ts"] })]} onOpenFile={onOpenFile} />
      </ChatCollapseScopeProvider>,
    );
    openGroup();
    fireEvent.click(screen.getByRole("button", { name: "b.ts" }));
    expect(onOpenFile).toHaveBeenCalledWith("abs:C:/r/b.ts", "b.ts", undefined);
  });
});

describe("a step reads like talk", () => {
  const thought = (text: string): ActivityItem => ({ kind: "thinking", id: "th", text });
  const said = () => document.querySelector(".agent-activity-group-said")?.textContent ?? "";
  const label = () => document.querySelector(".agent-activity-group-label")?.textContent ?? "";
  const stats = () => document.querySelector(".agent-activity-group-stats")?.textContent ?? "";

  it("says the thought's first sentence as a chat line; the small row names the tools and their count", () => {
    render(
      <ChatCollapseScopeProvider scope="said-row">
        <AgentActivityGroup items={[thought("I'm checking the save query. Then the cache.\nMore text"), tool("a", "Read", {}), tool("b", "Grep", {})]} />
      </ChatCollapseScopeProvider>,
    );
    expect(said()).toBe("I'm checking the save query.");
    expect(label()).toMatch(/\+1 more$/);
    expect(stats()).toBe("2 tools");
  });

  it("opening the row shows the whole thought, then the tools", () => {
    render(<AgentActivityGroup items={[thought("I'm checking the save query. Then `the_cache`."), tool("a", "workspace_read_file", { path: "a/b.ts" })]} />);
    fireEvent.click(document.querySelector(".agent-activity-group-header")!);
    const body = document.querySelector(".agent-activity-group-body")!;
    expect(body.querySelector(".agent-activity-step-thought")?.textContent).toBe("I'm checking the save query. Then the_cache.");
    expect(body.querySelector("code.thought-inline-code")?.textContent).toBe("the_cache");
    expect(body.querySelector(".tool-execution-card-toggle-detail")?.textContent).toBe("b.ts");
  });

  it("gives every said line its own speaker", () => {
    render(<AgentActivityGroup items={[thought("Reading the store."), tool("a", "Read", {})]} />);
    expect(document.querySelector(".agent-activity-group-said .message-bubble-voice-actions")).not.toBeNull();
  });

  it("a lone one-sentence thought is just the line, with nothing to open", () => {
    render(<AgentActivityGroup items={[thought("Wrapping up now.")]} />);
    expect(said()).toBe("Wrapping up now.");
    expect(document.querySelector(".agent-activity-group-header")).toBeNull();
  });

  it("with no thought says what its first tool did, never a bare tool count", () => {
    render(<AgentActivityGroup items={[tool("a", "workspace_read_file", { path: "C:/r/ducky_app/chats/saves.py" }), tool("b", "Grep", { pattern: "x" })]} />);
    expect(said()).toBe("");
    expect(label()).toBe("Read file · saves.py +1 more");
    expect(stats()).toBe("2 tools");
    cleanup();
    render(<AgentActivityGroup items={[thought("**\n"), { ...tool("a", "workspace_read_file", { path: "a/b.ts" }), result: null } as ActivityItem]} />);
    expect(said()).toBe("");
    expect(label()).toBe("Reading b.ts");
  });

  it("a thought before the answer to the person's message never speaks, live or done; it opens like any other", () => {
    const quiet: ActivityItem = { kind: "thinking", id: "th", text: "The user asks for an ETA, so I count.", quiet: true };
    const draw = (scope: string, items: ActivityItem[]) =>
      render(<ChatCollapseScopeProvider scope={scope}><AgentActivityGroup items={items} /></ChatCollapseScopeProvider>);
    draw("quiet-done", [quiet, tool("a", "Read", {})]);
    expect(said()).toBe("");
    expect(document.body.textContent).not.toContain("The user asks");
    expect(document.querySelector(".agent-activity-group--quiet")).not.toBeNull();
    fireEvent.click(document.querySelector(".agent-activity-group-header")!);
    expect(document.querySelector(".agent-activity-step-thought")?.textContent).toBe("The user asks for an ETA, so I count.");
    cleanup();
    draw("quiet-live", [{ ...quiet, id: "live", isStreaming: true, startedAt: Date.now() } as ActivityItem]);
    expect(label()).toBe("Thinking…");
    expect(document.body.textContent).not.toContain("The user asks");
  });

  it("a thought still streaming shows as its line while the row reads Thinking…", () => {
    render(<AgentActivityGroup items={[{ kind: "thinking", id: "stream", text: "Pondering the cache", isStreaming: true, startedAt: Date.now() }]} />);
    expect(said()).toBe("Pondering the cache");
    expect(label()).toBe("Thinking…");
    expect(document.querySelector(".agent-activity-group-said .message-bubble-voice-actions")).toBeNull();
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

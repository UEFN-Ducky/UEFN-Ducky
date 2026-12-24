// @vitest-environment jsdom
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { AgentEvent, QuickHelperDto } from "../types/panel";

const fake = vi.hoisted(() => ({
  list: vi.fn(async (): Promise<Record<string, unknown[]>> => ({})),
  stop: vi.fn(async () => ({ ok: true })),
  openChat: vi.fn(() => true),
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => ({ list_helpers: fake.list, stop_helper: fake.stop }), isRemote: () => false }));
vi.mock("../navigation/openChatReference", () => ({ requestOpenChatTab: fake.openChat }));
vi.mock("./rich-content/RichContentRenderer", () => ({ RichContentRenderer: ({ text }: { text: string }) => <div>{text}</div> }));

import { resetQuickHelpersForTests } from "../hooks/quickHelpers";
import { pendingAgentEventCount, pushLocalAgentEvent, stopAgentEventPoll } from "../hooks/useAgentEventBus";
import { helperModel, helperNow, helperStep, QuickHelperCard, QuickHelpersButton } from "./QuickHelpers";

const helper = (id: string, over: Partial<QuickHelperDto> = {}): QuickHelperDto => ({
  id, call_id: `c-${id}`, task: `Look for ${id}`, state: "working", started: Date.now() / 1000 - 24, steps: 0, tokens: 0, ...over,
});
/** Over the page's real event bus (listening on the panel's, the count never showed), which delivers per frame. */
const push = (event: Partial<AgentEvent>) => act(async () => {
  pushLocalAgentEvent(event as AgentEvent);
  await vi.waitFor(() => expect(pendingAgentEventCount()).toBe(0), { interval: 5 });
});
const tell = (chat: string, row: QuickHelperDto) => push({ type: "helper", conv_id: chat, helper: row });
const turnEnds = (chat: string) => push({ type: "agent_stopped", conv_id: chat });
const count = () => screen.queryByTestId("quick-helpers-count")?.textContent ?? null;

beforeEach(() => {
  vi.stubGlobal("fetch", () => new Promise(() => undefined)); // the bus polls the backend
  resetQuickHelpersForTests();
  fake.list.mockResolvedValue({});
  vi.clearAllMocks();
});
afterEach(() => {
  cleanup();
  stopAgentEventPoll();
  vi.unstubAllGlobals();
});

describe("how many quick helpers work", () => {
  it("shows nothing without one, counts them while they work, and leaves with the turn", async () => {
    render(<QuickHelpersButton chats="a" />);
    expect(count()).toBeNull();
    await tell("a", helper("h1"));
    expect(count()).toBe("1 helper");
    await tell("a", helper("h2"));
    await tell("other", helper("h9"));
    expect(count()).toBe("2 helpers");
    await tell("a", helper("h1", { state: "done", seconds: 31 }));
    expect(count()).toBe("1 helper");
    await tell("a", helper("h2", { state: "stopped" }));
    expect(count()).toBe("2 helpers done");
    await turnEnds("other");
    expect(count()).toBe("2 helpers done");
    await turnEnds("a");
    expect(count()).toBeNull();
  });

  it("hears of them over the page's event poll", async () => {
    const batch = { cursor: 1, head: 0, events: [{ type: "helper", conv_id: "a", helper: helper("h1") }] };
    const poll = vi.fn(() => new Promise(() => undefined)).mockResolvedValueOnce({ ok: true, json: async () => batch });
    vi.stubGlobal("fetch", poll);
    render(<QuickHelpersButton chats="a" />);
    await waitFor(() => expect(count()).toBe("1 helper"));
  });

  it("a page opened later asks who works", async () => {
    fake.list.mockResolvedValue({ a: [helper("h1"), helper("h2")] });
    render(<QuickHelpersButton chats="a" />);
    await waitFor(() => expect(count()).toBe("2 helpers"));
  });

  it("a Duckies row shows only the number, for all of a group's chats, and only while one works", async () => {
    const pressRow = vi.fn();
    render(<div onClick={pressRow}><QuickHelpersButton chats={new Set(["a", "b"])} row nameOf={(id) => `Chat ${id}`} /></div>);
    await tell("a", helper("h1"));
    await tell("b", helper("h2"));
    expect(count()).toBe("2");
    fireEvent.click(screen.getByRole("button"));
    expect(pressRow).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Chat b" }));
    expect(fake.openChat).toHaveBeenCalledWith("b", "Chat b");
    cleanup();
    render(<QuickHelpersButton chats="a" row />);
    await tell("a", helper("h1", { state: "done" }));
    expect(count()).toBeNull();
  });
});

describe("the cards", () => {
  it("say what each one does, working ones first, and stop the right one", async () => {
    render(<QuickHelpersButton chats="a" />);
    await tell("a", helper("h1", { state: "done", seconds: 31, steps: 6, tokens: 12_400, model: "claude-haiku-5-5" }));
    await tell("a", helper("h2", { now: { tool: "workspace_read_file", arguments: { path: "src/terminals/manager.rs" } }, steps: 1, tokens: 2200 }));
    fireEvent.click(screen.getByRole("button"));
    const menu = screen.getByRole("dialog", { name: "Quick helpers" });
    expect(menu.textContent).toContain("1 working · 1 done · 14.6K tokens");
    const cards = within(menu).getAllByTestId("quick-helper");
    expect(cards.map((card) => card.className)).toEqual(["quick-helper is-working", "quick-helper is-done"]);
    expect(cards[0].textContent).toContain("Look for h2");
    expect(cards[0].textContent).toContain("Reading manager.rs");
    expect(cards[0].textContent).toMatch(/2[45]s/);
    expect(cards[1].textContent).toContain("Haiku 5.5 · 6 steps · 12.4K tokens");
    expect(within(cards[1]).queryByText("Stop")).toBeNull();
    fireEvent.click(within(cards[0]).getByText("Stop"));
    expect(fake.stop).toHaveBeenCalledWith("a", "h2");
    expect(within(cards[0]).getByText("Stopping")).toBeTruthy();
    fireEvent.keyDown(document, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("Stop all stops every working one; a Stop that came too late can be pressed again", async () => {
    render(<QuickHelpersButton chats="a" />);
    for (const id of ["h1", "h2", "h3"]) await tell("a", helper(id, id === "h3" ? { state: "done" } : {}));
    fireEvent.click(screen.getByRole("button"));
    fireEvent.click(screen.getByText("Stop all"));
    expect(fake.stop.mock.calls).toEqual([["a", "h1"], ["a", "h2"]]);
    fake.stop.mockResolvedValueOnce({ ok: false });
    fireEvent.click(screen.getAllByText("Stop")[0]);
    await waitFor(() => expect(screen.queryByText("Stopping")).toBeNull());
  });

  it("opens to the question, the last steps and the answer", () => {
    const trail = [{ tool: "workspace_search", arguments: { pattern: "request_stop", path: "src" } }, { tool: "web_fetch", arguments: { url: "https://example.com/a" } }];
    render(<QuickHelperCard chatId="a" inChat helper={helper("h1", { state: "partial", prompt: "Where is Stop handled?", steps: 12, trail, answer: "In adapter.py:1481." })} />);
    expect(screen.queryByText("Where is Stop handled?")).toBeNull();
    expect(screen.getByText("Reached its step limit and answered with what it had")).toBeTruthy();
    fireEvent.click(screen.getByRole("button"));
    for (const text of ["Where is Stop handled?", "Last 2 of 12 steps", "In adapter.py:1481."]) expect(screen.getByText(text)).toBeTruthy();
    expect(screen.getAllByRole("listitem").map((step) => step.textContent)).toEqual(['Searching for "request_stop" in src', "Reading example.com"]);
  });

  it("says each step in plain words, one it does not know too", () => {
    const says = (tool: string, args?: Record<string, unknown>) => helperStep({ tool, arguments: args });
    expect(says("workspace_git", { command: "log", args: ["--oneline", "-20"] })).toBe("Checking git log --oneline -20");
    expect(says("skill_read_subskill", { pack: "ducky", subskill: "quick_helpers" })).toBe("Reading the skill ducky / quick_helpers");
    expect(says("web_search", { query: "stream json" })).toBe('Searching the web for "stream json"');
    expect(says("workspace_read_files", { paths: ["src/a.ts", "src/b.ts"] })).toBe("Reading a.ts +1 more");
    expect(says("some_new_reader")).toBe("some new reader");
  });

  it("a helper whose turn is over is not working any more, whatever it said last", () => {
    render(<QuickHelperCard chatId="a" inChat ended helper={helper("h1")} />);
    expect(screen.getByText("Stopped")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Stop" })).toBeNull();
  });

  it("names the model and the state in plain words", () => {
    expect([helperModel("claude-haiku-5-5"), helperModel("claude-opus-6"), helperModel("gpt-x"), helperModel()]).toEqual(["Haiku 5.5", "Opus 6", "gpt-x", ""]);
    expect([helperNow(helper("h")), helperNow(helper("h", { state: "failed" }))]).toEqual(["Getting started", "Failed"]);
  });
});

describe("quick-helpers.css", () => {
  const style = (name: string) => readFileSync(join(__dirname, "..", "theme", "styles", name), "utf8");
  const [css, critical] = [style("quick-helpers.css"), style("critical.css")];

  it("uses Appearance variables only, and ones that exist", () => {
    expect(css).not.toMatch(/#[0-9a-fA-F]{3,8}\b|\brgba?\(|\bhsla?\(/);
    const used = [...new Set([...css.matchAll(/var\((--[\w-]+)/g)].map((m) => m[1]))];
    expect(used.length).toBeGreaterThan(8);
    expect(used.filter((name) => !critical.includes(`${name}:`))).toEqual([]);
  });

  it("fits a phone", () => {
    expect(css).toMatch(/\.quick-helpers-menu \{[^}]*max-width:\s*calc\(100vw - 16px\)/);
  });
});

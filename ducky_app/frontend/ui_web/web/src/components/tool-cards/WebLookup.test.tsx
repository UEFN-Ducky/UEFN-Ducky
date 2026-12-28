// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const api = vi.hoisted(() => ({ load_tool_result: vi.fn(), browser_pane_command: vi.fn(), plugin_call: vi.fn(), open_external_url: vi.fn() }));
vi.mock("../../hooks/usePanelApi", async (original) => ({
  ...(await original<typeof import("../../hooks/usePanelApi")>()),
  getApi: () => api,
}));

import { ChatCollapseScopeProvider } from "../../hooks/useChatCollapseState";
import type { ChatMessage } from "../../types/panel";
import { buildCommittedChatRows, type ActivityItem, type ChatRow } from "../../utils/chatMessageGroups";
import { AgentActivityGroup } from "../AgentActivityGroup";
import { ToolExecutionCard } from "../ToolExecutionCard";
import { SWARM_CARD_EVENT } from "../tool-presenters/SwarmCard";
import { WebSources } from "./WebLookup";

afterEach(cleanup);
beforeEach(() => Object.values(api).forEach((f) => f.mockReset()));

let nextId = 1;
function call(name: string, args: Record<string, unknown>, result?: unknown, more: Record<string, unknown> = {}): ChatMessage[] {
  const id = nextId++;
  const intent = { id: id * 2, role: "tool", text: "", tool: { id: `t${id}`, name, arguments: args, status: "pending" } } as ChatMessage;
  if (result === undefined) return [intent];
  const done = { id: id * 2 + 1, role: "success", text: "", tool: { ...intent.tool!, status: "success", result: typeof result === "string" ? result : JSON.stringify(result), ...more } } as ChatMessage;
  return [intent, done];
}
const think = (thinking: string): ChatMessage => ({ id: nextId++ * 2, role: "assistant", text: "", thinking }) as ChatMessage;
const activities = (rows: ChatRow[]) => rows.filter((r): r is Extract<ChatRow, { kind: "activity" }> => r.kind === "activity");
const group = (messages: ChatMessage[]) => activities(buildCommittedChatRows(messages, [], false));

function show(items: ActivityItem[]) {
  return render(<ChatCollapseScopeProvider scope={`web-${nextId++}`}><AgentActivityGroup items={items} convId="chat1" /></ChatCollapseScopeProvider>);
}
const header = () => document.querySelector<HTMLButtonElement>(".agent-activity-group-header")!;

// What Codex saved for the user whose chat showed raw JSON (Dec 27 2026).
const ICLOUD = { ok: true, query: "iCloud Drive not syncing", results: [{ title: "If iCloud Drive isn't syncing", url: "https://support.apple.com/en-us/102476", snippet: "Check the system status." }], images: [], text: "x".repeat(9000) };

describe("a round on the web", () => {
  it("is one quiet line with the sites' icons, never JSON, and opens to its searches and pages", () => {
    const [row] = group([...call("uefn/web_search", { query: "iCloud Drive not syncing", server: "uefn" }, ICLOUD), ...call("uefn/web_fetch", { url: "https://support.apple.com/en-us/102476", server: "uefn" }, { ok: true, title: "Fix sync", url: "https://support.apple.com/en-us/102476", excerpt: "Restart it." })]);
    const { container } = show(row!.items);
    expect(header().textContent).toBe("Searched the web1 site, 1 page read");
    const icon = container.querySelector("img")!;
    expect(icon.getAttribute("src")).toBe("/tool-captures/site-icon/support.apple.com.ico");
    expect(icon.getAttribute("referrerpolicy")).toBe("no-referrer");
    fireEvent.click(header());
    expect([...container.querySelectorAll(".web-step-say")].map((e) => e.textContent)).toEqual(['Searched for "iCloud Drive not syncing"', "Read support.apple.com"]);
    expect(container.querySelector("a")?.getAttribute("href")).toBe("https://support.apple.com/en-us/102476");
    expect(container.textContent).not.toMatch(/[{}]|xxxx|Scanning for|unavailable/);
    expect(container.querySelector(".tool-execution-card-shell, .agent-activity-group-body")).toBeNull();
  });

  it("shows the site's letter when its icon does not load, and never asks for a local one", () => {
    const [row] = group(call("web_search", { query: "x" }, { results: [{ title: "A", url: "https://epri.com/" }, { title: "B", url: "http://localhost:3000/" }] }));
    const { container } = show(row!.items);
    expect(container.querySelectorAll("img")).toHaveLength(1);
    fireEvent.error(container.querySelector("img")!);
    expect(container.querySelector(".web-site-icons")!.textContent).toBe("EL");
  });

  it("says what runs now, also while a plan's phase is set", () => {
    const rows = buildCommittedChatRows([], call("mcp__uefn__web_search", { query: "EPRI-GTC weights" }), true);
    render(<AgentActivityGroup items={activities(rows)[0]!.items} focusText="Phase two" />);
    expect(header().textContent).toBe('Searching for "EPRI-GTC weights"');
  });

  describe("a page that asks for a person", () => {
    const url = "https://example.com/a";
    const say = "example.com wants to know that a person is there.";
    const button = (name: string) => screen.queryByRole("button", { name });
    /** The opened card, and what the chat pane around it was given to send. */
    function asking(needs_person: unknown, args: Record<string, unknown> = { url }) {
      const sent: string[] = [];
      const items = group(call("web_fetch", args, { ok: false, needs_person }))[0]!.items;
      const view = show(items);
      view.container.addEventListener(SWARM_CARD_EVENT, (e) => sent.push((e as CustomEvent<{ text: string }>).detail.text));
      return { sent, items, view };
    }

    it("opens exactly that page in the duckies' window, then tells the agent once to go on", async () => {
      api.browser_pane_command.mockResolvedValue({ ok: true });
      const { sent, items, view } = asking({ url, say });
      // On the closed line already: nobody opens a round to find out that a site waits for them.
      expect(header().getAttribute("aria-expanded")).toBe("false");
      expect(document.body.textContent).toContain(say);
      expect(button("I clicked it, go on")).toBeNull();
      fireEvent.click(button("Open the page")!);
      const goOn = await screen.findByRole("button", { name: "I clicked it, go on" });
      expect(api.browser_pane_command.mock.calls).toEqual([["", "show_check", { url }]]);
      expect(sent).toEqual([]);
      fireEvent.click(goOn);
      fireEvent.click(goOn);
      expect(sent).toEqual(["example.com is open now. Read it and go on."]);
      expect(screen.getByRole("status").textContent).toBe("Sent");
      // Opened, or scrolled away and back: still sent, and there once.
      fireEvent.click(header());
      expect(screen.getByRole("status").textContent).toBe("Sent");
      view.unmount();
      show(items);
      expect(screen.getByRole("status").textContent).toBe("Sent");
      expect(button("I clicked it, go on")).toBeNull();
    });

    it.each([
      [{ ok: false, closed: "no_window", error: "no window" }, "Open it on the PC where Ducky runs."],
      [{ ok: false, closed: "failed", error: "unsupported address" }, "Ducky could not open this page."],
      [null, "Open it on the PC where Ducky runs."],
    ])("says plainly why it did not open, and opens nothing else: %j", async (answer, sentence) => {
      api.browser_pane_command.mockResolvedValue(answer);
      asking({ url, say });
      fireEvent.click(button("Open the page")!);
      expect((await screen.findByRole("alert")).textContent).toBe(sentence);
      expect(button("Open the page")).not.toBeNull();
      expect(button("I clicked it, go on")).toBeNull();
      expect(api.plugin_call).not.toHaveBeenCalled();
      expect(api.open_external_url).not.toHaveBeenCalled();
    });

    it("gives no button for an address that is no web page", () => {
      asking({ url: "javascript:alert(1)", say });
      expect(document.body.textContent).toContain(say);
      expect(button("Open the page")).toBeNull();
    });

    it("two sites are one card and one message", async () => {
      api.browser_pane_command.mockResolvedValue({ ok: true });
      const { sent } = asking({ url, say, more: [{ url: "https://www.osha.gov/x", say: "osha.gov wants one too." }] });
      expect(document.querySelectorAll(".web-asks")).toHaveLength(1);
      for (const open of screen.getAllByRole("button", { name: "Open the page" })) fireEvent.click(open);
      await waitFor(() => expect(button("Open the page")).toBeNull());
      fireEvent.click(button("I clicked it, go on")!);
      expect(sent).toEqual(["example.com and osha.gov are open now. Read them and go on."]);
    });
  });

  it("reads a cut result whole when it is opened, and not before", async () => {
    const whole = JSON.stringify({ ok: true, results: [{ title: "One", url: "https://one.com/" }, { title: "Two", url: "https://two.com/" }] });
    api.load_tool_result.mockResolvedValue({ ok: true, result: whole });
    show(group(call("web_search", { query: "x" }, whole.slice(0, 80), { resultTruncated: true }))[0]!.items);
    expect(api.load_tool_result).not.toHaveBeenCalled();
    fireEvent.click(header());
    await waitFor(() => expect(document.body.textContent).toContain("Two"));
    expect(api.load_tool_result).toHaveBeenCalledTimes(1);
  });
});

describe("which calls share a line", () => {
  const search = () => call("web_search", { query: "x" }, { results: [] });
  const read = () => call("workspace_read_file", { path: "a.ts" }, "x");
  const sizes = (messages: ChatMessage[]) => group(messages).map((r) => r.items.filter((i) => i.kind === "tool").length);

  it("rounds with nothing said between them do; other tools and spoken thoughts part them", () => {
    expect(sizes([...search(), ...search(), think("**"), ...search()])).toEqual([3]);
    expect(sizes([...search(), ...read(), ...read(), ...search()])).toEqual([1, 2, 1]);
    expect(sizes([think("First the law."), ...search(), think("Now the weights."), ...search()])).toEqual([1, 1]);
  });
});

it("a picture search keeps its pictures and lists its question", () => {
  const [intent, done] = call("uefn/web_search", { query: "flags", images: true }, { ok: true, results: [], images: [{ title: "Flag", url: "https://example.com/f", thumb: "https://example.com/f.jpg" }] });
  const { container } = render(<ChatCollapseScopeProvider scope="pictures"><ToolExecutionCard intent={intent!} result={done!} /></ChatCollapseScopeProvider>);
  expect(container.querySelector('img[src="https://example.com/f.jpg"]')).not.toBeNull();
  expect(container.textContent).toContain('Searched for "flags"');
});

describe("the sources under an answer", () => {
  const answer = Array.from({ length: 11 }, (_, i) => `[p${i}](https://s${i}.com/a)`).join(" ");
  it("are eight chips and the rest behind one click", () => {
    const { container } = render(<WebSources answer={answer} items={group(call("web_search", { query: "x" }, { results: [{ title: "Zero", url: "https://s0.com/a" }] }))[0]!.items} />);
    expect(container.querySelectorAll("a")).toHaveLength(8);
    expect(container.querySelector("a")).toMatchObject({ title: "Zero", textContent: "s0.com" });
    fireEvent.click(screen.getByRole("button", { name: "+ 3 more" }));
    expect(container.querySelectorAll("a")).toHaveLength(11);
  });

  it("show only after a web lookup", () => {
    const { container } = render(<WebSources answer={answer} items={group(call("workspace_read_file", { path: "a.ts" }, "x"))[0]!.items} />);
    expect(container.innerHTML).toBe("");
  });
});

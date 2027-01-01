// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const host = vi.hoisted(() => ({ panes: [] as { pane_id: string }[], openTab: vi.fn() }));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => ({ browser_pane_list: async () => ({ panes: host.panes }) }) }));
vi.mock("./openPluginUiTab", () => ({ requestOpenPluginUiTab: host.openTab }));

import { subscribePanelPush } from "../hooks/usePanelPushBus";
import { openPluginPage } from "./openPluginPage";

const TAB = "plugin:browser:browser~a1b2";
let told: Record<string, unknown>[] = [];
let stop = () => {};
beforeEach(() => {
  vi.useFakeTimers();
  told = [];
  host.panes = [];
  host.openTab.mockClear();
  stop = subscribePanelPush((event) => { told.push(event as Record<string, unknown>); });
});
afterEach(() => {
  stop();
  vi.useRealTimers();
});

it("opens the Browser tab the page is in and turns it to that page tab", async () => {
  host.panes = [{ pane_id: `${TAB}::t3` }];
  openPluginPage({ pane: `${TAB}::t3`, url: "https://example.com" }, "Browser");
  expect(host.openTab).toHaveBeenCalledWith("browser", "browser", "Browser", { instance: "a1b2" });
  await vi.runAllTimersAsync();
  expect(told).toEqual([{ type: "browser_tab_command", action: "switch", pane_id: TAB, tab: "t3" }]);
});

it("the panel's own tab has no instance, and a pane without page tabs needs no turn", async () => {
  openPluginPage({ pane: "plugin:browser:browser", url: "" }, "Browser");
  expect(host.openTab).toHaveBeenCalledWith("browser", "browser", "Browser", undefined);
  await vi.runAllTimersAsync();
  expect(told).toEqual([]);
});

it("a page tab closed since then opens again at its address", async () => {
  openPluginPage({ pane: `${TAB}::t9`, url: "http://localhost:36941/" });
  await vi.runAllTimersAsync();
  expect(told.at(-1)).toEqual({ type: "browser_tab_command", action: "new", pane_id: TAB, url: "http://localhost:36941/" });
  expect(told.slice(0, -1).every((event) => event.action === "switch")).toBe(true);
});

it("only the page pressed last is turned to", async () => {
  openPluginPage({ pane: `${TAB}::t1`, url: "https://one.com" });
  openPluginPage({ pane: `${TAB}::t2`, url: "https://two.com" });
  await vi.runAllTimersAsync();
  expect(told.at(-1)).toMatchObject({ action: "new", url: "https://two.com" });
  expect(told.some((event) => event.url === "https://one.com")).toBe(false);
});

// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";

const host = vi.hoisted(() => ({
  api: { browser_pane_open: vi.fn(), browser_pane_list: vi.fn(), browser_pane_close: vi.fn(), browser_pane_command: vi.fn() },
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => host.api, isRemote: () => false }));

import { handleBridgeRequest, ownsBrowserPane, paneCoveredByHtml, paneHoles } from "./bridge";
import { BRIDGE_CHANNEL } from "./constants";

afterEach(() => {
  vi.resetAllMocks();
  document.body.innerHTML = "";
  localStorage.clear();
});

const TAB = "plugin:browser:browser";
const ctx = { pluginId: "browser", panelId: "browser", tabId: TAB, iframe: null } as never;
const call = (method: string, params: Record<string, unknown>) =>
  handleBridgeRequest(ctx, { channel: BRIDGE_CHANNEL, id: "1", method, params } as never);

it("page tabs are panes under the Browser tab, and a bad tab id can't reach another pane", async () => {
  host.api.browser_pane_open.mockResolvedValue({ ok: true });
  await call("browser.open", { tab: "t1", url: "https://x.com" });
  expect(host.api.browser_pane_open).toHaveBeenLastCalledWith(`${TAB}::t1`, "https://x.com", "", "keep");
  await call("browser.open", { tab: "../plugin:discord", url: "" });
  expect(host.api.browser_pane_open).toHaveBeenLastCalledWith(TAB, "", "", "keep");
  expect(ownsBrowserPane(TAB, `${TAB}::t1`)).toBe(true);
  expect(ownsBrowserPane(TAB, `${TAB}2::t1`)).toBe(false);
});

it("only the shield command carries an argument from a plugin, DevTools never does", async () => {
  host.api.browser_pane_command.mockResolvedValue({ ok: true });
  await call("browser.command", { tab: "t1", command: "shield", off: ["news.com", 5, "shop.org"] });
  expect(host.api.browser_pane_command).toHaveBeenLastCalledWith(`${TAB}::t1`, "shield", { off: ["news.com", "shop.org"] });
  await call("browser.command", { tab: "t1", command: "devtools", off: ["x"], arg: { method: "Network.getCookies" } });
  expect(host.api.browser_pane_command).toHaveBeenLastCalledWith(`${TAB}::t1`, "devtools");
});

it("can_adopt and can_sleep pass as plain words; warm is the app's own", async () => {
  host.api.browser_pane_command.mockResolvedValue({ ok: true, sleep: true, why: "" });
  await call("browser.command", { tab: "t1", command: "can_adopt", off: ["x"] });
  expect(host.api.browser_pane_command).toHaveBeenLastCalledWith(`${TAB}::t1`, "can_adopt");
  const slept = (await call("browser.command", { tab: "t1", command: "can_sleep" })) as { result: unknown };
  expect(host.api.browser_pane_command).toHaveBeenLastCalledWith(`${TAB}::t1`, "can_sleep");
  expect(slept.result).toEqual({ ok: true, sleep: true, why: "" });
  const warm = (await call("browser.command", { command: "warm" })) as { ok: boolean };
  expect(warm.ok).toBe(false);
  expect(host.api.browser_pane_command).toHaveBeenCalledTimes(2);
});

it("browser.tabs lists only this Browser tab's page tabs, and names the tab", async () => {
  host.api.browser_pane_list.mockResolvedValue({
    panes: [{ pane_id: `${TAB}::t1` }, { pane_id: "plugin:other:x::t2" }, { pane_id: `${TAB}::t3` }],
  });
  const res = (await call("browser.tabs", {})) as { result: { tab: string; panes: { pane_id: string }[] } };
  expect(res.result.panes.map((p) => p.pane_id)).toEqual([`${TAB}::t1`, `${TAB}::t3`]);
  expect(res.result.tab).toBe(TAB);
});

it("Ducky's own dialogs, dim layers and tooltips over the page count as covering it", () => {
  const iframe = document.createElement("iframe");
  document.body.appendChild(iframe);
  const hitFrame = vi.fn(() => iframe as Element);
  (document as { elementFromPoint?: unknown }).elementFromPoint = hitFrame;
  expect(paneCoveredByHtml(iframe, 0, 0, 400, 300)).toBe(false);

  const backdrop = document.createElement("div");
  (document as { elementFromPoint?: unknown }).elementFromPoint = () => backdrop;
  expect(paneCoveredByHtml(iframe, 0, 0, 400, 300)).toBe(true);

  (document as { elementFromPoint?: unknown }).elementFromPoint = hitFrame;
  const tip = document.createElement("div");
  tip.setAttribute("role", "tooltip");
  tip.getBoundingClientRect = () => ({ left: 10, top: -20, right: 200, bottom: 20, width: 190, height: 40 }) as DOMRect;
  document.body.appendChild(tip);
  expect(paneCoveredByHtml(iframe, 0, 0, 400, 300)).toBe(true);
  tip.getBoundingClientRect = () => ({ left: 10, top: -60, right: 200, bottom: -5, width: 190, height: 55 }) as DOMRect;
  expect(paneCoveredByHtml(iframe, 0, 0, 400, 300)).toBe(false);
});

it("a title-bar dropdown is cut out of the page whole, not just the row a sample point hit", () => {
  const iframe = document.createElement("iframe");
  document.body.appendChild(iframe);
  const menu = document.createElement("div");
  menu.className = "menu-pop";
  menu.getBoundingClientRect = () => ({ left: 100, top: -40, right: 340, bottom: 200, width: 240, height: 240 }) as DOMRect;
  const head = document.createElement("div");
  head.getBoundingClientRect = () => ({ left: 100, top: -40, right: 340, bottom: 20, width: 240, height: 60 }) as DOMRect;
  menu.appendChild(head);
  document.body.appendChild(menu);
  (document as { elementFromPoint?: unknown }).elementFromPoint = (_x: number, y: number) => (y < 20 ? head : iframe);
  expect(paneHoles(iframe, 0, 0, 400, 300)).toContainEqual([100, 0, 240, 200]);
});

it("a popup faded out through its parent never counts as covering the page", () => {
  // Nov 1 2026: an agent's localhost page stayed blank in the Browser column beside the chat.
  const iframe = document.createElement("iframe");
  document.body.appendChild(iframe);
  (document as { elementFromPoint?: unknown }).elementFromPoint = () => iframe;
  const tip = document.createElement("div");
  tip.setAttribute("role", "tooltip");
  tip.getBoundingClientRect = () => ({ left: 10, top: 10, right: 200, bottom: 60, width: 190, height: 50 }) as DOMRect;
  document.body.appendChild(tip);
  (tip as unknown as { checkVisibility: () => boolean }).checkVisibility = () => false;
  expect(paneCoveredByHtml(iframe, 0, 0, 400, 300)).toBe(false);

  const dim = document.createElement("div");
  (dim as unknown as { checkVisibility: () => boolean }).checkVisibility = () => false;
  (document as { elementFromPoint?: unknown }).elementFromPoint = () => dim;
  expect(paneCoveredByHtml(iframe, 0, 0, 400, 300)).toBe(false);
  (dim as unknown as { checkVisibility: () => boolean }).checkVisibility = () => true;
  expect(paneCoveredByHtml(iframe, 0, 0, 400, 300)).toBe(true);
});

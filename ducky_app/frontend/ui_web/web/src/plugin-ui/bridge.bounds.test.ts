// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const api = vi.hoisted(() => ({
  browser_pane_set_bounds: vi.fn(async () => ({ ok: true })),
  browser_pane_list: vi.fn(async () => ({ panes: [] as { pane_id: string }[] })),
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false }));

import {
  beginBrowserPaneMount, clearBrowserPaneBounds, handleBridgeRequest, hideBrowserPaneOnUnmount, paneCoverer,
  pushBrowserPaneBounds, pushOwnBrowserPanes,
} from "./bridge";
import { BRIDGE_CHANNEL } from "./constants";

const TAB = "plugin:browser:main";
/** The long fake-timer loops below get room to finish on a busy PC (their checks are counts). */
const LOOP_TIMEOUT_MS = 60_000;
let rect = { x: 10, y: 20, width: 800, height: 600 };

function frame(): HTMLIFrameElement {
  const el = document.createElement("iframe");
  document.body.appendChild(el);
  el.getBoundingClientRect = () => ({ ...rect, top: rect.y, left: rect.x, right: rect.x + rect.width, bottom: rect.y + rect.height, toJSON: () => ({}) }) as DOMRect;
  Object.defineProperty(el, "clientWidth", { get: () => rect.width });
  Object.defineProperty(el, "clientHeight", { get: () => rect.height });
  return el;
}

beforeEach(() => {
  vi.useFakeTimers();
  rect = { x: 10, y: 20, width: 800, height: 600 };
  api.browser_pane_set_bounds.mockClear();
});
afterEach(() => {
  document.body.innerHTML = "";
  vi.useRealTimers();
});

it("an idle pane re-pinned every frame for 10 minutes sends almost nothing", async () => {
  const el = frame();
  document.elementFromPoint = () => el;
  beginBrowserPaneMount(TAB);
  // A rAF loop re-pins ~4 times a second; only the first send and the once-a-minute heal go out.
  for (let t = 0; t < 10 * 60_000; t += 250) {
    pushBrowserPaneBounds(TAB, el);
    await vi.advanceTimersByTimeAsync(250);
  }
  expect(api.browser_pane_set_bounds.mock.calls.length).toBeLessThan(15);
  // 2,400 fake-timer steps: a loaded PC can pass vitest's 5 s default, and a timed-out loop keeps
  // calling the shared mock into the next test. The budget is a call count, not a time.
}, LOOP_TIMEOUT_MS);

it("a plugin tab with no browser pane does not resend every frame", async () => {
  api.browser_pane_set_bounds.mockImplementation(async () => ({ ok: false, error: "pane not open" }) as never);
  const el = frame();
  document.elementFromPoint = () => el;
  beginBrowserPaneMount(TAB);
  for (let t = 0; t < 60_000; t += 16) {
    pushBrowserPaneBounds(TAB, el);
    await vi.advanceTimersByTimeAsync(16);
  }
  api.browser_pane_set_bounds.mockImplementation(async () => ({ ok: true }));
  expect(api.browser_pane_set_bounds.mock.calls.length).toBeLessThan(3);
}, LOOP_TIMEOUT_MS);

it("the split line's grab strip over the pane's edge does not cover it", () => {
  // Nov 7 2026: grabbing the line beside a Browser tab hid the pane (black) for the whole drag.
  const el = frame();
  const line = document.createElement("div");
  line.setAttribute("role", "separator");
  document.body.appendChild(line);
  document.elementFromPoint = (x: number) => (x < rect.x + 4 ? line : el);
  expect(paneCoverer(el, rect.x, rect.y, rect.width, rect.height)).toBe("");
  const card = document.createElement("div");
  document.body.appendChild(card);
  document.elementFromPoint = (x: number) => (x < rect.x + 4 ? card : el);
  expect(paneCoverer(el, rect.x, rect.y, rect.width, rect.height)).toBe("div");
});

it("a plugin panel that shows leaves the page of a Browser tab on screen alone", async () => {
  // Dec 10 2026: every plugin panel hid all panes but its own when it showed. A title-bar plugin
  // menu (a plugin page too) or a plugin tab in another group blanked the Browser tab beside it.
  const page = `${TAB}::t1`;
  const menu = "plugin:account:team~header";
  api.browser_pane_list.mockImplementation(async () => ({ panes: [{ pane_id: page }, { pane_id: "plugin:browser:left" }] }));
  const hidden = () => api.browser_pane_set_bounds.mock.calls.filter((c: unknown[]) => c[7] === false).map((c: unknown[]) => c[0]);
  beginBrowserPaneMount(TAB);
  beginBrowserPaneMount(menu);
  await vi.advanceTimersByTimeAsync(0);
  expect(hidden()).toContain("plugin:browser:left"); // a tab nobody shows: still buried
  expect(hidden()).not.toContain(page);

  // The Browser tab left the screen: the next panel to show buries its page as before.
  hideBrowserPaneOnUnmount(menu);
  hideBrowserPaneOnUnmount(TAB);
  api.browser_pane_set_bounds.mockClear();
  beginBrowserPaneMount(menu);
  await vi.advanceTimersByTimeAsync(0);
  expect(hidden()).toContain(page);
  hideBrowserPaneOnUnmount(menu);
  api.browser_pane_list.mockImplementation(async () => ({ panes: [] }));
});

function box(r: { x: number; y: number; width: number; height: number }, parent: Element = document.body): HTMLDivElement {
  const el = document.createElement("div");
  parent.appendChild(el);
  el.getBoundingClientRect = () => ({ ...r, top: r.y, left: r.x, right: r.x + r.width, bottom: r.y + r.height, toJSON: () => ({}) }) as DOMRect;
  return el;
}

it("the tour card over the page is cut out of it; the page stays up", async () => {
  // Dec 11 2026: the tour card (a full-window role=dialog layer) hid the page for a snapshot,
  // and when that failed the live page stayed drawn on top of the card.
  const el = frame();
  const tour = box({ x: 0, y: 0, width: 2000, height: 2000 });
  tour.setAttribute("role", "dialog");
  box({ x: 0, y: 0, width: 2000, height: 2000 }, tour); // the dim layer: shows the page through
  box({ x: 300, y: 50, width: 340, height: 170 }, tour); // the card
  document.elementFromPoint = () => el;
  const tab = "plugin:browser:tour"; // its own cover state: the other tests' is still fresh
  beginBrowserPaneMount(tab);
  pushBrowserPaneBounds(tab, el);
  await vi.advanceTimersByTimeAsync(0);
  const call = api.browser_pane_set_bounds.mock.calls.at(-1) as unknown[];
  hideBrowserPaneOnUnmount(tab);
  expect(call[7]).toBe(true);
  expect(call[9]).toEqual([[300, 50, 340, 170]]);
});

it("ten page tabs cost one layout read a frame, and only the one on screen is tracked", async () => {
  const tab = "plugin:browser:ten";
  const el = frame();
  const measure = el.getBoundingClientRect;
  let reads = 0;
  el.getBoundingClientRect = () => { reads++; return measure(); };
  document.elementFromPoint = () => el;
  const ctx = { pluginId: "browser", panelId: "ten", tabId: tab, iframe: el } as never;
  const bounds = (page: string, visible: boolean) => handleBridgeRequest(ctx, {
    channel: BRIDGE_CHANNEL, id: "1", method: "browser.bounds",
    params: { tab: page, x: 0, y: 40, width: 800, height: 560, visible },
  } as never);
  const sent = () => api.browser_pane_set_bounds.mock.calls.length;
  const frames = async (n: number) => {
    for (let i = 0; i < n; i++) {
      pushOwnBrowserPanes(tab, el);
      await vi.advanceTimersByTimeAsync(16);
    }
  };
  for (let i = 0; i < 10; i++) await bounds(`t${i}`, i === 0);
  await vi.advanceTimersByTimeAsync(0);
  expect(sent()).toBe(10); // each told once: one shown, nine hidden

  reads = 0;
  await frames(50);
  expect(reads).toBe(50);
  expect(sent()).toBe(10); // nothing moved: nothing sent

  rect = { ...rect, x: 60 };
  await frames(20);
  expect(sent()).toBe(11); // the page on screen follows; the hidden ones aren't sent
  expect((api.browser_pane_set_bounds.mock.calls.at(-1) as unknown[] | undefined)?.[0]).toBe(`${tab}::t0`);

  await bounds("t0", false);
  await frames(20);
  expect(sent()).toBe(12); // hiding it tells the launcher once
  expect((api.browser_pane_set_bounds.mock.calls.at(-1) as unknown[] | undefined)?.[7]).toBe(false);

  reads = 0;
  await frames(20);
  expect(reads).toBe(0); // nothing on screen: no frame reads the layout
  expect(sent()).toBe(12);
  clearBrowserPaneBounds(tab);
});

it("a hidden page tab whose last word was lost is told once more, then left alone", async () => {
  const tab = "plugin:browser:lost";
  const el = frame();
  document.elementFromPoint = () => el;
  const ctx = { pluginId: "browser", panelId: "lost", tabId: tab, iframe: el } as never;
  api.browser_pane_set_bounds.mockImplementationOnce(async () => ({ ok: false }));
  await handleBridgeRequest(ctx, {
    channel: BRIDGE_CHANNEL, id: "1", method: "browser.bounds",
    params: { tab: "t1", x: 0, y: 0, width: 800, height: 600, visible: false },
  } as never);
  await vi.advanceTimersByTimeAsync(0);
  for (let i = 0; i < 10; i++) {
    pushOwnBrowserPanes(tab, el);
    await vi.advanceTimersByTimeAsync(16);
  }
  const calls = api.browser_pane_set_bounds.mock.calls.filter((c: unknown[]) => c[0] === `${tab}::t1`);
  expect(calls.length).toBe(2);
  expect(calls.every((c: unknown[]) => c[7] === false)).toBe(true);
  clearBrowserPaneBounds(tab);
});

it("a sub-pixel jitter sends nothing; a moved pane sends once", async () => {
  const el = frame();
  document.elementFromPoint = () => el;
  beginBrowserPaneMount(TAB);
  pushBrowserPaneBounds(TAB, el);
  await vi.advanceTimersByTimeAsync(0);
  expect(api.browser_pane_set_bounds).toHaveBeenCalledTimes(1);

  rect = { ...rect, x: 10.2, width: 800.3 };
  pushBrowserPaneBounds(TAB, el);
  expect(api.browser_pane_set_bounds).toHaveBeenCalledTimes(1);

  rect = { ...rect, x: 60 };
  pushBrowserPaneBounds(TAB, el);
  pushBrowserPaneBounds(TAB, el);
  expect(api.browser_pane_set_bounds).toHaveBeenCalledTimes(2);
});

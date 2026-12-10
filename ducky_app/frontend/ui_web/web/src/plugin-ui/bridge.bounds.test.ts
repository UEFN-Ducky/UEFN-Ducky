// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const api = vi.hoisted(() => ({
  browser_pane_set_bounds: vi.fn(async () => ({ ok: true })),
  browser_pane_list: vi.fn(async () => ({ panes: [] as { pane_id: string }[] })),
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false }));

import { beginBrowserPaneMount, hideBrowserPaneOnUnmount, paneCoverer, pushBrowserPaneBounds } from "./bridge";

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

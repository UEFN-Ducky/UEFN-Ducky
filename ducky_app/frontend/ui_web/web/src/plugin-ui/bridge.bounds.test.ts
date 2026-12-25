// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const api = vi.hoisted(() => ({
  browser_pane_set_bounds: vi.fn(async () => ({ ok: true })),
  browser_pane_list: vi.fn(async () => ({ panes: [] as { pane_id: string; wid?: string }[] })),
  browser_pane_open: vi.fn(async () => ({ ok: true })),
  browser_pane_snapshot: vi.fn(async (_id: string): Promise<{ ok: boolean; data?: string }> => ({ ok: true, data: "data:page" })),
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => api, isRemote: () => false }));
vi.mock("../hooks/usePluginUiPrefs", () => ({ pluginPrefsReady: async () => undefined }));

import {
  beginBrowserPaneMount, clearBrowserPaneBounds, handleBridgeRequest, hideBrowserPaneOnUnmount, paneCoverer,
  noteBrowserPaneWindow, pushBrowserPaneBounds, pushOwnBrowserPanes, scrubPluginShellInterference, setBrowserUiCover,
  takeBrowserPictures,
} from "./bridge";
import { BRIDGE_CHANNEL } from "./constants";
import { markBackgroundMount, noteAgentsTab } from "./openPluginUiTab";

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
  api.browser_pane_list.mockImplementation(async () => ({ panes: [{ pane_id: page, wid: "main" }, { pane_id: "plugin:browser:left", wid: "main" }] }));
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

it("a cover, a mount and a scrub leave the pages of other windows alone", async () => {
  window.history.replaceState(null, "", "?focus=x&wid=focus-1");
  api.browser_pane_list.mockImplementation(async () => ({ panes: [
    { pane_id: "plugin:browser:here", wid: "focus-1" },
    { pane_id: "plugin:browser:there::t1", wid: "main" },
    { pane_id: "plugin:browser:unsaid" }, // an older launcher, and no page this window placed
  ] }));
  const told = async (act: () => void) => {
    api.browser_pane_set_bounds.mockClear();
    act();
    await vi.advanceTimersByTimeAsync(0);
    return api.browser_pane_set_bounds.mock.calls.map((c: unknown[]) => c[0]);
  };
  try {
    expect(await told(() => setBrowserUiCover(true))).toEqual(["plugin:browser:here"]);
    setBrowserUiCover(false);
    expect(await told(() => beginBrowserPaneMount("plugin:other:panel"))).toEqual(["plugin:browser:here"]);
    expect(await told(scrubPluginShellInterference)).toEqual(["plugin:browser:here"]);
  } finally {
    hideBrowserPaneOnUnmount("plugin:other:panel");
    window.history.replaceState(null, "", "?");
    api.browser_pane_list.mockImplementation(async () => ({ panes: [] }));
  }
});

/** A Browser tab with one page tab on screen. */
async function shownPage(name: string) {
  const tab = `plugin:browser:${name}`;
  const page = `${tab}::t1`;
  const el = frame();
  document.elementFromPoint = () => el;
  const ctx = { pluginId: "browser", panelId: name, tabId: tab, iframe: el } as never;
  const call = (method: string, params: Record<string, unknown> = {}) =>
    handleBridgeRequest(ctx, { channel: BRIDGE_CHANNEL, id: "1", method, params: { tab: "t1", ...params } } as never);
  beginBrowserPaneMount(tab);
  await call("browser.bounds", { x: 0, y: 40, width: 800, height: 560, visible: true });
  await vi.advanceTimersByTimeAsync(0);
  const sent = () => api.browser_pane_set_bounds.mock.calls.filter((c: unknown[]) => c[0] === page) as unknown[][];
  const frameTick = async (ms = 16) => {
    await vi.advanceTimersByTimeAsync(ms);
    pushOwnBrowserPanes(tab, el);
  };
  const pictures = vi.spyOn(el.contentWindow!, "postMessage");
  const shown = () => pictures.mock.calls.map((c) => (c[0] as { event: { data: string } }).event.data);
  api.browser_pane_snapshot.mockClear();
  return { tab, page, call, sent, frameTick, shown };
}

it("a page that comes on screen leaves the keyboard to what the person types, and when an agent opened it", async () => {
  // Dec 25 2026: an agent opened a page beside the chat, and the rest of the person's sentence
  // went into it.
  const hasFocus = vi.spyOn(document, "hasFocus").mockReturnValue(true);
  const field = document.body.appendChild(document.createElement("textarea"));
  const why = (p: Awaited<ReturnType<typeof shownPage>>) => p.sent().at(-1)?.slice(7, 9);
  try {
    expect(why(await shownPage("free"))).toEqual([true, ""]);
    field.focus();
    const typing = await shownPage("typing");
    expect(why(typing)).toEqual([true, "keyboard_stays"]);
    field.blur();
    const told = typing.sent().length;
    await typing.frameTick();
    expect(typing.sent().length).toBe(told); // decided when it came on screen
    await typing.call("browser.bounds", { x: 0, y: 40, width: 800, height: 560, visible: false });
    await typing.call("browser.bounds", { x: 0, y: 40, width: 800, height: 560, visible: true });
    expect(why(typing)).toEqual([true, ""]);

    markBackgroundMount("plugin:browser:opened");
    noteAgentsTab("plugin:browser:turned");
    expect(why(await shownPage("opened"))).toEqual([true, "keyboard_stays"]);
    expect(why(await shownPage("persons"))).toEqual([true, ""]);
    document.body.dispatchEvent(new Event("pointerdown", { bubbles: true }));
    expect(why(await shownPage("turned"))).toEqual([true, ""]); // the person's press ends it
  } finally {
    hasFocus.mockRestore();
    for (const name of ["free", "typing", "opened", "persons", "turned"]) clearBrowserPaneBounds(`plugin:browser:${name}`);
  }
});

it("a page whose tab moved to another window is neither hidden, placed nor fetched back from here", async () => {
  const p = await shownPage("moved");
  api.browser_pane_open.mockClear();
  noteBrowserPaneWindow(p.page, "focus-9");
  const before = p.sent().length;
  rect = { ...rect, x: 200 };
  await p.frameTick();
  expect((await p.call("browser.open")).result).toMatchObject({ ok: false });
  hideBrowserPaneOnUnmount(p.tab);
  await vi.advanceTimersByTimeAsync(0);
  expect(p.sent().length).toBe(before);
  expect(api.browser_pane_open).not.toHaveBeenCalled();

  // The tab comes back: this window places its page again.
  beginBrowserPaneMount(p.tab);
  await p.frameTick();
  expect(p.sent().at(-1)?.[7]).toBe(true);
  await p.call("browser.open");
  expect(api.browser_pane_open).toHaveBeenCalledTimes(1);
  clearBrowserPaneBounds(p.tab);
});

it("under a tab drag the page goes once its picture is up, and comes back before the picture goes", async () => {
  const p = await shownPage("drag");
  let answer!: (shot: { ok: boolean; data?: string }) => void;
  api.browser_pane_snapshot.mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
  setBrowserUiCover(true);
  await p.frameTick();
  expect(api.browser_pane_snapshot).toHaveBeenCalledTimes(1);
  expect(p.sent().at(-1)?.[7]).toBe(true); // no picture yet: the live page stays

  answer({ ok: true, data: "data:page" });
  await p.frameTick();
  expect(p.shown()).toEqual(["data:page"]);
  expect(p.sent().at(-1)?.slice(7, 9)).toEqual([false, "ui_cover 1"]);

  setBrowserUiCover(false);
  expect(p.sent().at(-1)?.[7]).toBe(true);
  expect(p.shown()).toEqual(["data:page"]);
  await vi.advanceTimersByTimeAsync(80);
  expect(p.shown()).toEqual(["data:page", ""]);
  clearBrowserPaneBounds(p.tab);
});

it("under a tab drag a page without a picture hides all the same: late, or at once when it failed", async () => {
  const p = await shownPage("nopicture");
  api.browser_pane_snapshot.mockImplementationOnce(() => new Promise(() => {}));
  setBrowserUiCover(true);
  await p.frameTick(280);
  expect(p.sent().at(-1)?.[7]).toBe(true);
  await p.frameTick(20);
  expect(p.sent().at(-1)?.[7]).toBe(false);
  setBrowserUiCover(false);

  api.browser_pane_snapshot.mockImplementationOnce(async () => ({ ok: false }));
  setBrowserUiCover(true);
  await p.frameTick();
  expect(p.sent().at(-1)?.[7]).toBe(false);
  setBrowserUiCover(false);
  clearBrowserPaneBounds(p.tab);
});

it("a picture taken at the press serves the drag; one no drag used is dropped", async () => {
  const p = await shownPage("press");
  takeBrowserPictures(true);
  await vi.advanceTimersByTimeAsync(0);
  expect(api.browser_pane_snapshot).toHaveBeenCalledTimes(1);
  setBrowserUiCover(true);
  await p.frameTick();
  expect(api.browser_pane_snapshot).toHaveBeenCalledTimes(1);
  expect(p.sent().at(-1)?.[7]).toBe(false);
  setBrowserUiCover(false);

  takeBrowserPictures(true);
  takeBrowserPictures(false);
  setBrowserUiCover(true);
  expect(api.browser_pane_snapshot).toHaveBeenCalledTimes(3);
  setBrowserUiCover(false);
  clearBrowserPaneBounds(p.tab);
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

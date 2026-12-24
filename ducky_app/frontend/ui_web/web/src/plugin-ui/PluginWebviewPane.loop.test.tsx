// @vitest-environment jsdom
import { act, render } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const host = vi.hoisted(() => ({
  api: {
    browser_pane_open: vi.fn(async () => ({ ok: true })),
    browser_pane_close: vi.fn(async () => ({ ok: true })),
    browser_pane_set_bounds: vi.fn(async () => ({ ok: true })),
    browser_pane_list: vi.fn(async () => ({ panes: [] })),
  },
  panels: [] as unknown[],
  src: "",
  pushes: new Set<(event: unknown) => void>(),
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => host.api, isRemote: () => false }));
vi.mock("../hooks/usePluginContributions", () => ({ usePluginContributions: () => ({ ui_panels: host.panels }) }));
vi.mock("../hooks/usePanelPushBus", () => ({
  installPanelPushBus: () => {},
  subscribePanelPush: (fn: (event: unknown) => void) => {
    host.pushes.add(fn);
    return () => host.pushes.delete(fn);
  },
}));
vi.mock("./usePluginPage", () => ({ usePluginPage: () => ({ src: host.src, linked: false }) }));
vi.mock("./pluginTheme", () => ({ usePluginThemePush: () => {} }));
vi.mock("./pluginReload", () => ({ pageBuild: () => undefined, reloadIframe: () => {}, useReloadOnPluginUpdate: () => {} }));
vi.mock("./PluginScopeBar", () => ({ PluginScopeBar: () => null }));
vi.mock("./DucktactoeChatPopup", () => ({ DucktactoeChatPopup: () => null }));
vi.mock("./PluginChatDock", () => ({ PluginChatDock: () => null, useDock: () => null }));
vi.mock("./pluginChatDockStore", () => ({ dockSnapshot: () => ({}), dropDock: () => {}, registerChatLookup: () => {} }));
vi.mock("../tabs/tabRegistryClient", () => ({ WINDOW_ID: "w" }));

import { PluginWebviewPane } from "./PluginWebviewPane";
import { handleBridgeRequest } from "./bridge";
import { BRIDGE_CHANNEL } from "./constants";

const TAB = "plugin:citybuilder:main";
let frames = new Map<number, FrameRequestCallback>();
let nextId = 0;
const raf = vi.fn((cb: FrameRequestCallback) => {
  frames.set(++nextId, cb);
  return nextId;
});

beforeEach(() => {
  frames = new Map();
  raf.mockClear();
  vi.stubGlobal("requestAnimationFrame", raf);
  vi.stubGlobal("cancelAnimationFrame", (id: number) => frames.delete(id));
});
afterEach(() => vi.unstubAllGlobals());

const call = (method: string) =>
  handleBridgeRequest(
    { pluginId: "citybuilder", panelId: "main", tabId: TAB, iframe: null } as never,
    { channel: BRIDGE_CHANNEL, id: "1", method, params: {} } as never,
  );

const runFrames = () => {
  const due = [...frames.values()];
  frames.clear();
  for (const cb of due) cb(0);
};

it("a panel that never opens a browser pane requests no frames", () => {
  const view = render(<PluginWebviewPane tabId={TAB} />);
  expect(raf).not.toHaveBeenCalled();
  view.unmount();
});

it("frames start after browser.open and stop after browser.close", async () => {
  const view = render(<PluginWebviewPane tabId={TAB} />);
  expect(raf).not.toHaveBeenCalled();

  await act(async () => { await call("browser.open"); });
  expect(raf).toHaveBeenCalledTimes(1);
  runFrames();
  expect(raf).toHaveBeenCalledTimes(2);

  await act(async () => { await call("browser.close"); });
  raf.mockClear();
  expect(frames.size).toBe(0); // the queued frame was cancelled
  runFrames();
  expect(raf).not.toHaveBeenCalled();
  view.unmount();
});

it("a window a page closed and a download reach the Browser page that owns them, no other", () => {
  host.panels = [{ plugin_id: "browser", id: "browser", entry: "index.html", version: 1, title: "Browser" }];
  host.src = "about:blank";
  try {
    const tab = "plugin:browser:browser";
    const view = render(<PluginWebviewPane tabId={tab} visible={false} />);
    const win = view.container.querySelector("iframe")?.contentWindow;
    expect(win).toBeTruthy();
    const post = vi.spyOn(win!, "postMessage");
    const told = () => post.mock.calls.map((c) => (c[0] as { event?: { type?: string } }).event)
      .filter((e) => e?.type?.startsWith("browser_pane_"));
    const send = (event: Record<string, unknown>) => { for (const fn of host.pushes) fn(event); };
    const closed = { type: "browser_pane_close_window", pane_id: `${tab}::t2` };
    const saved = { type: "browser_pane_download", pane_id: `${tab}::t1`, name: "report.pdf", program: "Microsoft Edge" };
    send(closed);
    send(saved);
    send({ type: "browser_pane_download", pane_id: "plugin:browser:browser2::t1", name: "x.zip", program: "" });
    expect(told()).toEqual([closed, saved]);
    view.unmount();
  } finally {
    host.panels = [];
    host.src = "";
  }
});

it("a hidden tab runs no loop even with a pane", async () => {
  const view = render(<PluginWebviewPane tabId={TAB} visible={false} />);
  await act(async () => { await call("browser.open"); });
  expect(raf).not.toHaveBeenCalled();
  await act(async () => { await call("browser.close"); });
  view.unmount();
});

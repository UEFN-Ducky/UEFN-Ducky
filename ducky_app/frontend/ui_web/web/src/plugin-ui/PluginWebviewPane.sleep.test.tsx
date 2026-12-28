// @vitest-environment jsdom
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";

const host = vi.hoisted(() => ({
  api: { report_plugin_panel: vi.fn(), browser_pane_set_bounds: vi.fn(async () => ({ ok: true })), browser_pane_list: vi.fn(async () => ({ panes: [] })) },
  panels: [{ plugin_id: "blender", id: "live", entry: "index.html", version: 1, title: "Live view" }],
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => host.api, isRemote: () => false }));
vi.mock("../hooks/usePluginContributions", () => ({ usePluginContributions: () => ({ ui_panels: host.panels }) }));
vi.mock("../hooks/usePanelPushBus", () => ({ installPanelPushBus: () => {}, subscribePanelPush: () => () => {} }));
vi.mock("./usePluginPage", () => ({ usePluginPage: () => ({ src: "about:blank", linked: false }) }));
vi.mock("./pluginTheme", () => ({ usePluginThemePush: () => {} }));
vi.mock("./PluginScopeBar", () => ({ PluginScopeBar: () => null }));
vi.mock("./DucktactoeChatPopup", () => ({ DucktactoeChatPopup: () => null }));
vi.mock("./PluginChatDock", () => ({ PluginChatDock: () => null, useDock: () => null }));
vi.mock("./pluginChatDockStore", () => ({ dockSnapshot: () => ({}), dropDock: () => {}, registerChatLookup: () => {} }));
vi.mock("../tabs/tabRegistryClient", () => ({ WINDOW_ID: "main" }));

import { memoryStats } from "../utils/memoryStats";
import { handleBridgeRequest } from "./bridge";
import { BRIDGE_CHANNEL } from "./constants";
import { PANEL_SLEEP_MS, PANEL_UNLOAD_MS, PluginWebviewPane } from "./PluginWebviewPane";

const TAB = "plugin:blender:live";
const says = (method: string, params: object) =>
  handleBridgeRequest({ pluginId: "blender", panelId: "live", tabId: TAB } as never, { channel: BRIDGE_CHANNEL, id: "1", method, params } as never);

function open() {
  const view = render(<PluginWebviewPane tabId={TAB} visible />);
  const frame = () => view.container.querySelector("iframe");
  fireEvent.load(frame()!);
  const post = vi.spyOn(frame()!.contentWindow!, "postMessage");
  const slept = () => post.mock.calls.map((c) => (c[0] as { event?: { type?: string } }).event).filter((e) => e?.type === "panel.sleep");
  return { frame, slept, show: (visible: boolean) => view.rerender(<PluginWebviewPane tabId={TAB} visible={visible} />) };
}
const pass = (ms: number) => act(() => { vi.advanceTimersByTime(ms); });

beforeEach(() => { vi.useFakeTimers(); });
afterEach(() => { cleanup(); vi.useRealTimers(); });

it("a panel hidden for five minutes is told, and stays when it can't restore itself", () => {
  const { frame, slept, show } = open();
  const page = frame();
  show(false);
  pass(PANEL_SLEEP_MS - 1);
  expect(slept()).toEqual([]);
  pass(1);
  expect(slept()).toEqual([{ type: "panel.sleep", unload: false }]);
  pass(PANEL_UNLOAD_MS * 10);
  expect(frame()).toBe(page);
});

it("a restorable one gets time to save, is unloaded, and loads again when shown", async () => {
  const { frame, slept, show } = open();
  await says("panel.restorable", {});
  show(false);
  pass(PANEL_SLEEP_MS);
  expect(slept()).toEqual([{ type: "panel.sleep", unload: true }]);
  expect(frame()).not.toBeNull();
  pass(PANEL_UNLOAD_MS);
  expect(frame()).toBeNull();
  expect(memoryStats().open_panels).toBe(0);
  show(true);
  expect(frame()).not.toBeNull();
  // The new page has to say it again.
  fireEvent.load(frame()!);
  show(false);
  pass(PANEL_SLEEP_MS + PANEL_UNLOAD_MS);
  expect(frame()).not.toBeNull();
});

it("a panel shown again in time is not unloaded", async () => {
  const { frame, show } = open();
  await says("panel.restorable", {});
  show(false);
  pass(PANEL_SLEEP_MS + PANEL_UNLOAD_MS - 1);
  show(true);
  pass(PANEL_SLEEP_MS * 2);
  expect(frame()).not.toBeNull();
});

it("the memory report names the biggest panel by what it said it holds", async () => {
  open();
  expect(memoryStats()).toMatchObject({ open_panels: 1, panels_mb: 0, biggest_panel: "" });
  await says("panel.memory", { mb: 412.4 });
  expect(memoryStats()).toMatchObject({ open_panels: 1, panels_mb: 412, biggest_panel: "blender:live", biggest_panel_mb: 412 });
  expect((await says("panel.memory", { mb: "a lot" })).ok).toBe(false);
  cleanup();
  expect(memoryStats()).toMatchObject({ open_panels: 0, panels_mb: 0, biggest_panel: "" });
});

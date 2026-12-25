// @vitest-environment jsdom
import { fireEvent, render } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

const host = vi.hoisted(() => ({
  api: { browser_pane_set_bounds: vi.fn(async () => ({ ok: true })), browser_pane_list: vi.fn(async () => ({ panes: [] })) },
  panels: [{ plugin_id: "browser", id: "browser", entry: "index.html", version: 1, title: "Browser" }],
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
vi.mock("./usePluginPage", () => ({ usePluginPage: () => ({ src: "about:blank", linked: false }) }));
vi.mock("./pluginTheme", () => ({ usePluginThemePush: () => {} }));
vi.mock("./pluginReload", () => ({ pageBuild: () => undefined, reloadIframe: () => {}, useReloadOnPluginUpdate: () => {} }));
vi.mock("./PluginScopeBar", () => ({ PluginScopeBar: () => null }));
vi.mock("./DucktactoeChatPopup", () => ({ DucktactoeChatPopup: () => null }));
vi.mock("./PluginChatDock", () => ({ PluginChatDock: () => null, useDock: () => null }));
vi.mock("./pluginChatDockStore", () => ({ dockSnapshot: () => ({}), dropDock: () => {}, registerChatLookup: () => {} }));
vi.mock("../tabs/tabRegistryClient", () => ({ WINDOW_ID: "focus-1" }));

import { PluginWebviewPane } from "./PluginWebviewPane";
import { handleBridgeRequest } from "./bridge";
import { BRIDGE_CHANNEL } from "./constants";
import { isAgentsTab } from "./openPluginUiTab";
import { setZen } from "../utils/zen";

const TAB = "plugin:browser:browser";

afterEach(() => {
  setZen(false);
  document.body.classList.remove("focus-window");
});

it("a panel hears on load and on change whether it sits in a focus window and in zen", async () => {
  document.body.classList.add("focus-window");
  const view = render(<PluginWebviewPane tabId={TAB} />);
  const iframe = view.container.querySelector("iframe")!;
  const post = vi.spyOn(iframe.contentWindow!, "postMessage");
  const told = () => post.mock.calls
    .map((c) => (c[0] as { event?: { type?: string } }).event)
    .filter((e) => e?.type === "panel.window");
  const asked = async () => (await handleBridgeRequest(
    { pluginId: "browser", panelId: "browser", tabId: TAB, iframe } as never,
    { channel: BRIDGE_CHANNEL, id: "1", method: "window.get", params: {} } as never,
  )).result;

  fireEvent.load(iframe);
  expect(told().at(-1)).toEqual({ type: "panel.window", focus: true, zen: false });
  expect(await asked()).toEqual({ focus: true, zen: false });

  setZen(true);
  expect(told().at(-1)).toEqual({ type: "panel.window", focus: true, zen: true });
  expect(await asked()).toEqual({ focus: true, zen: true });
  view.unmount();
});

it("a tab an agent turns to another page is the agent's until the person presses something", () => {
  const view = render(<PluginWebviewPane tabId={TAB} />);
  for (const fn of host.pushes) fn({ type: "browser_tab_command", pane_id: "plugin:browser:browser~two", action: "new" });
  expect(isAgentsTab(TAB)).toBe(false);
  for (const fn of host.pushes) fn({ type: "browser_tab_command", pane_id: TAB, action: "switch", tab: "t2" });
  expect(isAgentsTab(TAB)).toBe(true);
  fireEvent.pointerDown(document.body);
  expect(isAgentsTab(TAB)).toBe(false);
  view.unmount();
});

it("a tab whose page went to another window leaves without hiding it there", () => {
  const view = render(<PluginWebviewPane tabId={TAB} />);
  for (const fn of host.pushes) fn({ type: "browser_pane_state", pane_id: TAB, wid: "focus-9" });
  host.api.browser_pane_set_bounds.mockClear();
  view.unmount();
  expect(host.api.browser_pane_set_bounds).not.toHaveBeenCalled();
});

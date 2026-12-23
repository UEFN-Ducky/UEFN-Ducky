// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";

type Prefs = Record<string, Record<string, unknown>>;
const host = vi.hoisted(() => ({
  api: { browser_pane_open: vi.fn(), plugin_prefs_get_all: vi.fn(), plugin_prefs_set: vi.fn(), duckyos_get_status: vi.fn() },
}));
vi.mock("../hooks/usePanelApi", () => ({ getApi: () => host.api, isRemote: () => false }));

const TAB = "plugin:browser:browser";

beforeEach(() => {
  vi.resetModules(); // each test is a new start: nothing loaded yet
  localStorage.clear();
  host.api.browser_pane_open.mockResolvedValue({ ok: true });
  host.api.plugin_prefs_set.mockResolvedValue({ ok: true });
  host.api.duckyos_get_status.mockResolvedValue({ ok: true, account: "a@b.c" });
});

afterEach(() => {
  vi.useRealTimers();
  vi.resetAllMocks();
});

async function open(): Promise<unknown> {
  const { handleBridgeRequest } = await import("./bridge");
  const ctx = { pluginId: "browser", panelId: "browser", tabId: TAB, iframe: null } as never;
  return handleBridgeRequest(ctx, { channel: "uefn-plugin-ui", id: "1", method: "browser.open", params: { tab: "t1", url: "" } } as never);
}

const opened = (logins: string) => expect(host.api.browser_pane_open).toHaveBeenLastCalledWith(`${TAB}::t1`, "", "", logins);
const saved = (prefs: Prefs) => host.api.plugin_prefs_get_all.mockResolvedValue({ ok: true, prefs });

it("logins are kept unless the person chose private", async () => {
  saved({});
  await open();
  opened("keep");
  // What Save wrote for everyone while the switch did nothing is nobody's choice.
  saved({ browser: { keepLogins: false }, other: { logins: "private" } });
  vi.resetModules();
  await open();
  opened("keep");
  saved({ browser: { logins: "private" } });
  vi.resetModules();
  await open();
  opened("private");
});

it("a page opened before the settings are in waits for them", async () => {
  let arrive: (v: unknown) => void = () => {};
  host.api.plugin_prefs_get_all.mockReturnValue(new Promise((done) => { arrive = done; }));
  const done = open();
  await vi.waitFor(() => expect(host.api.plugin_prefs_get_all).toHaveBeenCalled());
  expect(host.api.browser_pane_open).not.toHaveBeenCalled();
  arrive({ ok: true, prefs: { browser: { logins: "private" } } });
  await done;
  opened("private");
});

it("settings that never come don't hold the Browser: logins are kept", async () => {
  vi.useFakeTimers();
  host.api.plugin_prefs_get_all.mockReturnValue(new Promise(() => {}));
  const done = open();
  await vi.advanceTimersByTimeAsync(2900);
  expect(host.api.browser_pane_open).not.toHaveBeenCalled();
  await vi.advanceTimersByTimeAsync(200);
  await done;
  opened("keep");
});

it("after an account switch the new account's choice counts", async () => {
  saved({});
  await open();
  opened("keep");
  let arrive: (v: unknown) => void = () => {};
  host.api.plugin_prefs_get_all.mockReturnValue(new Promise((done) => { arrive = done; }));
  window.__uefnPanelPush?.({ type: "duckyos_account_changed", account: "friend@b.c" } as never);
  const done = open();
  await new Promise((later) => setTimeout(later, 20));
  expect(host.api.browser_pane_open).toHaveBeenCalledTimes(1);
  arrive({ ok: true, prefs: { browser: { logins: "private" } } });
  await done;
  opened("private");
});

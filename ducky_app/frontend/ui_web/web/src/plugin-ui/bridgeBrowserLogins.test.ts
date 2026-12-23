// @vitest-environment jsdom
import { afterEach, beforeEach, expect, it, vi } from "vitest";

type Prefs = Record<string, Record<string, unknown>>;
const host = vi.hoisted(() => ({
  api: {
    browser_pane_open: vi.fn(), plugin_prefs_get_all: vi.fn(), plugin_prefs_set: vi.fn(), duckyos_get_status: vi.fn(),
    browser_pane_logins: vi.fn() as ReturnType<typeof vi.fn> | undefined,
  },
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

async function ask(method: string, params: Record<string, unknown>, tabId = TAB, pluginId = "browser"): Promise<{ ok: boolean; result?: unknown; error?: string }> {
  const { handleBridgeRequest } = await import("./bridge");
  const ctx = { pluginId, panelId: "browser", tabId, iframe: null } as never;
  return handleBridgeRequest(ctx, { channel: "uefn-plugin-ui", id: "1", method, params } as never) as never;
}

const open = (tabId = TAB) => ask("browser.open", { tab: "t1", url: "" }, tabId);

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

it("each mix of settings gives its words", async () => {
  const { browserLoginWords } = await import("./bridge");
  const cases: [Record<string, unknown>, string][] = [
    [{}, "keep"],
    [{ keepSession: true }, "keep"],
    [{ keepSession: false }, "keep lasting"],
    [{ logins: "keep", keepSession: false }, "keep lasting"],
    [{ logins: "lock" }, "lock"],
    [{ logins: "lock", keepSession: false }, "lock lasting"],
    [{ logins: "private" }, "private"],
    [{ logins: "private", keepSession: false }, "private"],
    [{ logins: "nonsense", keepSession: "no" }, "keep"],
  ];
  for (const [prefs, words] of cases) expect(browserLoginWords(prefs, [TAB, ""])).toBe(words);
  saved({ browser: { logins: "lock", keepSession: false } });
  await open();
  opened("lock lasting");
});

it("a private window keeps no logins, whatever the settings say", async () => {
  const { browserLoginWords } = await import("./bridge");
  for (const prefs of [{}, { logins: "lock" }, { logins: "keep", keepSession: true }, { logins: "lock", keepSession: false }]) {
    expect(browserLoginWords(prefs, [`${TAB}~private`, ""])).toBe("private");
    expect(browserLoginWords(prefs, [TAB, "plugin:browser:browser~private3"])).toBe("private");
  }
  // Only the end of the id names a private window.
  expect(browserLoginWords({}, [`${TAB}~privatewindow`, ""])).toBe("keep");
  expect(browserLoginWords({}, [`${TAB}~private2::x`, ""])).toBe("keep");
  saved({ browser: { logins: "lock" } });
  await open(`${TAB}~private2`);
  expect(host.api.browser_pane_open).toHaveBeenLastCalledWith(`${TAB}~private2::t1`, "", "", "private");
});

it("browser.logins is the Browser's own, and asks the app", async () => {
  host.api.browser_pane_logins!.mockResolvedValue({ ok: true, vault: "locked" });
  expect((await ask("browser.logins", { action: "state" })).result).toEqual({ ok: true, vault: "locked" });
  await ask("browser.logins", { action: "unlock" });
  expect(host.api.browser_pane_logins).toHaveBeenLastCalledWith("unlock");
  await ask("browser.logins", { action: "fresh" });
  expect(host.api.browser_pane_logins).toHaveBeenLastCalledWith("fresh");
  expect(host.api.browser_pane_logins).toHaveBeenCalledTimes(3);

  const other = await ask("browser.logins", { action: "state" }, "plugin:notes:main", "notes");
  expect(other.ok).toBe(false);
  // Forgetting or locking them is for Ducky's settings, not a page.
  for (const action of ["forget", "lock", "setup", ""]) expect((await ask("browser.logins", { action })).ok).toBe(false);
  expect(host.api.browser_pane_logins).toHaveBeenCalledTimes(3);
});

it("an app without locked logins answers unknown", async () => {
  const fn = host.api.browser_pane_logins;
  host.api.browser_pane_logins = undefined;
  try {
    expect((await ask("browser.logins", { action: "state" })).result).toEqual({ ok: false, error: "unknown" });
  } finally {
    host.api.browser_pane_logins = fn;
  }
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

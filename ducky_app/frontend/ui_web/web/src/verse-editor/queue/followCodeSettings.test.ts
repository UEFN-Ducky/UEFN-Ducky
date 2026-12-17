import { beforeEach, describe, expect, it, vi } from "vitest";

const store = new Map<string, string>();
const localStorageMock = {
  getItem: (k: string) => (store.has(k) ? store.get(k)! : null),
  setItem: (k: string, v: string) => {
    store.set(k, String(v));
  },
  removeItem: (k: string) => {
    store.delete(k);
  },
  clear: () => {
    store.clear();
  },
};
vi.stubGlobal("localStorage", localStorageMock);
vi.stubGlobal("window", {
  dispatchEvent: () => true,
  addEventListener: () => undefined,
  removeEventListener: () => undefined,
});

const saveAgentSettings = vi.fn(async () => "ok");
// Loose like the settings the backend sends ("false" strings included).
const getSettings = vi.fn(async (): Promise<Record<string, unknown>> => ({
  follow_code_enabled: true,
  follow_code_speed: "normal",
  follow_code_split_beside_chat: true,
}));

vi.mock("../../hooks/usePanelApi", () => ({
  getApi: () => ({
    get_settings: getSettings,
    save_agent_settings: saveAgentSettings,
  }),
}));

describe("followCodeSettings persistence", () => {
  beforeEach(async () => {
    store.clear();
    saveAgentSettings.mockClear();
    getSettings.mockClear();
    getSettings.mockResolvedValue({
      follow_code_enabled: true,
      follow_code_speed: "normal",
      follow_code_split_beside_chat: true,
    });
    vi.resetModules();
  });

  it("keeps disabled in memory and saves to panel settings", async () => {
    const mod = await import("./followCodeSettings");
    mod.setFollowCodeSettings({ enabled: false });
    expect(mod.getFollowCodeSettings().enabled).toBe(false);
    expect(mod.getFollowCodeSettings().splitBesideChat).toBe(false);
    expect(mod.shouldSplitFollowTabs()).toBe(false);
    expect(saveAgentSettings).toHaveBeenCalledWith(
      expect.objectContaining({
        follow_code_enabled: false,
        follow_code_split_beside_chat: false,
      }),
    );
  });

  it("treats string false from get_settings as off", async () => {
    getSettings.mockResolvedValue({
      follow_code_enabled: "false",
      follow_code_speed: "normal",
      follow_code_split_beside_chat: "false",
    });
    const mod = await import("./followCodeSettings");
    await mod.loadFollowCodeSettings();
    expect(mod.getFollowCodeSettings().enabled).toBe(false);
    expect(mod.getFollowCodeSettings().splitBesideChat).toBe(false);
  });

  it("does not open a tab group when follow is off even if split is still on", async () => {
    const mod = await import("./followCodeSettings");
    mod.setFollowCodeSettings({ enabled: true, splitBesideChat: true });
    // Force the cache into the old trapped state (follow off, split still checked).
    mod.setFollowCodeSettings({ enabled: false, splitBesideChat: true });
    expect(mod.getFollowCodeSettings().enabled).toBe(false);
    expect(mod.shouldSplitFollowTabs()).toBe(false);
  });

  it("does not let a stale load overwrite a newer toggle", async () => {
    let resolveSettings!: (v: unknown) => void;
    getSettings.mockImplementation(
      () =>
        new Promise((resolve) => {
          resolveSettings = resolve as (v: unknown) => void;
        }),
    );
    const mod = await import("./followCodeSettings");
    const loadPromise = mod.loadFollowCodeSettings();
    mod.setFollowCodeSettings({ enabled: false });
    resolveSettings({
      follow_code_enabled: true,
      follow_code_speed: "normal",
      follow_code_split_beside_chat: true,
    });
    await loadPromise;
    expect(mod.getFollowCodeSettings().enabled).toBe(false);
  });

  it("forces follow code off once even when panel settings still say on", async () => {
    const mod = await import("./followCodeSettings");
    expect(mod.getFollowCodeSettings().enabled).toBe(false);
    await mod.loadFollowCodeSettings();
    expect(mod.getFollowCodeSettings().enabled).toBe(false);
    expect(saveAgentSettings).toHaveBeenCalledWith(
      expect.objectContaining({ follow_code_enabled: false }),
    );
    expect(localStorage.getItem("uefn-follow-code-default-off-v2")).toBe("1");
  });

  it("migrates a legacy localStorage disable into panel settings once", async () => {
    localStorage.setItem("uefn-follow-code-enabled", "false");
    const mod = await import("./followCodeSettings");
    await mod.loadFollowCodeSettings();
    expect(mod.getFollowCodeSettings().enabled).toBe(false);
    expect(saveAgentSettings).toHaveBeenCalledWith(
      expect.objectContaining({ follow_code_enabled: false }),
    );
    expect(localStorage.getItem("uefn-follow-code-migrated-v1")).toBe("1");
  });
});

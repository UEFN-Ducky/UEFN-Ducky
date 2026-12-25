// @vitest-environment jsdom
import { cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({
  contrib: {
    enabled_ids: ["browser", "translation"],
    shell_boots: [
      { plugin_id: "browser", entry: "ui/boot.js" },
      { plugin_id: "translation", entry: "boot.js" },
    ],
    ui_panels: [{ plugin_id: "browser", id: "browser", title: "Browser", entry: "ui/index.html" }],
  },
  patchPrefs: vi.fn(),
}));
vi.mock("../hooks/usePluginContributions", () => ({ usePluginContributions: () => mocks.contrib }));
vi.mock("../hooks/usePluginUiPrefs", () => ({ patchPluginUiPrefs: mocks.patchPrefs }));
vi.mock("../tabs/tabRegistryClient", () => ({
  openOrFocusTab: async (_id: string, open: () => void) => open(),
  openInBackground: async (_id: string, open: () => void) => open(),
}));
vi.mock("./bridge", () => ({ scrubPluginShellInterference: vi.fn(), setBrowserUiCover: vi.fn() }));
vi.mock("./mountChoiceDropdown", () => ({ mountChoiceDropdown: vi.fn() }));
vi.mock("./mountModelPicker", () => ({ mountModelPicker: vi.fn() }));
vi.mock("./pluginLlmAsync", () => ({ pluginLlmCompleteAsync: vi.fn() }));
vi.mock("./pluginTranslateAsync", () => ({ pluginTranslateBatchAsync: vi.fn() }));
vi.mock("./pluginCrashGuard", () => ({ handlePluginFault: vi.fn() }));

const { openPluginIds, PluginShellBootBridge } = await import("./shellBoot");
const { useOpenPluginTabsHere } = await import("./openPluginTabsHere");

const CHAT = { id: "chat:c1" };
const BROWSER = { id: "plugin:browser:browser" };
const Window = ({ tabs }: { tabs: { id: string }[] }) => <PluginShellBootBridge only={openPluginIds(tabs)} />;
const loaded = () =>
  [...document.querySelectorAll<HTMLScriptElement>("script[data-uefn-shell-boot]")].map((s) => s.dataset.pluginId);

beforeEach(() => {
  window.__duckyPluginBootCleanups = {};
});
afterEach(() => {
  cleanup();
  document.querySelectorAll("script[data-uefn-shell-boot]").forEach((s) => s.remove());
  vi.clearAllMocks();
});

describe("plugin scripts in a focus window", () => {
  it("names each plugin with an open panel once", () => {
    expect(openPluginIds([CHAT, BROWSER, { id: "plugin:browser:browser~a1" }])).toEqual(["browser"]);
  });

  it("loads the Browser's script for its tab and none without plugin tabs", () => {
    const view = render(<Window tabs={[CHAT]} />);
    expect(loaded()).toEqual([]);
    view.rerender(<Window tabs={[CHAT, BROWSER]} />);
    expect(loaded()).toEqual(["browser"]);
    const script = document.querySelector("script[data-uefn-shell-boot]");
    view.rerender(<Window tabs={[BROWSER, { id: "plugin:browser:browser~a1" }]} />);
    expect(document.querySelector("script[data-uefn-shell-boot]")).toBe(script);
  });

  it("cleans the script up when the last tab leaves", () => {
    const cleanUp = vi.fn();
    const view = render(<Window tabs={[CHAT, BROWSER]} />);
    window.__duckyPluginBootCleanups = { browser: cleanUp };
    view.rerender(<Window tabs={[CHAT]} />);
    expect(cleanUp).toHaveBeenCalledTimes(1);
    expect(loaded()).toEqual([]);
  });

  it("closing a Languages tab leaves the app's language alone", () => {
    const view = render(<Window tabs={[{ id: "plugin:translation:languages" }]} />);
    expect(loaded()).toEqual(["translation"]);
    view.rerender(<Window tabs={[CHAT]} />);
    expect(loaded()).toEqual([]);
    expect(mocks.patchPrefs).not.toHaveBeenCalled();
  });

  it("the main window still loads every plugin's script", () => {
    render(<PluginShellBootBridge />);
    expect(loaded()).toEqual(["browser", "translation"]);
  });

  it("a plugin tab asked for here opens here", async () => {
    const openTab = vi.fn();
    const Host = () => {
      useOpenPluginTabsHere(openTab);
      return null;
    };
    render(<Host />);
    window.__duckyOpenPluginUiTab!("browser", "browser", "Private", { instance: "p1" });
    await Promise.resolve();
    expect(openTab).toHaveBeenCalledWith(
      { id: "plugin:browser:browser~p1", kind: "plugin", name: "Private" },
      { activate: true },
    );
  });
});

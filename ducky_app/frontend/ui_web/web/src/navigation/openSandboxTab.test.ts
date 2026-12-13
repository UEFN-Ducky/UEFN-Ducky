// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  SANDBOX_SELECT_EVENT,
  SANDBOX_TAB_KIND,
  canOpenSandboxTab,
  registerOpenSandboxTab,
  requestOpenSandboxTab,
  sandboxTabId,
  takeSandboxTarget,
} from "./openSandboxTab";
import { openPanelRoute } from "./openPanelRoute";

const remote = vi.hoisted(() => ({ value: false }));
vi.mock("../hooks/usePanelApi", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../hooks/usePanelApi")>()),
  isRemote: () => remote.value,
}));

afterEach(() => {
  takeSandboxTarget();
  remote.value = false;
});

describe("openSandboxTab", () => {
  it("has one tab id", () => {
    expect(sandboxTabId()).toBe("sandbox:main");
  });

  it("keeps the target until taken", () => {
    const open = vi.fn();
    const stop = registerOpenSandboxTab(open);
    const heard: unknown[] = [];
    const onSelect = (e: Event) => heard.push((e as CustomEvent).detail);
    window.addEventListener(SANDBOX_SELECT_EVENT, onSelect);
    requestOpenSandboxTab({ conv_id: "c1", name: "web", pane: "logs" });
    expect(open).toHaveBeenCalledTimes(1);
    expect(heard).toEqual([{ conv_id: "c1", name: "web", pane: "logs" }]);
    expect(takeSandboxTarget()).toEqual({ conv_id: "c1", name: "web", pane: "logs" });
    expect(takeSandboxTarget()).toBeNull();
    window.removeEventListener(SANDBOX_SELECT_EVENT, onSelect);
    stop();
  });

  it("no target opens the tab, keeps nothing and fires no select", () => {
    const open = vi.fn();
    const stop = registerOpenSandboxTab(open);
    const onSelect = vi.fn();
    window.addEventListener(SANDBOX_SELECT_EVENT, onSelect);
    requestOpenSandboxTab();
    expect(open).toHaveBeenCalledTimes(1);
    expect(onSelect).not.toHaveBeenCalled();
    expect(takeSandboxTarget()).toBeNull();
    window.removeEventListener(SANDBOX_SELECT_EVENT, onSelect);
    stop();
  });

  it("with no opener registered it does nothing", () => {
    expect(canOpenSandboxTab()).toBe(false);
    expect(() => requestOpenSandboxTab()).not.toThrow();
    const stop = registerOpenSandboxTab(() => {});
    expect(canOpenSandboxTab()).toBe(true);
    stop();
    expect(canOpenSandboxTab()).toBe(false);
  });
});

describe("sandbox tab kind", () => {
  it("a focus window parses and builds the tab", async () => {
    const { focusIdToEditorTab, parseFocusId } = await import("../hooks/useFocusWindow");
    expect(parseFocusId("sandbox:main")).toEqual({ kind: "sandbox" });
    expect(focusIdToEditorTab("sandbox:main", "")).toEqual({ id: "sandbox:main", kind: "sandbox", name: "Sandbox" });
  });

  it("restores a sandbox tab once", async () => {
    const { validateSnapshot } = await import("../hooks/useEditorWorkspace");
    const tab = { id: "sandbox:main", kind: SANDBOX_TAB_KIND, name: "Sandbox" };
    const { openTabs } = validateSnapshot({ openTabs: [tab, { ...tab }] } as Parameters<typeof validateSnapshot>[0], [], new Set());
    expect(openTabs).toEqual([{ id: "sandbox:main", kind: "sandbox", name: "Sandbox" }]);
  });
});

describe("sandbox route", () => {
  it("opens the tab and selects the chat's sandbox", () => {
    const open = vi.fn();
    const stop = registerOpenSandboxTab(open);
    expect(openPanelRoute("sandbox", "c9")).toEqual({ ok: true, route: "sandbox", item_id: "c9" });
    expect(open).toHaveBeenCalledTimes(1);
    expect(takeSandboxTarget()).toEqual({ conv_id: "c9" });
    expect(openPanelRoute("sandbox")).toEqual({ ok: true, route: "sandbox" });
    expect(takeSandboxTarget()).toBeNull();
    stop();
  });

  it("on a phone it answers that the tab opens on the PC", () => {
    remote.value = true;
    const open = vi.fn();
    const stop = registerOpenSandboxTab(open);
    expect(openPanelRoute("sandbox", "c9")).toEqual({ ok: false, route: "sandbox", error: "The Sandbox tab opens on the PC." });
    expect(open).not.toHaveBeenCalled();
    stop();
  });
});

// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import {
  SANDBOX_SELECT_EVENT,
  SANDBOX_TAB_KIND,
  canOpenSandboxTab,
  registerOpenSandboxTab,
  requestOpenSandboxTab,
  resolveSandboxRoute,
  sandboxLimitsInfo,
  sandboxTabId,
  sandboxTargetFromItem,
  takeSandboxTarget,
} from "./openSandboxTab";
import type { SandboxOverview, SandboxRow } from "../types/panel";

const row = (id: string, kind: SandboxRow["kind"], name: string, extra: Partial<SandboxRow> = {}): SandboxRow =>
  ({ id, kind, name, state: "running", budget: "containers", updated: 0, ...extra });
const ROWS: SandboxRow[] = [
  row("sb-1", "sandbox", "Chat one", { conv_id: "c1" }),
  row("app-1", "app", "web", { conv_id: "c1" }),
  row("stack-1", "stack", "shop", { conv_id: "c1", project: "p1" }),
  row("svc-1", "container", "shop-db", { conv_id: "c1", project: "p1", parent_id: "stack-1" }),
  row("sb-2", "sandbox", "Chat two", { conv_id: "c2" }),
];
const at = (row_id: string) => ({ tab: "sandboxes", view: "rows", row_id });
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

  it("a limits target with no chat opens the tab with the popover", () => {
    const open = vi.fn();
    const stop = registerOpenSandboxTab(open);
    const onSelect = vi.fn();
    window.addEventListener(SANDBOX_SELECT_EVENT, onSelect);
    requestOpenSandboxTab({ conv_id: "", pane: "limits" });
    expect(open).toHaveBeenCalledTimes(1);
    expect(onSelect).toHaveBeenCalledTimes(1);
    expect(takeSandboxTarget()).toEqual({ conv_id: "", pane: "limits" });
    const ov = { os: "linux", budgets: [{ kind: "apps", auto: true, memory_mb: 2048, cpus: 2 }] } as unknown as SandboxOverview;
    expect(sandboxLimitsInfo(ov, { sandbox_idle_stop_minutes: 20 })).toEqual({ os: "linux", budgets: ov.budgets, idle_stop_minutes: 20 });
    expect(sandboxLimitsInfo(ov, null).idle_stop_minutes).toBe(10);
    window.removeEventListener(SANDBOX_SELECT_EVENT, onSelect);
    stop();
  });

  it("an empty target keeps nothing", () => {
    requestOpenSandboxTab({ conv_id: "", pane: "logs" });
    expect(takeSandboxTarget()).toBeNull();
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

describe("resolveSandboxRoute", () => {
  it("selects a chat's sandbox, a named row, a row id and a project", () => {
    expect(resolveSandboxRoute({ conv_id: "c1" }, ROWS)).toEqual(at("sb-1"));
    // Apps › Logs of … keeps its pane, so the view opens on Logs.
    expect(resolveSandboxRoute({ conv_id: "c1", name: "web", pane: "logs" }, ROWS)).toEqual({ ...at("app-1"), pane: "logs" });
    expect(resolveSandboxRoute({ row_id: "svc-1" }, ROWS)).toEqual(at("svc-1"));
    expect(resolveSandboxRoute({ project: "p1" }, ROWS)).toEqual(at("stack-1"));
  });

  it("a closed chat, a retired id or an unknown project shows as missing, never another row", () => {
    expect(resolveSandboxRoute({ conv_id: "gone" }, ROWS)).toEqual(at("missing:gone/"));
    expect(resolveSandboxRoute({ conv_id: "c2", name: "web" }, ROWS)).toEqual(at("missing:c2/web"));
    expect(resolveSandboxRoute({ row_id: "old-7" }, ROWS)).toEqual(at("old-7"));
    expect(resolveSandboxRoute({ project: "p9" }, ROWS)).toEqual(at("missing:project:p9"));
    expect(resolveSandboxRoute({ conv_id: "c1" }, [])).toEqual(at("missing:c1/"));
  });

  it("reads a deep link or a chat id", () => {
    expect(sandboxTargetFromItem("#/sandbox/stacks?project=p%201")).toEqual({ project: "p 1" });
    expect(sandboxTargetFromItem("#/sandbox/stacks?other=1")).toBeUndefined();
    expect(sandboxTargetFromItem(" c1 ")).toEqual({ conv_id: "c1" });
    expect(sandboxTargetFromItem("")).toBeUndefined();
  });
});

describe("sandbox route", () => {
  it("a project deep link selects that project", () => {
    const stop = registerOpenSandboxTab(() => {});
    openPanelRoute("sandbox", "#/sandbox/stacks?project=p1");
    expect(takeSandboxTarget()).toEqual({ project: "p1" });
    stop();
  });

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

// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import type { ComponentProps, ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { EditorLayoutState, EditorTab } from "../types/panel";

const mocks = vi.hoisted(() => ({
  api: { close_this_window: vi.fn(), minimize_window: vi.fn(), toggle_maximize: vi.fn(async () => true) },
  chrome: vi.fn(),
  openPalette: vi.fn(),
  openSettings: vi.fn(),
  dirtyPaths: new Set<string>(),
}));
vi.mock("../hooks/usePanelApi", async (orig) => ({
  ...(await orig<typeof import("../hooks/usePanelApi")>()),
  getApi: () => mocks.api,
  isRemote: () => false,
}));
vi.mock("../remote/ownWindow", () => ({ ownWindow: { chrome: mocks.chrome } }));
vi.mock("../contexts/QuickOpenBridge", () => ({ useQuickOpenBridge: () => ({ openPalette: mocks.openPalette }) }));
vi.mock("../navigation/openSettingsTab", async (orig) => ({
  ...(await orig<typeof import("../navigation/openSettingsTab")>()),
  requestOpenSettings: mocks.openSettings,
}));
vi.mock("../verse-editor/VerseEditorProvider", () => ({
  useVerseEditorOptional: () => ({ dirtyPaths: mocks.dirtyPaths }),
}));
vi.mock("./editor/FileTabHoverCard", () => ({ FileTabHoverCard: ({ children }: { children: ReactNode }) => <>{children}</> }));

Element.prototype.scrollIntoView ??= function scrollIntoView() {};
(globalThis as { ResizeObserver?: unknown }).ResizeObserver ??= class {
  observe() {}
  unobserve() {}
  disconnect() {}
};

const { FocusHeaderBar } = await import("./FocusHeaderBar");
const { setZen } = await import("../utils/zen");

const TABS: EditorTab[] = [
  { id: "changes:main", kind: "changes", name: "Ledger" },
  { id: "file:content/a.txt", kind: "file", name: "a.txt", path: "Content/a.txt" },
  { id: "workflows:main", kind: "workflows", name: "Workflows" },
];
// The groups' own order is not the one on screen.
const LAYOUT: EditorLayoutState = {
  root: {
    type: "split",
    id: "s",
    axis: "row",
    sizes: [0.5, 0.5],
    children: [{ type: "group", groupId: "left" }, { type: "group", groupId: "right" }],
  },
  groups: {
    right: { id: "right", tabIds: ["workflows:main"], activeTabId: "workflows:main" },
    left: { id: "left", tabIds: ["changes:main", "file:content/a.txt"], activeTabId: "changes:main" },
  },
  focusedGroupId: "left",
};

function renderRow(props: Partial<ComponentProps<typeof FocusHeaderBar>> = {}) {
  const handlers = {
    onCloseWindow: vi.fn(),
    onCloseTab: vi.fn(),
    onFocusGroup: vi.fn(),
    onActivateTab: vi.fn(),
    onReorderTabs: vi.fn(),
    onSaveTab: vi.fn(),
    onToggleGroupLock: vi.fn(),
  };
  const { container } = render(
    <FocusHeaderBar
      hasProject
      layout={LAYOUT}
      openTabs={TABS}
      allChats={[]}
      runningChatIds={new Set()}
      {...handlers}
      {...props}
    />,
  );
  return { ...handlers, row: container.querySelector<HTMLElement>(".focus-row")! };
}

const tabIds = (el: ParentNode) => [...el.querySelectorAll("[data-tab-id]")].map((t) => t.getAttribute("data-tab-id"));
const openRowMenu = (row: HTMLElement) => fireEvent.contextMenu(row.querySelector(".focus-row-free")!);

afterEach(() => {
  cleanup();
  act(() => setZen(false));
  mocks.dirtyPaths.clear();
  vi.clearAllMocks();
});

describe("a focus window's row", () => {
  it("shows both groups' tabs left to right, and only the window's buttons beside them", () => {
    const { row } = renderRow();
    expect([...row.querySelectorAll(".focus-row-group")].map(tabIds)).toEqual([
      ["changes:main", "file:content/a.txt"],
      ["workflows:main"],
    ]);
    const beside = [...row.querySelectorAll("button")].filter((b) => !b.closest(".editor-tab"));
    expect(beside.map((b) => b.title)).toEqual(["Zen mode (F11)", "Minimize", "Maximize", "Close"]);
  });

  it("a click on another group's tab focuses that group", () => {
    const { row, onFocusGroup, onActivateTab } = renderRow();
    const tab = row.querySelector('[data-tab-id="workflows:main"]')!;
    fireEvent.mouseDown(tab);
    fireEvent.click(tab);
    expect(onFocusGroup).toHaveBeenCalledWith("right");
    expect(onActivateTab).toHaveBeenCalledWith("right", "workflows:main");
  });

  it("is a title bar only on its free part, and not in zen", () => {
    const { row } = renderRow();
    const free = row.querySelector(".focus-row-free")!;
    expect(free.matches(".app-header.drag-region")).toBe(true);
    expect(row.querySelector(".focus-row-tabs")!.closest(".drag-region")).toBeNull();
    act(() => setZen(true));
    expect(free.classList.contains("drag-region")).toBe(false);
  });

  it("the zen button covers the monitor; in zen Maximize gives the window back", () => {
    renderRow();
    fireEvent.click(screen.getByTitle("Zen mode (F11)"));
    expect(mocks.chrome).toHaveBeenLastCalledWith("fullscreen", true);
    expect(screen.getByTitle("Leave zen mode (F11)")).toBeTruthy();
    fireEvent.click(screen.getByTitle("Restore"));
    expect(mocks.chrome).toHaveBeenLastCalledWith("fullscreen", false);
    expect(mocks.api.toggle_maximize).not.toHaveBeenCalled();
  });
});

describe("right-click on the row", () => {
  it("lists what the old header had, each with an icon; Save all is off when nothing is unsaved", () => {
    const { row, onCloseWindow } = renderRow();
    openRowMenu(row);
    const rows = [...document.querySelectorAll(".context-menu-item")];
    expect(rows.map((el) => el.querySelector(".context-menu-label")?.textContent)).toEqual([
      "Zen mode (F11)",
      "Search (Ctrl+P)",
      "Save all",
      "Close saved",
      "Close all",
      "Lock this group",
      "Settings",
      "Move the tabs back to the main window",
    ]);
    expect(rows.every((el) => el.querySelector(".context-menu-icon svg"))).toBe(true);
    expect((rows[2] as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(rows[7]);
    expect(onCloseWindow).toHaveBeenCalledTimes(1);
  });

  it("saves the unsaved tabs, closes the saved ones, locks the focused group", () => {
    mocks.dirtyPaths.add("content/a.txt");
    const { row, onSaveTab, onCloseTab, onToggleGroupLock } = renderRow();
    const pick = (label: string) => {
      openRowMenu(row);
      const found = [...document.querySelectorAll<HTMLButtonElement>(".context-menu-item")].find(
        (el) => el.querySelector(".context-menu-label")?.textContent === label,
      )!;
      fireEvent.click(found);
    };
    pick("Save all");
    expect(onSaveTab.mock.calls.map(([tab]) => tab.id)).toEqual(["file:content/a.txt"]);
    pick("Close saved");
    expect(onCloseTab.mock.calls).toEqual([["changes:main"], ["workflows:main"]]);
    pick("Lock this group");
    expect(onToggleGroupLock).toHaveBeenCalledWith("left");
  });

  it("a right-click on a tab keeps the tab's own menu", () => {
    const { row } = renderRow();
    fireEvent.contextMenu(row.querySelector('[data-tab-id="changes:main"]')!);
    const labels = [...document.querySelectorAll(".context-menu-label")].map((el) => el.textContent);
    expect(labels).toContain("Close");
    expect(labels).not.toContain("Zen mode (F11)");
  });
});

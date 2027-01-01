// @vitest-environment jsdom
import { renderHook } from "@testing-library/react";
import { expect, it, vi } from "vitest";

vi.mock("../tabs/tabRegistryClient", () => ({
  WINDOW_ID: "focus-1",
  openOrFocusTab: async (_id: string, open: () => void) => open(),
}));

import { requestOpenChangesTab } from "./openChangesTab";
import { requestOpenProjectFile } from "./openChatReference";
import { requestOpenPlanTab } from "./openPlanTab";
import { requestOpenSandboxTab } from "./openSandboxTab";
import { useOpenTabsHere } from "./openTabsHere";
import { requestOpenTerminalTab } from "./openTerminalTab";
import { requestOpenUsageTab } from "./openUsageTab";
import { requestOpenWorkflowsTab } from "./openWorkflowsTab";

it("a chat's buttons open their tabs in a pop-out window too, and stop with it", async () => {
  const openTab = vi.fn();
  const openFile = vi.fn();
  const openTerminal = vi.fn(async () => true);
  const view = renderHook(() => useOpenTabsHere(openTab, openFile, openTerminal));
  requestOpenChangesTab();
  requestOpenWorkflowsTab();
  requestOpenSandboxTab(undefined);
  requestOpenPlanTab({ chatId: "c1", title: "Ship it" });
  requestOpenUsageTab({ providerId: "openai" });
  expect(openTab.mock.calls.map(([tab]) => [tab.kind, tab.name])).toEqual([
    ["changes", "Ledger"],
    ["workflows", "Workflows"],
    ["sandbox", "Sandbox"],
    ["plan", "Ship it"],
    ["usage", "openai usage"],
  ]);
  expect(requestOpenProjectFile("Content/Verse/a.verse")).toBe(true);
  expect(openFile).toHaveBeenCalledWith("Content/Verse/a.verse", "a.verse");
  expect(await requestOpenTerminalTab("s1")).toBe(true);
  view.unmount();
  expect(await requestOpenTerminalTab("s1")).toBe(false);
});

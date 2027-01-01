import { useEffect } from "react";
import { openOrFocusTab } from "../tabs/tabRegistryClient";
import {
  changesTabId,
  duckyProfileTabId,
  planTabId,
  usageTabId,
  workflowsTabId,
  type EditorTab,
} from "../types/panel";
import { registerOpenChangesTab } from "./openChangesTab";
import { registerOpenProjectFile } from "./openChatReference";
import { registerOpenDuckyProfileTab } from "./openDuckyProfileTab";
import { registerOpenPlanTab } from "./openPlanTab";
import { registerOpenSandboxTab, SANDBOX_TAB_KIND, sandboxTabId } from "./openSandboxTab";
import { registerOpenTerminalTab } from "./openTerminalTab";
import { registerOpenUsageTab } from "./openUsageTab";
import { registerOpenWorkflowsTab } from "./openWorkflowsTab";

type OpenTab = (tab: EditorTab, options?: { activate?: boolean }) => void;

/** The tabs a chat's buttons ask for (Ledger, Workflows, Sandbox, a plan, a terminal, a file…) in
 * a pop-out window: they come to the front where they are open, else open here. Without these
 * openers every such press in a pop-out window did nothing. */
export function useOpenTabsHere(
  openTab: OpenTab,
  openFile: (path: string, name: string) => void,
  openTerminal: (sessionId: string) => Promise<boolean>,
): void {
  useEffect(() => {
    const show = (tab: EditorTab) => void openOrFocusTab(tab.id, () => openTab(tab, { activate: true }));
    const stops = [
      registerOpenChangesTab(() => show({ id: changesTabId(), kind: "changes", name: "Ledger" })),
      registerOpenWorkflowsTab(() => show({ id: workflowsTabId(), kind: "workflows", name: "Workflows" })),
      registerOpenSandboxTab(() => show({ id: sandboxTabId(), kind: SANDBOX_TAB_KIND, name: "Sandbox" })),
      registerOpenPlanTab(({ chatId, title, projectRoot }) =>
        show({ id: planTabId(chatId), kind: "plan", name: title?.trim() || "Plan", chatId, ...(projectRoot !== undefined ? { projectRoot } : {}) })),
      registerOpenUsageTab(({ providerId, label }) =>
        show({ id: usageTabId(providerId), kind: "usage", name: `${label?.trim() || providerId} usage`, path: providerId.trim().toLowerCase() })),
      registerOpenDuckyProfileTab(({ profileId, name, duckyStyle }) =>
        show({ id: duckyProfileTabId(profileId), kind: "ducky-profile", name: name || "Ducky", path: profileId, duckyStyle })),
    ];
    return () => stops.forEach((stop) => stop());
  }, [openTab]);
  useEffect(() => registerOpenProjectFile(openFile), [openFile]);
  useEffect(() => registerOpenTerminalTab(openTerminal), [openTerminal]);
}

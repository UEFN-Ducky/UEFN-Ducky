import { lazy, memo, Suspense, useEffect, useState } from "react";
import type { ChatTab, EditorGroup, EditorTab, FolderItem, SandboxReply, SandboxRoute, SandboxRow } from "../types/panel";
import { duckyProfileIdFromTab } from "../types/panel";
import { FileEditorPane } from "./FileEditorPane";
import { ChatPane } from "./ChatPane";
import { EditorTabHosts, EditorTabSlot, useEditorTabHosts } from "./EditorTabHosts";
import { ProviderUsageReport } from "./usage/ProviderUsageReport";
import { PluginWebviewPane } from "../plugin-ui";
import { DucktactoeChatShell } from "../plugin-ui/DucktactoeChatShell";
import { isDucktactoeChat } from "../plugin-ui/ducktactoeBoardChat";
import { VerseTranslatedPane } from "./VerseTranslatedPane";
import { DuckyProfileTabPane } from "./ducky/DuckyProfileTabPane";
import { useTerminalsSettings } from "../contexts/TerminalsSettingsContext";
import { getApi } from "../hooks/usePanelApi";
import {
  SANDBOX_LIMITS_PANE,
  SANDBOX_SELECT_EVENT,
  SANDBOX_TAB_KIND,
  resolveSandboxRoute,
  sandboxLimitsInfo,
  takeSandboxTarget,
} from "../navigation/openSandboxTab";
import { SANDBOX_APP_TAB_KIND } from "../navigation/openSandboxAppTab";
import { SandboxAppPane } from "./SandboxAppPane";
import type { BudgetPatch, LimitsInfo } from "../views/sandbox/LimitsPopover";

const ChangesView = lazy(() => import("./changes/ChangesView").then((m) => ({ default: m.ChangesView })));
// Loaded when first opened: xterm (~280 KB) and Settings (~190 KB) kept the phone parsing
// them before the first chat could show.
const TerminalPane = lazy(() => import("../terminal/TerminalPane").then((m) => ({ default: m.TerminalPane })));
const SettingsView = lazy(() => import("../views/SettingsView").then((m) => ({ default: m.SettingsView })));
// The plan editor (lexical) loads when a plan tab first shows, not at start-up.
const PlanPane = lazy(() => import("./PlanPane").then((m) => ({ default: m.PlanPane })));
const AutomationsView = lazy(() =>
  import("../automations/AutomationsView").then((m) => ({ default: m.AutomationsView })),
);

const SandboxView = lazy(() => import("../views/SandboxView").then((m) => ({ default: m.SandboxView })));
const LimitsPopover = lazy(() => import("../views/sandbox/LimitsPopover").then((m) => ({ default: m.LimitsPopover })));

async function listSandboxRows(): Promise<SandboxRow[]> {
  const api = getApi();
  const all: SandboxRow[] = [];
  let cursor = "";
  for (let page = 0; page < 20 && api?.sandbox_rows; page++) {
    const reply = await api.sandbox_rows(cursor, 100, "");
    if (!reply.ok) break;
    all.push(...reply.items);
    if (!reply.next_cursor) break;
    cursor = reply.next_cursor;
  }
  return all;
}

/** The Sandbox tab: the view, bound to openSandboxTab's target (a row, a chat's sandbox, a
 *  project) and to the budgets popover a chat-less `{pane: "limits"}` asks for. */
function SandboxTabPane() {
  const [route, setRoute] = useState<SandboxRoute | null>(null);
  const [limits, setLimits] = useState<LimitsInfo | null>(null);
  useEffect(() => {
    let live = true;
    const apply = async () => {
      const t = takeSandboxTarget();
      if (!t) return;
      const api = getApi();
      if (t.pane === SANDBOX_LIMITS_PANE && !t.conv_id && !t.row_id && !t.project) {
        const [ov, settings] = await Promise.all([
          api?.sandbox_overview?.().catch(() => null),
          api?.get_settings?.().catch(() => null),
        ]);
        if (live && ov?.ok) setLimits(sandboxLimitsInfo(ov, settings));
        return;
      }
      const rows = await listSandboxRows().catch(() => []);
      if (live) setRoute(resolveSandboxRoute(t, rows));
    };
    void apply();
    const onSelect = () => void apply();
    window.addEventListener(SANDBOX_SELECT_EVENT, onSelect);
    return () => {
      live = false;
      window.removeEventListener(SANDBOX_SELECT_EVENT, onSelect);
    };
  }, []);
  const setBudget = (patch: BudgetPatch) =>
    (getApi()?.sandbox_set_budget?.(patch) ??
      Promise.resolve({ ok: false, error: "This Ducky can't set sandbox budgets yet.", fix: "Update Ducky." })) as Promise<SandboxReply<object>>;
  return (
    <Suspense fallback={<p className="aw-empty-hint">Loading sandboxes…</p>}>
      <SandboxView route={route} />
      {limits ? (
        <LimitsPopover info={limits} setBudget={setBudget} openWslSettings={async () => getApi()?.wsl_open_settings?.()} onClose={() => setLimits(null)} />
      ) : null}
    </Suspense>
  );
}

/** What every tab gets from the window, whichever group it is in. */
export interface EditorTabContentProps {
  variant: "default" | "focus";
  allChats: ChatTab[];
  folders: FolderItem[];
  contextFilePath?: string;
  runningChatIds: Set<string>;
  onOpenChat: (chat: ChatTab) => void;
  onOpenFile?: (path: string, name: string, options?: { line?: number }) => void;
  onOpenPlan?: (chatId: string, title?: string) => void;
  onDismissChatAlert?: (chatId: string) => void;
  onCloseTab: (tabId: string) => void;
}

/** What one tab shows. `visible`: it is the active tab of its group. A move to another group
 * changes none of this, so a tab that only moves isn't drawn again. */
export const EditorTabContent = memo(function EditorTabContent({
  tab: activeTab,
  visible,
  variant,
  allChats,
  folders,
  contextFilePath,
  runningChatIds,
  onOpenChat,
  onOpenFile,
  onOpenPlan,
  onDismissChatAlert,
  onCloseTab,
}: EditorTabContentProps & { tab: EditorTab; visible: boolean }) {
  const { enabled: terminalsEnabled } = useTerminalsSettings();
  if (activeTab.kind === "file" && activeTab.path) {
    return <FileEditorPane relativePath={activeTab.path} variant={variant} />;
  }
  if (activeTab.kind === "chat" && activeTab.chatId) {
    const found = allChats.find((c) => c.id === activeTab.chatId);
    // The row itself when nothing is added, so the memoized pane sees the same chat.
    const chat: ChatTab = found
      ? (found.isGroup || !activeTab.isGroup ? found : { ...found, isGroup: true })
      : {
          id: activeTab.chatId,
          name: activeTab.name,
          duckyStyle: activeTab.duckyStyle,
          isGroup: Boolean(activeTab.isGroup),
        };
    if (isDucktactoeChat(chat)) {
      return (
        <DucktactoeChatShell
          key={chat.id}
          chat={chat}
          visible={visible}
          allChats={allChats}
          folders={folders}
          contextFilePath={contextFilePath}
          runningChatIds={runningChatIds}
          variant={variant}
          onOpenChat={onOpenChat}
          onOpenFile={onOpenFile}
          onOpenPlan={onOpenPlan}
          onDismissChatAlert={onDismissChatAlert}
        />
      );
    }
    return (
      <ChatPane
        key={chat.id}
        chat={chat}
        visible={visible}
        variant={variant}
        allChats={allChats}
        folders={folders}
        contextFilePath={contextFilePath}
        onOpenChat={onOpenChat}
        onOpenFile={onOpenFile}
        onOpenPlan={onOpenPlan}
        isAgentRunning={runningChatIds.has(chat.id)}
        onEngage={onDismissChatAlert ? () => onDismissChatAlert(chat.id) : undefined}
      />
    );
  }
  if (activeTab.kind === "plan" && activeTab.chatId) {
    const chat =
      allChats.find((c) => c.id === activeTab.chatId) ??
      ({ id: activeTab.chatId, name: activeTab.name } as ChatTab);
    return (
      <Suspense fallback={<div className="plan-pane" />}>
        <PlanPane
          chatId={chat.id}
          chatName={activeTab.name || chat.name}
          projectRoot={activeTab.projectRoot}
          onOpenChat={onOpenChat}
        />
      </Suspense>
    );
  }
  if (activeTab.kind === "usage" && activeTab.path) {
    const label = activeTab.name.replace(/\s+usage$/i, "") || activeTab.path;
    return (
      <div className="provider-usage-tab-pane">
        <ProviderUsageReport providerId={activeTab.path} label={label} days={7} />
      </div>
    );
  }
  if (activeTab.kind === "terminal" && activeTab.terminalSessionId && activeTab.terminalWsUrl) {
    if (!terminalsEnabled) return null;
    return (
      <Suspense fallback={null}>
        <TerminalPane
          sessionId={activeTab.terminalSessionId}
          wsUrl={activeTab.terminalWsUrl}
          visible
          variant={variant}
        />
      </Suspense>
    );
  }
  if (activeTab.kind === "settings") {
    return (
      <Suspense fallback={null}>
        <SettingsView />
      </Suspense>
    );
  }
  if (activeTab.kind === "changes") {
    return (
      <Suspense fallback={<p className="changes-empty">Loading ledger…</p>}>
        <ChangesView allChats={allChats} onOpenFile={onOpenFile} onOpenChat={onOpenChat} />
      </Suspense>
    );
  }
  if (activeTab.kind === "workflows") {
    return (
      <Suspense fallback={<p className="aw-empty-hint">Loading workflows…</p>}>
        <AutomationsView />
      </Suspense>
    );
  }
  if (activeTab.kind === SANDBOX_TAB_KIND) {
    return <SandboxTabPane />;
  }
  if (activeTab.kind === SANDBOX_APP_TAB_KIND) {
    return (
      <SandboxAppPane key={activeTab.id} tabId={activeTab.id} title={activeTab.name} visible={visible} ownWindow={variant === "focus"} />
    );
  }
  if (activeTab.kind === "plugin") {
    return (
      <PluginWebviewPane
        key={activeTab.id}
        tabId={activeTab.id}
        visible={visible}
        chatOverlay={{
          allChats,
          runningChatIds,
          onOpenChat,
          onOpenFile,
          onOpenPlan,
          onDismissChatAlert,
        }}
      />
    );
  }
  if (activeTab.kind === "verse-translated" && activeTab.path) {
    return <VerseTranslatedPane relativePath={activeTab.path} />;
  }
  if (activeTab.kind === "ducky-profile") {
    const profileId = activeTab.path || duckyProfileIdFromTab(activeTab.id);
    if (!profileId) return null;
    return (
      <DuckyProfileTabPane
        profileId={profileId}
        onCloseTab={() => onCloseTab(activeTab.id)}
      />
    );
  }
  return null;
});

export interface EditorTabAreaProps extends EditorTabContentProps {
  group: EditorGroup;
  /** The group's open tabs, in order. */
  tabs: EditorTab[];
  activeTab: EditorTab | undefined;
}

function EditorTabSlots({ group, tabs, activeTab }: Pick<EditorTabAreaProps, "group" | "tabs" | "activeTab">) {
  const keys = useEditorTabHosts()!.keys;
  // By key, not in the tabs' order: only one is seen at a time, and a slot that React moves on
  // a reorder would load the page in it again.
  const slots = (activeTab && !tabs.includes(activeTab) ? [...tabs, activeTab] : tabs)
    .flatMap((tab) => {
      const hostKey = keys.get(tab.id);
      return hostKey ? [{ tab, hostKey }] : [];
    })
    .sort((a, b) => (a.hostKey < b.hostKey ? -1 : 1));
  return (
    <>
      {slots.map(({ tab, hostKey }) => (
        <EditorTabSlot key={hostKey} hostKey={hostKey} tab={tab} groupId={group.id} active={tab.id === group.activeTabId} />
      ))}
      {activeTab ? null : <div className="editor-group-empty">Drop a tab here</div>}
    </>
  );
}

/** What a group's tabs show, below its row of tabs: a slot for each tab that is drawn. The
 * tabs themselves are drawn by the `EditorTabHosts` around all groups, or by one of its own
 * when the group stands alone. */
export function EditorTabArea({ group, tabs, activeTab, ...content }: EditorTabAreaProps) {
  const slots = <EditorTabSlots group={group} tabs={tabs} activeTab={activeTab} />;
  if (useEditorTabHosts()) return slots;
  return (
    <EditorTabHosts
      groups={[group]}
      tabs={tabs}
      renderTab={(tab, visible) => <EditorTabContent {...content} tab={tab} visible={visible} />}
    >
      {slots}
    </EditorTabHosts>
  );
}

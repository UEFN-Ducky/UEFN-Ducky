import { lazy, memo, Suspense, useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import type { EditorDropZone, EditorGroup, EditorTab } from "../types/panel";
import { EditorTabs } from "./EditorTabs";
import { MobileTabSwitcher, useHeaderTabsSlot } from "./MobileTabSwitcher";
import { useNarrowLayout } from "../hooks/useNarrowLayout";
import { FileEditorPane } from "./FileEditorPane";
import { ChatPane } from "./ChatPane";
import { ProviderUsageReport } from "./usage/ProviderUsageReport";
import { PluginWebviewPane } from "../plugin-ui";
import { backgroundMountVersion, subscribeBackgroundMounts, wantsBackgroundMount } from "../plugin-ui/openPluginUiTab";
import { DucktactoeChatShell } from "../plugin-ui/DucktactoeChatShell";
import { isDucktactoeChat } from "../plugin-ui/ducktactoeBoardChat";
import { VerseTranslatedPane } from "./VerseTranslatedPane";
import { DuckyProfileTabPane } from "./ducky/DuckyProfileTabPane";
import { useTerminalsSettings } from "../contexts/TerminalsSettingsContext";
import { duckyProfileIdFromTab } from "../types/panel";
import { dropZoneFromPointer } from "../utils/editorLayoutOps";
import { getEditorTabDragData, getEditorTabGroupDragData, handleExternalTabDrop, isEditorTabDrag, markEditorTabDropped } from "../utils/editorTabDrag";
import { useDragOverlayIdle } from "../hooks/useDragOverlayIdle";
import { getApi } from "../hooks/usePanelApi";
import {
  SANDBOX_LIMITS_PANE,
  SANDBOX_SELECT_EVENT,
  SANDBOX_TAB_KIND,
  resolveSandboxRoute,
  sandboxLimitsInfo,
  takeSandboxTarget,
} from "../navigation/openSandboxTab";
import type { SandboxReply, SandboxRoute, SandboxRow } from "../types/panel";
import type { LimitsInfo } from "../views/sandbox/LimitsPopover";
import { dragHasOsFiles, isChatAttachDropTarget, OPEN_EXTERNAL_TARGET } from "../utils/osFileDrag";
import type { ChatTab, FolderItem } from "../types/panel";
import {
  getSidebarEditorDropPreview,
  subscribeSidebarEditorDropPreview,
} from "../utils/sidebarDragOut";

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
  const setBudget = (patch: Record<string, number>) =>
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

/** Tabs kept mounted (hidden) once visited: a chat keeps its history and scroll, a
 * plugin panel keeps running instead of restarting on every tab switch. */
const keepsAlive = (tab: EditorTab) => tab.kind === "chat" || tab.kind === "plugin";

interface EditorGroupPaneProps {
  group: EditorGroup;
  openTabs: EditorTab[];
  isFocused: boolean;
  /** The editor area is split into more than one pane. */
  split?: boolean;
  variant?: "default" | "focus";
  allChats: ChatTab[];
  folders?: FolderItem[];
  contextFilePath?: string;
  runningChatIds: Set<string>;
  onOpenChat: (chat: ChatTab) => void;
  onOpenFile?: (path: string, name: string, options?: { line?: number }) => void;
  onOpenPlan?: (chatId: string, title?: string) => void;
  onDismissChatAlert?: (chatId: string) => void;
  onFocusGroup: (groupId: string) => void;
  onActivateTab: (groupId: string, tabId: string) => void;
  onCloseTab: (tabId: string) => void;
  onReorderTabs: (
    groupId: string,
    draggedId: string,
    targetId: string,
    insertBefore: boolean,
    sourceGroupId?: string,
  ) => void;
  onDropTab: (targetGroupId: string, tabId: string, sourceGroupId: string, zone: EditorDropZone) => void;
  onFocusTab?: (tab: EditorTab, at?: { screenX: number; screenY: number }) => void;
  onSaveTab?: (tab: EditorTab) => void;
  onTabSelect?: (tabId: string) => void;
  onTabActivated?: (tab: EditorTab) => void;
  onPromoteTab?: (tabId: string) => void;
  onRevealFileInSidebar?: (path: string) => void;
  onRevealFileInExplorer?: (path: string) => void;
  completionAlertChatIds?: ReadonlySet<string>;
  onRestartTerminal?: (tab: EditorTab) => void;
  onToggleGroupLock?: (groupId: string) => void;
}

export const EditorGroupPane = memo(function EditorGroupPane({
  group,
  openTabs,
  isFocused,
  split = false,
  variant = "default",
  allChats,
  folders = [],
  contextFilePath,
  runningChatIds,
  onOpenChat,
  onOpenFile,
  onOpenPlan,
  onDismissChatAlert,
  onFocusGroup,
  onActivateTab,
  onCloseTab,
  onReorderTabs,
  onDropTab,
  onFocusTab,
  onSaveTab,
  onTabSelect,
  onTabActivated,
  onPromoteTab,
  onRevealFileInSidebar,
  onRevealFileInExplorer,
  completionAlertChatIds,
  onToggleGroupLock,
}: EditorGroupPaneProps) {
  const [dropZone, setDropZone] = useState<EditorDropZone | null>(null);
  // An OS file is being dragged over the editor body → show the "Open file" overlay.
  const [externalOver, setExternalOver] = useState(false);
  const externalArmedRef = useRef(false);
  const { enabled: terminalsEnabled } = useTerminalsSettings();
  const paneVariant = variant === "focus" ? "focus" : "default";
  // dnd-kit sidebar → editor: show the same split squares as HTML5 tab drags.
  const sidebarPreview = useSyncExternalStore(
    subscribeSidebarEditorDropPreview,
    getSidebarEditorDropPreview,
    () => null,
  );
  const sidebarZone =
    sidebarPreview?.groupId === group.id ? sidebarPreview.zone : null;
  const visibleDropZone = dropZone ?? sidebarZone;

  // Report the sentinel once per drag-enter (not on every dragover tick).
  const armExternalDrop = useCallback(() => {
    if (externalArmedRef.current) return;
    externalArmedRef.current = true;
    setExternalOver(true);
    getApi()?.set_import_drop_target?.(OPEN_EXTERNAL_TARGET)?.catch?.(() => {});
  }, []);

  const disarmExternalDrop = useCallback((clearTarget: boolean) => {
    if (!externalArmedRef.current) return;
    externalArmedRef.current = false;
    setExternalOver(false);
    // On drop, leave the target for the native handler to consume; only clear it when
    // the drag leaves the editor without dropping.
    if (clearTarget) getApi()?.set_import_drop_target?.("")?.catch?.(() => {});
  }, []);

  const releaseDropOverlay = useCallback(() => {
    setDropZone(null);
    disarmExternalDrop(true);
  }, [disarmExternalDrop]);
  const dropOverlayIdle = useDragOverlayIdle(releaseDropOverlay);

  // dragleave/drop often miss when a tab drag cancels or ends on the tab strip —
  // without dragend the blue split overlay stays stuck over the pane.
  // dragover also stops in that case; the idle timer hides the box then.
  useEffect(() => {
    const clear = () => {
      dropOverlayIdle.cancel();
      releaseDropOverlay();
    };
    document.addEventListener("dragend", clear);
    return () => document.removeEventListener("dragend", clear);
  }, [dropOverlayIdle, releaseDropOverlay]);

  const groupTabs = useMemo(
    () =>
      group.tabIds
        .map((id) => openTabs.find((t) => t.id === id))
        .filter((t): t is EditorTab => !!t)
        .filter((t) => terminalsEnabled || t.kind !== "terminal"),
    [group.tabIds, openTabs, terminalsEnabled],
  );
  // Phones: the focused group's tabs are the Ducky menu's Tabs tab, not a row here (portaled
  // into it while the menu is open). A split keeps each pane's own row, so every pane shows
  // (and can close) its tabs.
  const narrow = useNarrowLayout();
  const headerTabsSlot = useHeaderTabsSlot();
  const tabsInMenu = narrow && !split && isFocused && variant !== "focus" && groupTabs.length > 0;
  const tabsInHeader = tabsInMenu && !!headerTabsSlot;

  const activeTab = group.activeTabId ? openTabs.find((t) => t.id === group.activeTabId) : undefined;

  // Interacting inside the editor/chat body (clicking or typing into it) pins a preview
  // tab — "working in it" makes it permanent. Capture phase so Monaco/inputs can't
  // swallow the event first.
  const promoteActiveIfPreview = useCallback(() => {
    if (activeTab?.preview && onPromoteTab) onPromoteTab(activeTab.id);
  }, [activeTab, onPromoteTab]);

  const handleDragOver = useCallback(
    (e: React.DragEvent) => {
      if (dragHasOsFiles(e.dataTransfer)) {
        // Chat pane owns this drag as an attachment upload — hide "Open file" but do
        // not clear the import target (chat sets CHAT_ATTACH_TARGET for the native drop).
        if (isChatAttachDropTarget(e.target)) {
          e.preventDefault();
          if (externalArmedRef.current) {
            externalArmedRef.current = false;
            setExternalOver(false);
          }
          return;
        }
        // OS file → arm "Open file". preventDefault keeps the drop allowed; never
        // stopPropagation (the drop must reach the native document handler that reads
        // the OS path). No zone highlight — external opens ignore split zones.
        e.preventDefault();
        e.dataTransfer.dropEffect = "copy";
        armExternalDrop();
        dropOverlayIdle.bump();
        return;
      }
      if (!isEditorTabDrag(e)) return;
      e.preventDefault();
      e.stopPropagation();
      const rect = e.currentTarget.getBoundingClientRect();
      setDropZone(dropZoneFromPointer(rect, e.clientX, e.clientY));
      dropOverlayIdle.bump();
    },
    [armExternalDrop, dropOverlayIdle],
  );

  const handleDrop = useCallback(
    (e: React.DragEvent) => {
      // A late idle hide would clear the import target before the native drop reads it.
      dropOverlayIdle.cancel();
      if (dragHasOsFiles(e.dataTransfer)) {
        // Let it bubble to pywebview's native document drop handler, which reads the OS
        // path and fires ducky:external-files-open. Just drop the overlay; the window
        // guard already preventDefaulted. Do NOT stopPropagation or clear the target.
        disarmExternalDrop(false);
        return;
      }
      if (!isEditorTabDrag(e)) return;
      e.preventDefault();
      e.stopPropagation();
      if (handleExternalTabDrop(e)) {
        setDropZone(null);
        return;
      }
      markEditorTabDropped();
      const tabId = getEditorTabDragData(e.dataTransfer);
      const sourceGroupId = getEditorTabGroupDragData(e.dataTransfer);
      const rect = e.currentTarget.getBoundingClientRect();
      const zone = dropZone ?? dropZoneFromPointer(rect, e.clientX, e.clientY);
      setDropZone(null);
      if (!tabId || !sourceGroupId) return;
      onDropTab(group.id, tabId, sourceGroupId, zone);
    },
    [dropZone, group.id, onDropTab, disarmExternalDrop, dropOverlayIdle],
  );

  // Keep only visited, still-open chats and plugin panels alive. Restored tabs load
  // on first use, and closing a tab (or moving it to another window) releases its
  // pane, observers, rendered history, or plugin iframe.
  // A plugin tab an agent opened in the background is loaded hidden too, so its panel runs.
  const [visitedTabs, setVisitedTabs] = useState<ReadonlySet<string>>(() => new Set());
  const mountVersion = useSyncExternalStore(subscribeBackgroundMounts, backgroundMountVersion);
  useEffect(() => {
    setVisitedTabs((previous) => {
      const next = new Set(groupTabs
        .filter((tab) => keepsAlive(tab) && (tab.id === group.activeTabId || previous.has(tab.id) || wantsBackgroundMount(tab.id)))
        .map((tab) => tab.id));
      return next.size === previous.size && [...next].every((id) => previous.has(id)) ? previous : next;
    });
  }, [groupTabs, group.activeTabId, mountVersion]);

  const renderContent = (activeTab: EditorTab | undefined, visible = true) => {
    if (!activeTab) {
      return <div className="editor-group-empty">Drop a tab here</div>;
    }
    if (activeTab.kind === "file" && activeTab.path) {
      return <FileEditorPane relativePath={activeTab.path} variant={paneVariant} />;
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
            variant={paneVariant}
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
          variant={paneVariant}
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
            variant={paneVariant}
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
  };

  return (
    <div
      className={`editor-group${isFocused ? " is-focused" : ""}${variant === "focus" ? "" : " no-drag"}`}
      data-editor-group-id={group.id}
      onMouseDown={() => onFocusGroup(group.id)}
    >
      {tabsInHeader ? createPortal(
        <MobileTabSwitcher tabs={groupTabs} activeTabId={group.activeTabId} onActivate={(tabId) => onActivateTab(group.id, tabId)} onClose={onCloseTab} />,
        headerTabsSlot!,
      ) : null}
      {variant !== "focus" && !tabsInMenu ? (
        <div className="editor-tab-bar-row editor-group-tab-bar">
          <div className="editor-tab-bar-tabs">
            <EditorTabs
              groupId={group.id}
              tabs={groupTabs}
              activeTabId={group.activeTabId}
              closeTab={onCloseTab}
              onActivate={(tabId) => onActivateTab(group.id, tabId)}
              onReorderTabs={(draggedId, targetId, insertBefore, sourceGroupId) =>
                onReorderTabs(group.id, draggedId, targetId, insertBefore, sourceGroupId)
              }
              onFocusTab={onFocusTab}
              onSaveTab={onSaveTab}
              onTabSelect={onTabSelect}
              onTabActivated={onTabActivated}
              onPromoteTab={onPromoteTab}
              onRevealFileInSidebar={onRevealFileInSidebar}
              onRevealFileInExplorer={onRevealFileInExplorer}
              completionAlertChatIds={completionAlertChatIds}
              onDismissChatAlert={onDismissChatAlert}
              allChats={allChats}
              runningChatIds={runningChatIds}
              variant={variant}
              groupLocked={!!group.locked}
              onToggleGroupLock={onToggleGroupLock ? () => onToggleGroupLock(group.id) : undefined}
            />
          </div>
        </div>
      ) : null}
      <div
        className={`${variant === "focus" ? "" : "no-drag "}editor-group-body`}
        onMouseDownCapture={promoteActiveIfPreview}
        onKeyDownCapture={promoteActiveIfPreview}
        onDragOver={handleDragOver}
        onDragLeave={(e) => {
          if (!(e.currentTarget as HTMLElement).contains(e.relatedTarget as Node)) {
            setDropZone(null);
            disarmExternalDrop(true);
          }
        }}
        onDrop={handleDrop}
      >
        {visibleDropZone ? (
          <div className={`editor-drop-overlay editor-drop-overlay--${visibleDropZone}`} />
        ) : null}
        {externalOver ? (
          <div className="editor-drop-overlay editor-drop-overlay--center editor-drop-overlay--external">
            Open file
          </div>
        ) : null}
        {groupTabs.filter((tab) => keepsAlive(tab) && (tab.id === group.activeTabId || visitedTabs.has(tab.id))).map((tab) => (
          <div
            className={tab.kind === "chat" ? "editor-chat-tab" : "editor-plugin-tab"}
            key={tab.id}
            hidden={tab.id !== group.activeTabId}
          >
            {renderContent(tab, tab.id === group.activeTabId)}
          </div>
        ))}
        {!activeTab || !keepsAlive(activeTab) ? renderContent(activeTab) : null}
      </div>
    </div>
  );
});

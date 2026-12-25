import { useCallback, useMemo } from "react";
import { EditorTabs } from "./EditorTabs";
import { editorTabBarItems } from "./editor/EditorTabBarMenu";
import { ContextMenu, useContextMenuState, type ContextMenuItem } from "./ContextMenu";
import { WindowControls } from "./WindowControls";
import { Icons } from "../icons/Icons";
import { getApi } from "../hooks/usePanelApi";
import { WINDOW_ID } from "../tabs/tabRegistryClient";
import { useQuickOpenBridge } from "../contexts/QuickOpenBridge";
import { useTerminalsSettings } from "../contexts/TerminalsSettingsContext";
import { requestOpenSettings } from "../navigation/openSettingsTab";
import { contextMenuSeparator } from "../utils/sidebarContextMenuItems";
import { isMacWindow } from "../utils/nativeWindowChrome";
import { setZen, useZen } from "../utils/zen";
import { useVerseEditorOptional } from "../verse-editor/VerseEditorProvider";
import { normPath } from "../verse-editor/utils/isVerseFile";
import type { ChatTab, EditorGroup, EditorLayoutNode, EditorLayoutState, EditorTab } from "../types/panel";

interface FocusHeaderBarProps {
  onCloseWindow: () => void;
  hasProject: boolean;
  layout: EditorLayoutState;
  openTabs: EditorTab[];
  onCloseTab: (tabId: string) => void;
  onFocusGroup: (groupId: string) => void;
  onActivateTab: (groupId: string, tabId: string) => void;
  onReorderTabs: (
    groupId: string,
    draggedId: string,
    targetId: string,
    insertBefore: boolean,
    sourceGroupId?: string,
  ) => void;
  onSaveTab?: (tab: EditorTab) => void;
  onTabSelect?: (tabId: string) => void;
  onTabActivated?: (tab: EditorTab) => void;
  onDismissChatAlert?: (chatId: string) => void;
  allChats: ChatTab[];
  runningChatIds: Set<string>;
  completionAlertChatIds?: ReadonlySet<string>;
  onToggleGroupLock?: (groupId: string) => void;
}

/** The window's editor groups as they lie in it, left to right (a stack: top to bottom). */
function groupsInOrder(layout: EditorLayoutState): EditorGroup[] {
  const out: EditorGroup[] = [];
  const walk = (node: EditorLayoutNode) => {
    if (node.type === "group") {
      const group = layout.groups[node.groupId];
      if (group) out.push(group);
      return;
    }
    node.children.forEach(walk);
  };
  walk(layout.root);
  return out;
}

/** A focus window's only row: every group's tabs, free space to drag the window, its buttons. */
export function FocusHeaderBar({
  onCloseWindow,
  hasProject,
  layout,
  openTabs,
  onCloseTab,
  onFocusGroup,
  onActivateTab,
  onReorderTabs,
  onSaveTab,
  onTabSelect,
  onTabActivated,
  onDismissChatAlert,
  allChats,
  runningChatIds,
  completionAlertChatIds,
  onToggleGroupLock,
}: FocusHeaderBarProps) {
  const { enabled: terminalsEnabled } = useTerminalsSettings();
  const { openPalette } = useQuickOpenBridge();
  const dirtyPaths = useVerseEditorOptional()?.dirtyPaths;
  const zen = useZen();
  const { menu, open: openMenu, close: closeMenu } = useContextMenuState<null>();

  const groups = useMemo(
    () =>
      groupsInOrder(layout)
        .map((group) => ({
          group,
          tabs: group.tabIds
            .map((id) => openTabs.find((t) => t.id === id))
            .filter((t): t is EditorTab => !!t)
            .filter((t) => terminalsEnabled || t.kind !== "terminal"),
        }))
        .filter(({ tabs }) => tabs.length > 0),
    [layout, openTabs, terminalsEnabled],
  );

  const menuItems = (): ContextMenuItem[] => {
    const tabs = groups.flatMap((g) => g.tabs);
    const isDirty = (tab: EditorTab) => tab.kind === "file" && !!tab.path && !!dirtyPaths?.has(normPath(tab.path));
    const focused = layout.groups[layout.focusedGroupId];
    const actions = new Map(
      editorTabBarItems({
        hasDirtyTabs: tabs.some(isDirty),
        groupLocked: !!focused?.locked,
        onSaveAll: onSaveTab ? () => tabs.filter(isDirty).forEach((tab) => onSaveTab(tab)) : undefined,
        onCloseSaved: () => tabs.filter((tab) => !isDirty(tab)).forEach((tab) => onCloseTab(tab.id)),
        onCloseAll: () => tabs.forEach((tab) => onCloseTab(tab.id)),
        onToggleGroupLock: focused && onToggleGroupLock ? () => onToggleGroupLock(focused.id) : undefined,
      }).map((item) => [item.id, item]),
    );
    const action = (id: string, label: string, icon: ContextMenuItem["icon"]): ContextMenuItem => ({
      ...actions.get(id),
      id,
      label,
      icon,
    });
    return [
      {
        id: "zen",
        label: zen ? "Leave zen mode (F11)" : "Zen mode (F11)",
        icon: zen ? <Icons.ExitFullScreen /> : <Icons.FullScreen />,
        onClick: () => setZen(!zen),
      },
      {
        id: "search",
        label: "Search (Ctrl+P)",
        icon: <Icons.Search />,
        disabled: !hasProject,
        onClick: () => openPalette("file"),
      },
      contextMenuSeparator("sep-tabs"),
      action("save-all", "Save all", <Icons.Save />),
      action("close-saved", "Close saved", <Icons.Check />),
      action("close-all", "Close all", <Icons.Close />),
      action("lock-group", "Lock this group", <Icons.Lock />),
      contextMenuSeparator("sep-window"),
      { id: "settings", label: "Settings", icon: <Icons.Settings />, onClick: () => requestOpenSettings() },
      {
        id: "tabs-to-main",
        label: "Move the tabs back to the main window",
        icon: <Icons.Undo />,
        onClick: onCloseWindow,
      },
    ];
  };

  const handleContextMenu = (e: React.MouseEvent) => {
    // A tab has its own menu; React also brings clicks here from menus the row opened.
    const target = e.target as Element;
    if (!e.currentTarget.contains(target) || target.closest(".editor-tab, .window-controls")) return;
    openMenu(e, null);
  };

  return (
    <div className={`focus-row${isMacWindow() ? " focus-row--mac" : ""}`} onContextMenu={handleContextMenu}>
      <div className="focus-row-tabs">
        {groups.map(({ group, tabs }) => (
          <div
            key={group.id}
            className={`focus-row-group${group.id === layout.focusedGroupId ? " is-focused" : ""}`}
            data-row-group-id={group.id}
            onMouseDown={(e) => {
              if (e.currentTarget.contains(e.target as Node)) onFocusGroup(group.id);
            }}
          >
            <EditorTabs
              groupId={group.id}
              tabs={tabs}
              activeTabId={group.activeTabId}
              closeTab={onCloseTab}
              onActivate={(tabId) => onActivateTab(group.id, tabId)}
              onReorderTabs={(draggedId, targetId, insertBefore, sourceGroupId) =>
                onReorderTabs(group.id, draggedId, targetId, insertBefore, sourceGroupId)
              }
              onSaveTab={onSaveTab}
              onTabSelect={onTabSelect}
              onTabActivated={onTabActivated}
              completionAlertChatIds={completionAlertChatIds}
              onDismissChatAlert={onDismissChatAlert}
              allChats={allChats}
              runningChatIds={runningChatIds}
              variant="focus"
              groupLocked={!!group.locked}
              onToggleGroupLock={onToggleGroupLock ? () => onToggleGroupLock(group.id) : undefined}
            />
          </div>
        ))}
      </div>
      {/* The title bar. In zen the window fills the monitor and stays where it is. */}
      <div className={`app-header focus-row-free${zen ? "" : " drag-region app-drag-surface"}`} data-header-menu />
      <div className="focus-row-divider" aria-hidden="true" />
      <WindowControls onClose={onCloseWindow} closeTitle="Close" zenButton />
      {menu ? <ContextMenu x={menu.x} y={menu.y} items={menuItems()} onClose={closeMenu} /> : null}
    </div>
  );
}

export function useFocusCloseWindow() {
  return useCallback(() => {
    const api = getApi();
    // Like closing the OS window: its tabs go back to the main window.
    if (api) void api.close_this_window("header close button", WINDOW_ID, true);
  }, []);
}

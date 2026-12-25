import { forwardRef, useCallback, useEffect, useImperativeHandle, useMemo, useRef, useState, type ReactNode } from "react";
import type { ChatLayoutMode } from "../types/panel";
import type { ChatSidebarHandle, ChatSidebarProps } from "../components/ChatSidebar";
import { useWorkspaceDock } from "./WorkspaceDockContext";
import { DockRail } from "./DockRail";
import { DockRailFamilyStack } from "./DockRailFamilyStack";
import { useVerseOutlineDockPanel } from "./panels/VerseOutlineDockPanel";
import { useVerseHistoryDockPanel } from "./panels/VerseHistoryDockPanel";
import { useTesterDockPanel } from "./panels/TesterDockPanel";
import { requestOpenDiscordTab, setDiscordTabOpen, useDiscordTabOpen } from "../navigation/openDiscordTab";
import { OPEN_DOCK_SIDE_EVENT, OPEN_SIDEBAR_PANEL_EVENT } from "../navigation/openSidebarPanel";
import { useFocusWindow } from "../hooks/useFocusWindow";
import { useNarrowLayout } from "../hooks/useNarrowLayout";
import { useOverlayRailSession } from "../hooks/useOverlayRailSession";
import { useRailEdgeSwipe } from "../hooks/useRailEdgeSwipe";
import { overlayDrawerWidth } from "../utils/railEdgeSwipe";
import { useChatLayoutMode } from "../hooks/useChatLayoutMode";
import {
  dockPanelPluginUi,
  pluginContributesDockPanel,
  usePluginContributions,
  type PluginContributions,
} from "../hooks/usePluginContributions";
import { isVerseFile } from "../verse-editor/utils/isVerseFile";
import { Icons } from "../icons/Icons";
import type { DockDropTarget } from "../utils/dockPanelDrag";
import { dockDropTargetSide } from "../utils/dockPanelDrag";
import { isAuxDockId, type DockPanelId } from "./workspaceDockStorage";
import {
  effectiveRailOpen,
  resetOverlayRailSession,
  setOverlayRailOpen,
} from "./overlayRailSession";
import { PluginWebviewPane } from "../plugin-ui/PluginWebviewPane";
import { pluginUiTabId } from "../plugin-ui/types";

type WorkspaceDockLayoutProps = {
  layoutMode: ChatLayoutMode;
  children: ReactNode;
  activeFilePath?: string;
  historyRefreshKey?: number;
  sidebarProps: Omit<ChatSidebarProps, "embedded" | "dockSide" | "isSidebarOpen" | "sidebarResizeDisabled">;
  variant?: "default" | "focus";
};

function filterPanelsForVariant(
  ids: DockPanelId[],
  variant: "default" | "focus",
  discordTabOpen: boolean,
  contrib: PluginContributions,
) {
  const testerPluginOn = pluginContributesDockPanel(contrib, "tester");
  const discordPluginOn = pluginContributesDockPanel(contrib, "groupchat");
  if (variant === "focus") {
    return ids.filter(
      (id) => id === "outline" || id === "history" || (id === "tester" && testerPluginOn),
    );
  }
  return ids.filter((id) => {
    if (id === "chats" || id === "files" || id === "outline" || id === "history") return true;
    if (id === "tester") return testerPluginOn;
    if (id === "groupchat" || id === "discordhub") return discordPluginOn && !discordTabOpen;
    return pluginContributesDockPanel(contrib, id);
  });
}

function hasSidebarPanels(ids: DockPanelId[]) {
  return ids.some((id) => id === "chats" || id === "files");
}

function hasVerseAuxPanels(ids: DockPanelId[]) {
  return ids.some(isAuxDockId);
}

function pluginDockPlaceholder(title: string) {
  return (
    <div className="dock-panel-placeholder" style={{ padding: 12, opacity: 0.7 }}>
      Enable {title}
    </div>
  );
}

function pluginDockChildren(pluginContrib: PluginContributions, dockId: string, title: string) {
  const pluginUi = dockPanelPluginUi(pluginContrib, dockId);
  if (pluginUi) {
    return <PluginWebviewPane tabId={pluginUiTabId(pluginUi.pluginId, pluginUi.uiPanelId)} />;
  }
  return pluginDockPlaceholder(title);
}

const NATIVE_AUX_IDS = new Set(["outline", "history", "tester", "groupchat", "discordhub"]);

function useVersePanelDefs(
  versePath: string | undefined,
  outlineEnabled: boolean,
  historyEnabled: boolean,
  testerEnabled: boolean,
  historyRefreshKey: number,
  pluginContrib: PluginContributions,
  onTearOffDiscord?: (at: { screenX: number; screenY: number }) => void,
) {
  const outline = useVerseOutlineDockPanel(versePath, outlineEnabled);
  const history = useVerseHistoryDockPanel(versePath, historyEnabled, historyRefreshKey);
  const tester = useTesterDockPanel(testerEnabled);

  return useMemo(
    () => {
      const extras: Record<string, {
        title: string;
        icon: ReactNode;
        children: ReactNode;
        actions?: ReactNode;
        busy?: boolean;
        busyTitle?: string;
        onTearOffOutside?: (at: { screenX: number; screenY: number }) => void;
      }> = {};
      for (const row of pluginContrib.dock_panels) {
        const id = String(row.id || "").trim();
        if (!id || NATIVE_AUX_IDS.has(id)) continue;
        const title = String(row.title || id);
        extras[id] = {
          title,
          icon: <Icons.Puzzle />,
          children: pluginDockChildren(pluginContrib, id, title),
        };
      }
      return {
      outline: {
        title: "Outline",
        icon: <Icons.Outline />,
        actions: outline.actions,
        children: outline.children,
      },
      history: {
        title: "History",
        icon: <Icons.Clock />,
        actions: history.actions,
        children: history.children,
      },
      tester: {
        title: "Tester",
        icon: <Icons.Check />,
        busy: tester.busy,
        busyTitle: tester.busyTitle,
        actions: tester.actions,
        children: tester.children,
      },
      groupchat: {
        title: "Discord Ducky",
        icon: <Icons.Chat />,
        actions: (
          <button
            type="button"
            className="icon-btn"
            title="Open as tab"
            onClick={() => requestOpenDiscordTab()}
          >
            <Icons.Maximize />
          </button>
        ),
        onTearOffOutside: onTearOffDiscord,
        children: pluginDockChildren(pluginContrib, "groupchat", "Discord Ducky"),
      },
      discordhub: {
        title: "Discord",
        icon: <Icons.Chat />,
        actions: undefined,
        children: pluginDockPlaceholder("Discord"),
      },
      ...extras,
    };
    },
    [
      outline.actions,
      outline.children,
      history.actions,
      history.children,
      tester.actions,
      tester.children,
      tester.busy,
      tester.busyTitle,
      onTearOffDiscord,
      pluginContrib,
    ],
  );
}

export const WorkspaceDockLayout = forwardRef<ChatSidebarHandle, WorkspaceDockLayoutProps>(
  function WorkspaceDockLayout(
    { layoutMode, children, activeFilePath, historyRefreshKey = 0, sidebarProps, variant = "default" },
    ref,
  ) {
    const dock = useWorkspaceDock();
    const overlay = useNarrowLayout();
    const overlaySession = useOverlayRailSession();
    const { setMode: setLayoutMode } = useChatLayoutMode();
    const leftSidebarRef = useRef<ChatSidebarHandle>(null);
    const rightSidebarRef = useRef<ChatSidebarHandle>(null);
    // Opens the side that holds Duckies or Content (set below, once the sides are known).
    const openSideForPanelRef = useRef<(panel: "chats" | "files") => void>(() => {});
    const [dragOverlay, setDragOverlayState] = useState<DockDropTarget>(null);
    const [isDockPanelDragging, setIsDockPanelDragging] = useState(false);

    const setDragOverlay = useCallback((target: DockDropTarget) => {
      setDragOverlayState((prev) => {
        if (prev === target) return prev;
        if (
          prev &&
          target &&
          prev.side === target.side &&
          prev.insert === target.insert
        ) {
          return prev;
        }
        return target;
      });
    }, []);

    useEffect(() => {
      if (overlay) resetOverlayRailSession();
    }, [overlay]);

    // Phone/narrow: picking a chat or a file in Duckies or Content closes every drawer so
    // the pick is what you see (both drawers cover the page).
    const railSidebarProps = useMemo(() => {
      if (!overlay) return sidebarProps;
      const closing = <A extends unknown[]>(fn?: (...args: A) => void) =>
        fn
          ? (...args: A) => {
              resetOverlayRailSession();
              fn(...args);
            }
          : undefined;
      return {
        ...sidebarProps,
        onChatSelect: closing(sidebarProps.onChatSelect)!,
        onFileSelect: closing(sidebarProps.onFileSelect)!,
        onChatOpenPermanent: closing(sidebarProps.onChatOpenPermanent),
        onFileOpenPermanent: closing(sidebarProps.onFileOpenPermanent),
        onOpenChatInEditor: closing(sidebarProps.onOpenChatInEditor),
        onOpenFileInEditor: closing(sidebarProps.onOpenFileInEditor),
      };
    }, [overlay, sidebarProps]);

    useImperativeHandle(
      ref,
      () => ({
        createDucky: async () => {
          await (leftSidebarRef.current?.createDucky() ?? rightSidebarRef.current?.createDucky());
        },
        revealFileInSidebar: (path: string) => {
          openSideForPanelRef.current("files");
          leftSidebarRef.current?.revealFileInSidebar(path);
          rightSidebarRef.current?.revealFileInSidebar(path);
        },
        revealFileInExplorer: (path: string) => {
          leftSidebarRef.current?.revealFileInExplorer(path);
          rightSidebarRef.current?.revealFileInExplorer(path);
        },
      }),
      [],
    );

    const discordTabOpen = useDiscordTabOpen();
    const pluginContrib = usePluginContributions();
    const testerPluginOn = pluginContributesDockPanel(pluginContrib, "tester");
    const leftPanelIds = filterPanelsForVariant(
      dock.leftPanels,
      variant,
      discordTabOpen,
      pluginContrib,
    );
    const rightPanelIds = filterPanelsForVariant(
      dock.rightPanels,
      variant,
      discordTabOpen,
      pluginContrib,
    );

    const leftSidebarOnLeft = variant === "default" && hasSidebarPanels(leftPanelIds);
    const leftSidebarOnRight = variant === "default" && hasSidebarPanels(rightPanelIds);
    const verseOnLeft = hasVerseAuxPanels(leftPanelIds);
    const verseOnRight = hasVerseAuxPanels(rightPanelIds);

    const leftRailAllowed = dock.leftRailEnabled;
    const rightRailAllowed = dock.rightRailEnabled;
    const persistedLeftOpen = dock.leftRailOpen && layoutMode !== "sidebarHidden";
    const leftOpen =
      leftRailAllowed &&
      effectiveRailOpen({
        overlay,
        persisted: persistedLeftOpen,
        session: overlaySession.left,
      }) &&
      (leftSidebarOnLeft || verseOnLeft);
    const rightOpen =
      rightRailAllowed &&
      effectiveRailOpen({
        overlay,
        persisted: dock.rightRailOpen,
        session: overlaySession.right,
      }) &&
      (leftSidebarOnRight || verseOnRight);

    const versePath =
      activeFilePath && isVerseFile(activeFilePath) ? activeFilePath.replace(/\\/g, "/") : undefined;

    const leftStack = dock.stackForSide("left");
    const rightStack = dock.stackForSide("right");

    const { openFocusAtPoint } = useFocusWindow();
    const tearOffDiscord = useCallback(
      async (at: { screenX: number; screenY: number }) => {
        const id = pluginUiTabId("discord", "discord-chat");
        // The focus window has Discord while it is open. Let go over this window, it stays docked.
        if (await openFocusAtPoint(id, "Discord Ducky", at.screenX, at.screenY)) setDiscordTabOpen(true);
      },
      [openFocusAtPoint],
    );

    const leftVersePanels = useVersePanelDefs(
      versePath,
      leftOpen && !leftStack.collapsed.outline,
      leftOpen && !leftStack.collapsed.history,
      testerPluginOn && leftOpen && !leftStack.collapsed.tester,
      historyRefreshKey,
      pluginContrib,
      tearOffDiscord,
    );
    const rightVersePanels = useVersePanelDefs(
      versePath,
      rightOpen && !rightStack.collapsed.outline,
      rightOpen && !rightStack.collapsed.history,
      testerPluginOn && rightOpen && !rightStack.collapsed.tester,
      historyRefreshKey,
      pluginContrib,
      tearOffDiscord,
    );

    const buildRailChildren = (
      versePanels: ReturnType<typeof useVersePanelDefs>,
      side: "left" | "right",
      ids: DockPanelId[],
      sidebarRef: React.RefObject<ChatSidebarHandle | null>,
    ) => (
      <DockRailFamilyStack
        side={side}
        panelIds={ids}
        versePanels={versePanels}
        sidebarProps={railSidebarProps}
        sidebarRef={sidebarRef}
        onDockDropZoneChange={setDragOverlay}
        onDockDragChange={setIsDockPanelDragging}
      />
    );

    const leftVerseIds = leftPanelIds.filter(isAuxDockId);
    const rightVerseIds = rightPanelIds.filter(isAuxDockId);

    const leftMixed = useMemo(() => {
      if (!leftSidebarOnLeft && !verseOnLeft) return null;
      if (leftSidebarOnLeft && verseOnLeft) {
        return {
          panelIds: leftPanelIds,
          panels: undefined,
          children: buildRailChildren(leftVersePanels, "left", leftPanelIds, leftSidebarRef),
        };
      }
      if (leftSidebarOnLeft) {
        return {
          panelIds: leftPanelIds.filter((id) => id === "chats" || id === "files"),
          panels: undefined,
          children: buildRailChildren(leftVersePanels, "left", leftPanelIds, leftSidebarRef),
        };
      }
      return {
        panelIds: leftVerseIds,
        panels: undefined,
        children: buildRailChildren(leftVersePanels, "left", leftVerseIds, leftSidebarRef),
      };
    }, [leftPanelIds, leftSidebarOnLeft, leftVerseIds, leftVersePanels, railSidebarProps, verseOnLeft]);

    const rightMixed = useMemo(() => {
      if (!leftSidebarOnRight && !verseOnRight) return null;
      if (leftSidebarOnRight && verseOnRight) {
        return {
          panelIds: rightPanelIds,
          panels: undefined,
          children: buildRailChildren(rightVersePanels, "right", rightPanelIds, rightSidebarRef),
        };
      }
      if (leftSidebarOnRight) {
        return {
          panelIds: rightPanelIds.filter((id) => id === "chats" || id === "files"),
          panels: undefined,
          children: buildRailChildren(rightVersePanels, "right", rightPanelIds, rightSidebarRef),
        };
      }
      return {
        panelIds: rightVerseIds,
        panels: undefined,
        children: buildRailChildren(rightVersePanels, "right", rightVerseIds, rightSidebarRef),
      };
    }, [leftSidebarOnRight, rightPanelIds, rightVerseIds, rightVersePanels, railSidebarProps, verseOnRight]);

    const dragTargetSide = dockDropTargetSide(dragOverlay);
    const leftPeek =
      leftRailAllowed && isDockPanelDragging && !leftMixed && dragTargetSide === "left";
    const rightPeek =
      rightRailAllowed && isDockPanelDragging && !rightMixed && dragTargetSide === "right";
    const setLeftOpen = useCallback(
      (open: boolean) => {
        if (overlay) {
          setOverlayRailOpen("left", open);
          return;
        }
        setLayoutMode(open ? "full" : "sidebarHidden");
        dock.setLeftRailOpen(open);
      },
      [dock, overlay, setLayoutMode],
    );
    const setRightOpen = useCallback(
      (open: boolean) => {
        if (overlay) {
          setOverlayRailOpen("right", open);
          return;
        }
        dock.setRightRailOpen(open);
      },
      [dock, overlay],
    );
    // Asking for Duckies or Content (Show me, quick open, reveal, navigation) opens the side
    // that holds it: both sides start closed on a fresh install.
    openSideForPanelRef.current = (panel) => {
      if (leftPanelIds.includes(panel)) {
        if (leftRailAllowed && !leftOpen) setLeftOpen(true);
      } else if (rightPanelIds.includes(panel) && rightRailAllowed && !rightOpen) {
        setRightOpen(true);
      }
    };
    const openDockSideRef = useRef<(side: "left" | "right") => void>(() => {});
    openDockSideRef.current = (side) => {
      if (side === "left" && leftRailAllowed && !leftOpen) setLeftOpen(true);
      if (side === "right" && rightRailAllowed && !rightOpen) setRightOpen(true);
    };
    useEffect(() => {
      const onOpen = (event: Event) => {
        const panel = (event as CustomEvent<{ panel?: string }>).detail?.panel;
        if (panel === "chats" || panel === "files") openSideForPanelRef.current(panel);
      };
      const onOpenSide = (event: Event) => {
        const side = (event as CustomEvent<{ side?: string }>).detail?.side;
        if (side === "left" || side === "right") openDockSideRef.current(side);
      };
      window.addEventListener(OPEN_SIDEBAR_PANEL_EVENT, onOpen);
      window.addEventListener(OPEN_DOCK_SIDE_EVENT, onOpenSide);
      return () => {
        window.removeEventListener(OPEN_SIDEBAR_PANEL_EVENT, onOpen);
        window.removeEventListener(OPEN_DOCK_SIDE_EVENT, onOpenSide);
      };
    }, []);
    const swipe = useRailEdgeSwipe({
      enabled: overlay,
      leftOpen,
      rightOpen,
      leftEnabled: leftRailAllowed && !!leftMixed,
      rightEnabled: rightRailAllowed && !!rightMixed,
      leftWidth: overlayDrawerWidth(dock.leftWidth),
      rightWidth: overlayDrawerWidth(dock.rightWidth),
      setLeftOpen,
      setRightOpen,
    });
    const leftSwipeTx = swipe.drag?.side === "left" ? swipe.drag.tx : null;
    const rightSwipeTx = swipe.drag?.side === "right" ? swipe.drag.tx : null;

    return (
      <div
        className={`workspace-dock-layout workspace-dock-layout--${variant}${overlay ? " is-narrow" : ""}`}
        onPointerDownCapture={overlay ? swipe.onPointerDownCapture : undefined}
        onPointerMoveCapture={overlay ? swipe.onPointerMoveCapture : undefined}
        onPointerUpCapture={overlay ? swipe.onPointerUpCapture : undefined}
        onPointerCancelCapture={overlay ? swipe.onPointerUpCapture : undefined}
      >
        <div id="ducky-skin-left" className="ducky-skin-slot ducky-skin-slot--left" aria-hidden="true" />
        {leftRailAllowed && (leftMixed || leftPeek) ? (
          <DockRail
            side="left"
            open={leftOpen || leftPeek}
            peek={leftPeek}
            overlay={overlay}
            swipeTx={leftSwipeTx}
            resizeDisabled={overlay}
            panelIds={leftMixed?.panelIds}
            panels={leftMixed?.panels}
            dragOverlay={dragOverlay}
            onDockDropZoneChange={setDragOverlay}
            onDockDragChange={setIsDockPanelDragging}
            onClose={() => setLeftOpen(false)}
          >
            {leftMixed?.children}
          </DockRail>
        ) : null}

        <div className="workspace-dock-center">{children}</div>

        {overlay && (leftOpen || rightOpen) && swipe.drag == null ? (
          <button
            type="button"
            className="dock-rail-backdrop"
            aria-label="Hide sidebar"
            onClick={() => {
              if (leftOpen) setLeftOpen(false);
              if (rightOpen) setRightOpen(false);
            }}
          />
        ) : null}

        {rightRailAllowed && (rightMixed || rightPeek) ? (
          <DockRail
            side="right"
            open={rightOpen || rightPeek}
            peek={rightPeek}
            overlay={overlay}
            swipeTx={rightSwipeTx}
            resizeDisabled={overlay}
            panelIds={rightMixed?.panelIds}
            panels={rightMixed?.panels}
            dragOverlay={dragOverlay}
            onDockDropZoneChange={setDragOverlay}
            onDockDragChange={setIsDockPanelDragging}
            onClose={() => setRightOpen(false)}
          >
            {rightMixed?.children}
          </DockRail>
        ) : null}
        <div id="ducky-skin-right" className="ducky-skin-slot ducky-skin-slot--right" aria-hidden="true" />
      </div>
    );
  },
);

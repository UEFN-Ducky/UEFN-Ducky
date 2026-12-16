import type { JSX } from "react";
import { lazy, Suspense, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Icons } from "../icons/Icons";
import { ProjectSelector } from "./ProjectSelector";
import { ConnectionStatusDropdown } from "./ConnectionStatusDropdown";
import { BackgroundActivityDropdown } from "./BackgroundActivityDropdown";
import { PluginMenuButton } from "./PluginHeaderMenu";
import { VerseProblemsDropdown } from "./VerseProblemsDropdown";
import { TerminalHeaderDropdown } from "../terminal/TerminalHeaderDropdown";
import { SandboxAppsDropdown } from "./SandboxAppsDropdown";
import { LanguageHeaderDropdown } from "./LanguageHeaderDropdown";
import { PluginSurfaceBoundary } from "../plugin-ui/PluginSurfaceBoundary";
import { useAppHeaderActions, useProblemsMenuOpen } from "../contexts/AppHeaderActionsContext";
import { useNavigationHistoryOptional } from "../navigation/NavigationHistoryContext";
import { useRightRailOpen } from "../hooks/useRightRailOpen";
import { useNarrowLayout } from "../hooks/useNarrowLayout";
import { useOverlayRailSession } from "../hooks/useOverlayRailSession";
import { toggleOverlayRail } from "../workspace/overlayRailSession";
import { QuickOpenBar } from "./quick-open/QuickOpenBar";
import { useQuickOpenBridge } from "../contexts/QuickOpenBridge";
import type { ChatLayoutMode, ListenerStatus, ProjectInfo } from "../types/panel";
import { getApi, isRemote } from "../hooks/usePanelApi";
import { isMacWindow, isNativeWindowChrome } from "../utils/nativeWindowChrome";
import { requestOpenSettings } from "../navigation/openSettingsTab";
import { requestOpenChangesTab } from "../navigation/openChangesTab";
import { requestOpenWorkflowsTab } from "../navigation/openWorkflowsTab";
import { requestOpenSandboxTab } from "../navigation/openSandboxTab";
import { usePluginContributions } from "../hooks/usePluginContributions";
import { useHeaderVisibility } from "../hooks/useHeaderVisibility";
import { useStoreUpdateBadge } from "../hooks/useStoreUpdateBadge";
import { useAppUpdateBadge } from "../hooks/useAppUpdateBadge";
import {
  headerButtonCatalog,
  pluginHeaderButtonId,
  pluginHeaderMenuId,
  pluginHeaderTargetId,
} from "../workspace/headerVisibilityStorage";
import {
  listedPluginHeaderButtons,
  resolvePluginHeaderAction,
  resolvePluginHeaderIcon,
  sortPluginHeaderButtons,
} from "../hooks/pluginHeaderActions";
import { ContextMenu, useContextMenuState, type ContextMenuItem } from "./ContextMenu";
import { targetRef, useUiTarget } from "../ui-targets/registry";
import { ChoiceTriggerFace } from "./ChoiceDropdown";
import { DropdownPanel } from "./DropdownPanel";
import { REMOTE_TRACKPAD_ID } from "./remoteTrackpadMath";
import type { PluginHeaderButton } from "../hooks/usePluginContributions";

// Phone-only header controls: the remote view's chunk loads when they first show.
const RemoteTypeToggle = lazy(() => import("./RemoteWindowView").then((m) => ({ default: m.RemoteTypeToggle })));
const RemoteWindowSelect = lazy(() => import("./RemoteWindowView").then((m) => ({ default: m.RemoteWindowSelect })));

interface HeaderProps {
  variant?: "main" | "focus";
  isOnline: boolean;
  isWedged?: boolean;
  statusText?: string;
  listenerStatus?: ListenerStatus;
  projectMatch?: boolean;
  uefnProjectName?: string;
  project?: ProjectInfo;
  layoutMode: ChatLayoutMode;
  cycleLayoutMode: () => void;
  hasProject: boolean;
  onProjectChanged?: () => void;
  onCloseWindow?: () => void;
  onProblemsOpenChange?: (open: boolean) => void;
  showQuickOpen?: boolean;
  watchWindowId?: string;
  onWatchWindowId?: (id: string) => void;
}

const LAYOUT_TOGGLE_META: Record<ChatLayoutMode, { title: string; Icon: () => JSX.Element }> = {
  full: { title: "Hide sidebar", Icon: Icons.PanelLeft },
  sidebarHidden: { title: "Show sidebar", Icon: Icons.PanelLeftClose },
};

const RIGHT_RAIL_TOGGLE_META = {
  open: { title: "Hide right sidebar", Icon: Icons.PanelRight },
  closed: { title: "Show right sidebar", Icon: Icons.PanelRightClose },
} as const;


function PluginHeaderItem({
  btn,
  layout,
  onPicked,
}: {
  btn: PluginHeaderButton;
  layout: "icon" | "row";
  onPicked?: () => void;
}) {
  const pluginId = (btn.plugin_id || btn.id || "plugin").trim().toLowerCase();
  const key = `${pluginId}:${btn.id}`;
  const title = btn.title || btn.id;
  const isTranslation = btn.plugin_id === "translation" || btn.id === "translation";
  if (isTranslation) {
    return (
      <PluginSurfaceBoundary key={key} pluginId={pluginId || "translation"} surface="header-button" compact>
        <LanguageHeaderDropdown
          icon={resolvePluginHeaderIcon(btn.icon)}
          title={title}
          layout={layout}
        />
      </PluginSurfaceBoundary>
    );
  }
  const onClick = resolvePluginHeaderAction(btn.action, btn.plugin_id);
  if (!onClick) return null;
  // Show me and plugin tours point at it as header.button.<plugin>.<button>.
  const tourRef = targetRef(pluginHeaderTargetId(pluginId, btn.id), { kind: "button", label: title, route: "chat" });
  if (layout === "row") {
    return (
      <PluginSurfaceBoundary key={key} pluginId={pluginId} surface="header-button" compact>
        <button
          ref={tourRef}
          type="button"
          className="plugin-header-menu-item"
          onClick={() => {
            onClick();
            onPicked?.();
          }}
        >
          {resolvePluginHeaderIcon(btn.icon)}
          <span className="plugin-header-menu-item-label">{title}</span>
        </button>
      </PluginSurfaceBoundary>
    );
  }
  return (
    <PluginSurfaceBoundary key={key} pluginId={pluginId} surface="header-button" compact>
      <button
        ref={tourRef}
        type="button"
        className="icon-btn no-drag plugin-header-btn"
        title={title}
        aria-label={title}
        onClick={onClick}
      >
        {resolvePluginHeaderIcon(btn.icon)}
      </button>
    </PluginSurfaceBoundary>
  );
}

/** Phones: the header's tools as one icon row at the top of the Ducky menu (less header clutter). */
function HeaderToolIcons({
  canBack,
  canForward,
  onBack,
  onForward,
  showNav,
  layoutTitle,
  onCycleLayout,
  showLeftToggle,
  rightTitle,
  onToggleRight,
  rightEnabled,
  showRightToggle,
  showWorkflow,
  onCompile,
  onPush,
  canPush,
  compileBusy,
  onSearch,
  onProblems,
  onTerminal,
  onLedger,
  onAutomations,
  onApps,
  showSearch,
  onDone,
}: {
  canBack: boolean;
  canForward: boolean;
  onBack: () => void;
  onForward: () => void;
  showNav: boolean;
  layoutTitle: string;
  onCycleLayout: () => void;
  showLeftToggle: boolean;
  rightTitle: string;
  onToggleRight: () => void;
  rightEnabled: boolean;
  showRightToggle: boolean;
  showWorkflow: boolean;
  onCompile?: () => void;
  onPush?: () => void;
  canPush?: boolean;
  compileBusy?: boolean;
  onSearch?: () => void;
  onProblems?: () => void;
  onTerminal?: () => void;
  onLedger?: () => void;
  onAutomations?: () => void;
  /** The Apps menu's place on a narrow header, where its button is folded away (S9.23). */
  onApps?: () => void;
  showSearch?: boolean;
  onDone: () => void;
}) {
  const item = (label: string, icon: JSX.Element, onClick?: () => void, disabled?: boolean) =>
    onClick ? (
      <button
        type="button"
        className="icon-btn connection-status-tool"
        title={label}
        aria-label={label}
        disabled={disabled}
        onClick={() => {
          onDone();
          onClick();
        }}
      >
        {icon}
      </button>
    ) : null;
  return (
    <>
      {showNav ? item("Back", <Icons.ChevronLeft />, onBack, !canBack) : null}
      {showNav ? item("Forward", <Icons.ChevronRight />, onForward, !canForward) : null}
      {showSearch ? item("Search", <Icons.Search />, onSearch) : null}
      {showLeftToggle ? item(layoutTitle, <Icons.PanelLeft />, onCycleLayout) : null}
      {showRightToggle ? item(rightTitle, <Icons.PanelRight />, onToggleRight, !rightEnabled) : null}
      {showWorkflow ? item("Build Verse", <Icons.Play />, onCompile, compileBusy) : null}
      {showWorkflow && canPush ? item("Push Verse", <Icons.Upload />, onPush, compileBusy) : null}
      {item("Problems", <Icons.AlertTriangle />, onProblems)}
      {item("Terminal", <Icons.Terminal />, onTerminal)}
      {item("Apps", <Icons.Grid />, onApps)}
      {item("Workflows", <Icons.GitBranch />, onAutomations)}
      {item("Ledger", <Icons.Diff />, onLedger)}
    </>
  );
}

function PluginHeaderMenu({ buttons }: { buttons: PluginHeaderButton[] }) {
  const [open, setOpen] = useState(false);
  const anchorRef = useRef<HTMLButtonElement>(null);
  if (!buttons.length) return null;
  return (
    // Not "plugin-header-menu": that class is the header.menus page box (240 px tall), and on
    // this button it pushed the Plugins icon out of the 34 px header, so every plugin vanished.
    <div className="choice-dropdown choice-dropdown--compact choice-dropdown--icon choice-dropdown--light plugin-header-overflow no-drag">
      <button
        ref={anchorRef}
        type="button"
        className={`choice-dropdown-trigger${open ? " is-open" : ""}`}
        aria-haspopup="true"
        aria-expanded={open}
        aria-label="Plugins"
        title="Plugins"
        onClick={() => setOpen((v) => !v)}
      >
        <ChoiceTriggerFace icon={<Icons.Puzzle />} />
      </button>
      <DropdownPanel open={open} anchorRef={anchorRef} onClose={() => setOpen(false)} minWidth={220}>
        <div className="plugin-header-menu-list" role="menu">
          {buttons.map((btn) => (
            <PluginHeaderItem
              key={`${btn.plugin_id || btn.id}:${btn.id}`}
              btn={btn}
              layout="row"
              onPicked={() => setOpen(false)}
            />
          ))}
        </div>
      </DropdownPanel>
    </div>
  );
}

export function Header({
  variant = "main",
  isOnline,
  isWedged = false,
  statusText,
  listenerStatus,
  projectMatch,
  uefnProjectName,
  project = { name: "", path: "", slug: "" },
  layoutMode,
  cycleLayoutMode,
  onProjectChanged,
  onCloseWindow,
  onProblemsOpenChange,
  showQuickOpen = false,
  watchWindowId = "",
  onWatchWindowId,
}: HeaderProps) {
  const [isMaximized, setIsMaximized] = useState(false);
  const isFocus = variant === "focus";

  const handleSettingsToggle = () => {
    requestOpenSettings();
  };

  const handleClose = () => {
    if (onCloseWindow) {
      onCloseWindow();
      return;
    }
    const api = getApi();
    if (api) void api.hide_window();
  };

  const handleMinimize = () => {
    const api = getApi();
    if (api) void api.minimize_window();
  };

  const handleMaximize = async () => {
    const api = getApi();
    if (!api) return;
    const next = await api.toggle_maximize();
    setIsMaximized(next);
  };

  // Native chrome publishes this window's OS state. Observe it locally instead of
  // spawning API workers and JS replies throughout every resize gesture.
  // Other platforms retain the resize-based fallback.
  useEffect(() => {
    let cancelled = false;
    let throttle: ReturnType<typeof setTimeout> | null = null;

    const sync = () => {
      if (isRemote()) return;
      if (isNativeWindowChrome()) {
        setIsMaximized(document.documentElement.classList.contains("window-maximized"));
        return;
      }
      const api = getApi();
      if (!api?.is_window_maximized) return;
      void api.is_window_maximized()
        .then((max) => {
          if (!cancelled && !isNativeWindowChrome()) setIsMaximized(!!max);
        })
        .catch(() => {});
    };

    const onResize = () => {
      if (isNativeWindowChrome()) return;
      if (throttle) return; // coalesce a resize-drag burst
      sync(); // leading edge → instant flip on double-click maximise/restore
      throttle = setTimeout(() => {
        throttle = null;
        sync(); // trailing edge → settle to the final state
      }, 150);
    };

    const observer = new MutationObserver(() => {
      if (isNativeWindowChrome()) sync();
    });
    observer.observe(document.documentElement, { attributes: true, attributeFilter: ["class"] });
    sync(); // initial: window may already be maximised (e.g. restored session)
    window.addEventListener("pywebviewready", sync);
    window.addEventListener("resize", onResize);
    return () => {
      cancelled = true;
      if (throttle) clearTimeout(throttle);
      observer.disconnect();
      window.removeEventListener("pywebviewready", sync);
      window.removeEventListener("resize", onResize);
    };
  }, []);

  const connectionStatus: ListenerStatus = listenerStatus ?? {
    online: isOnline,
    wedged: isWedged,
    version: "",
    status_text: statusText,
    project_match: projectMatch,
    uefn_project_name: uefnProjectName,
  };
  const nav = useNavigationHistoryOptional();
  const showNav = !isFocus && !!nav;
  const headerActions = useAppHeaderActions();
  const { leftRailOpen, rightRailOpen, hasRightPanels, toggleRightRail, leftRailEnabled, rightRailEnabled } =
    useRightRailOpen();
  const overlaySession = useOverlayRailSession();
  const pluginContrib = usePluginContributions();
  const { isVisible: headerBtnVisible, setVisible: setHeaderBtnVisible } = useHeaderVisibility();
  const { hasUpdates: hasStoreUpdates } = useStoreUpdateBadge();
  const hasAppUpdate = useAppUpdateBadge();
  const narrowHeader = useNarrowLayout();
  // Plugin buttons show as soon as a plugin is installed, project or not: they were hidden
  // until a project opened, so a fresh install showed none (Ducky Account included).
  const listedHeaderButtons = useMemo(
    () => (isFocus ? [] : listedPluginHeaderButtons(pluginContrib.header_buttons)),
    [isFocus, pluginContrib.header_buttons],
  );
  const pluginHeaderButtons = useMemo(
    () =>
      listedHeaderButtons.filter((btn) =>
        headerBtnVisible(pluginHeaderButtonId(btn.plugin_id || btn.id, btn.id)),
      ),
    [headerBtnVisible, listedHeaderButtons],
  );
  const allPluginHeaderMenus = useMemo(
    () => (isFocus ? [] : sortPluginHeaderButtons(pluginContrib.header_menus ?? [])),
    [isFocus, pluginContrib.header_menus],
  );
  const pluginHeaderMenus = useMemo(
    () =>
      allPluginHeaderMenus.filter((menu) =>
        headerBtnVisible(pluginHeaderMenuId(menu.plugin_id || menu.id, menu.id)),
      ),
    [allPluginHeaderMenus, headerBtnVisible],
  );
  const headerMenu = useContextMenuState<null>();
  const compactHeader = narrowHeader;
  // Too many plugin icons for the center: fold them into the Plugins menu, like phones do.
  // Unfold once the center is as wide as the icons needed.
  const centerRef = useRef<HTMLDivElement>(null);
  const [pluginsOverflow, setPluginsOverflow] = useState(false);
  const pluginsExpandAt = useRef(0);
  useLayoutEffect(() => setPluginsOverflow(false), [pluginHeaderButtons.length]);
  useLayoutEffect(() => {
    const el = centerRef.current;
    if (!el || compactHeader || typeof ResizeObserver === "undefined") return;
    const check = () => {
      if (pluginsOverflow) {
        if (el.clientWidth >= pluginsExpandAt.current) setPluginsOverflow(false);
        return;
      }
      const kids = Array.from(el.children) as HTMLElement[];
      const gap = parseFloat(getComputedStyle(el).columnGap) || 0;
      const need = kids.reduce((w, k) => w + k.offsetWidth, 0) + gap * Math.max(0, kids.length - 1);
      if (need > el.clientWidth + 1) {
        pluginsExpandAt.current = need;
        setPluginsOverflow(true);
      }
    };
    check();
    const ro = new ResizeObserver(check);
    ro.observe(el);
    return () => ro.disconnect();
  }, [compactHeader, pluginsOverflow, pluginHeaderButtons.length]);
  const pluginHeader = compactHeader || pluginsOverflow ? (
    <PluginHeaderMenu buttons={pluginHeaderButtons} />
  ) : (
    pluginHeaderButtons.map((btn) => (
      <PluginHeaderItem key={`${btn.plugin_id || btn.id}:${btn.id}`} btn={btn} layout="icon" />
    ))
  );
  const saveAction = headerActions.save;
  // No open-project rule: every header button works with or without a project open.
  const workflowAction = headerActions.verseWorkflow;
  const problemsAction = headerActions.problems;
  const terminalAction = headerActions.terminal;
  const showChanges = true;
  const overlayLeftOpen = overlaySession.left;
  const overlayRightOpen = overlaySession.right;
  const leftRailShown = compactHeader
    ? overlayLeftOpen
    : layoutMode !== "sidebarHidden" && leftRailOpen;
  const rightRailShown = compactHeader ? overlayRightOpen : rightRailOpen;
  const layoutToggle = LAYOUT_TOGGLE_META[leftRailShown ? "full" : "sidebarHidden"];
  const LayoutToggleIcon = layoutToggle.Icon;
  const rightRailToggle = RIGHT_RAIL_TOGGLE_META[rightRailShown ? "open" : "closed"];
  const RightRailToggleIcon = rightRailToggle.Icon;
  const rightSidebarEnabled = hasRightPanels;
  const showWorkflow = !!(workflowAction?.connected && isOnline);
  const showNavButtons = showNav && headerBtnVisible("nav");
  const showSearch = !!showQuickOpen && headerBtnVisible("search");
  const showLeftSidebarToggle = leftRailEnabled && headerBtnVisible("leftSidebar");
  const showRightSidebarToggle = rightRailEnabled && headerBtnVisible("rightSidebar");
  const showProblemsBtn = headerBtnVisible("problems");
  const showTerminalBtn = headerBtnVisible("terminal");
  const showSandboxBtn = headerBtnVisible("sandbox");
  const showWorkflowsBtn = headerBtnVisible("workflows");
  const showLedgerBtn = showChanges && headerBtnVisible("ledger");
  const showActivityBtn = headerBtnVisible("activity");
  const hasVisibleTrailingTools =
    (showProblemsBtn && Boolean(problemsAction || (showWorkflow && workflowAction))) ||
    (showTerminalBtn && Boolean(terminalAction)) ||
    showSandboxBtn ||
    showWorkflowsBtn ||
    showLedgerBtn ||
    Boolean(saveAction) ||
    pluginHeaderMenus.length > 0 ||
    showActivityBtn;
  // Right-click anywhere on the header bar / icon areas: a switch per header button
  // (left/center, right-side toolbar, plugin buttons and plugin menus), hidden ones included,
  // matching Appearance → Header. Built-ins that can't show here are left out.
  const builtinApplies: Record<string, boolean> = {
    nav: showNav,
    leftSidebar: leftRailEnabled,
    rightSidebar: rightRailEnabled,
    search: !!showQuickOpen,
    problems: Boolean(problemsAction || (showWorkflow && workflowAction)),
    terminal: Boolean(terminalAction),
    sandbox: true,
    workflows: true,
    ledger: showChanges,
    activity: true,
  };
  const builtinIcons: Record<string, JSX.Element> = {
    nav: <Icons.ChevronLeft />,
    leftSidebar: <Icons.PanelLeft />,
    rightSidebar: <Icons.PanelRight />,
    search: <Icons.Search />,
    problems: <Icons.AlertTriangle />,
    terminal: <Icons.Terminal />,
    sandbox: <Icons.Grid />,
    workflows: <Icons.GitBranch />,
    ledger: <Icons.Diff />,
    activity: <Icons.Inbox />,
  };
  const pluginIcons = new Map<string, string | undefined>([
    ...listedHeaderButtons.map((btn): [string, string | undefined] => [
      pluginHeaderButtonId(btn.plugin_id || btn.id, btn.id),
      btn.icon,
    ]),
    ...allPluginHeaderMenus.map((menu): [string, string | undefined] => [
      pluginHeaderMenuId(menu.plugin_id || menu.id, menu.id),
      menu.icon,
    ]),
  ]);
  const catalogEntries = headerButtonCatalog(listedHeaderButtons, allPluginHeaderMenus).filter(
    (row) => builtinApplies[row.id] ?? true,
  );
  const headerMenuItems: ContextMenuItem[] = [];
  let prevSection: string | undefined;
  for (const row of catalogEntries) {
    const section = row.section ?? row.group;
    if (prevSection && section !== prevSection) {
      headerMenuItems.push({ id: `sep-${section}`, label: "", separator: true });
    }
    prevSection = section;
    const on = headerBtnVisible(row.id);
    headerMenuItems.push({
      id: row.id,
      label: row.label,
      icon:
        builtinIcons[row.id] ??
        (pluginIcons.has(row.id) ? resolvePluginHeaderIcon(pluginIcons.get(row.id)) : <Icons.Puzzle />),
      switch: true,
      checked: on,
      keepOpen: true,
      onClick: () => setHeaderBtnVisible(row.id, !on),
    });
  }
  const handleHeaderContextMenu = (e: React.MouseEvent) => {
    if (isFocus || headerMenuItems.length === 0) return;
    const target = e.target as HTMLElement | null;
    if (target?.closest(".window-controls, input, textarea, [contenteditable='true']")) return;
    headerMenu.open(e, null);
  };
  const onCycleLayout = () => {
    if (compactHeader) {
      toggleOverlayRail("left");
      return;
    }
    cycleLayoutMode();
  };
  const onToggleRight = () => {
    if (compactHeader) {
      toggleOverlayRail("right");
      return;
    }
    toggleRightRail();
  };

  const { setProblemsMenuOpen } = useProblemsMenuOpen();
  const { openPalette } = useQuickOpenBridge();
  const navButtons = showNavButtons ? (
    <div className="app-header-nav no-drag">
      <button
        type="button"
        className="icon-btn app-header-nav-btn"
        title="Back (Alt+Left)"
        aria-label="Go back"
        onClick={() => nav?.back()}
        disabled={!nav?.canBack}
      >
        <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2">
          <path d="M15 18l-6-6 6-6" />
        </svg>
      </button>
      <button
        type="button"
        className="icon-btn app-header-nav-btn"
        title="Forward (Alt+Right)"
        aria-label="Go forward"
        onClick={() => nav?.forward()}
        disabled={!nav?.canForward}
      >
        <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2">
          <path d="M9 18l6-6-6-6" />
        </svg>
      </button>
    </div>
  ) : null;

  // Phones: these tools sit in the Ducky menu, not the header.
  const phoneTools =
    compactHeader && !isFocus
      ? (close: () => void) => (
          <HeaderToolIcons
            onDone={close}
            showNav={showNavButtons}
            canBack={!!nav?.canBack}
            canForward={!!nav?.canForward}
            onBack={() => nav?.back()}
            onForward={() => nav?.forward()}
            layoutTitle={layoutToggle.title}
            onCycleLayout={onCycleLayout}
            showLeftToggle={showLeftSidebarToggle}
            rightTitle={rightRailToggle.title}
            onToggleRight={onToggleRight}
            rightEnabled={rightSidebarEnabled}
            showRightToggle={showRightSidebarToggle}
            showWorkflow={showWorkflow && showProblemsBtn}
            onCompile={workflowAction?.onCompile}
            onPush={workflowAction?.onPush}
            canPush={workflowAction?.canPush}
            compileBusy={workflowAction?.busy || workflowAction?.buildState === 3}
            onProblems={showProblemsBtn && problemsAction ? () => setProblemsMenuOpen(true) : undefined}
            onTerminal={
              showTerminalBtn && terminalAction
                ? () => {
                    const active = terminalAction.terminals.find((t) => t.active);
                    if (active) terminalAction.onGotoTerminal(active.id);
                    else terminalAction.onNewTerminal();
                  }
                : undefined
            }
            onLedger={showLedgerBtn ? () => requestOpenChangesTab() : undefined}
            onAutomations={showWorkflowsBtn ? () => requestOpenWorkflowsTab() : undefined}
            onApps={showSandboxBtn && !isRemote() ? () => requestOpenSandboxTab() : undefined}
            showSearch={showSearch}
            onSearch={showSearch ? () => openPalette("file") : undefined}
          />
        )
      : undefined;
  // Watching a PC window from the phone: only the Ducky menu and the View menu stay up top;
  // a pick in the Ducky menu ends the stream and shows Ducky.
  const streaming = isRemote() && !!watchWindowId;
  const headerTargetRef = useUiTarget("shell.header", { kind: "button", label: "Top bar", route: "chat" });
  const settingsTargetRef = useUiTarget("header.settings", {
    kind: "button",
    label: "Settings",
    route: "settings",
  });
  const workflowsTargetRef = useUiTarget("header.automations", {
    kind: "button",
    label: "Workflows",
    route: "workflows",
  });
  const changesTargetRef = useUiTarget("header.changes", {
    kind: "button",
    label: "Ledger",
    route: "changes",
  });

  // macOS keeps its traffic lights in the header's left corner instead of our buttons.
  const mac = isMacWindow();
  return (
    <header
      ref={headerTargetRef}
      data-platform={mac ? "mac" : undefined}
      onContextMenu={handleHeaderContextMenu}
      className={`glass-panel app-header${isFocus ? " app-header--focus" : ""} drag-region app-drag-surface${compactHeader ? " app-header--compact" : ""}${isRemote() ? " app-header--remote" : ""}${streaming ? " app-header--streaming" : ""}${mac ? " app-header--mac" : ""}`}
    >
      <div id="ducky-skin-header" className="ducky-skin-slot ducky-skin-slot--header" aria-hidden="true" />
      <div className="app-header-left">
          <div className="app-header-status-row">
            <span ref={settingsTargetRef}>
              <ConnectionStatusDropdown
                status={connectionStatus}
                projectName={project.path?.trim() ? project.name : undefined}
                hasStoreUpdates={hasStoreUpdates}
                hasAppUpdate={hasAppUpdate}
                onOpenSettings={() => {
                  // Settings is part of Ducky: show Ducky instead of the PC window.
                  if (streaming) onWatchWindowId?.("");
                  handleSettingsToggle();
                }}
                tabsTab={compactHeader && !isFocus}
                tools={phoneTools}
                onMenuAction={streaming ? () => onWatchWindowId?.("") : undefined}
                extra={
                  !isFocus && isRemote() ? (
                    <ProjectSelector
                      embedded
                      project={project}
                      onProjectChanged={onProjectChanged}
                      uefnProjectName={uefnProjectName}
                      projectMatch={projectMatch}
                      listenerOnline={isOnline}
                    />
                  ) : null
                }
              />
            </span>
            {isFocus ? (
              project.path?.trim() ? (
                <span className="app-header-project-label" title={project.path}>
                  {project.name}
                </span>
              ) : null
            ) : isRemote() ? null : (
              <ProjectSelector
                project={project}
                onProjectChanged={onProjectChanged}
                uefnProjectName={uefnProjectName}
                projectMatch={projectMatch}
                listenerOnline={isOnline}
              />
            )}
          </div>
      </div>

      {isFocus ? (
        <div className="app-header-drag-fill drag-region app-drag-surface" aria-hidden="true" />
      ) : null}

      {!isFocus ? (
        <div
          ref={centerRef}
          className="app-header-center drag-region app-drag-surface"
          data-header-menu
        >
          {compactHeader ? null : (
            <>
              {navButtons}
              {showSearch ? <QuickOpenBar /> : null}
              {showLeftSidebarToggle ? (
                <button
                  type="button"
                  onClick={onCycleLayout}
                  className={`icon-btn no-drag sidebar-toggle-btn sidebar-toggle-btn--${layoutMode}`}
                  title={layoutToggle.title}
                >
                  <LayoutToggleIcon />
                </button>
              ) : null}
              {showRightSidebarToggle ? (
                <button
                  type="button"
                  onClick={onToggleRight}
                  className={`icon-btn no-drag sidebar-toggle-btn sidebar-toggle-btn--right sidebar-toggle-btn--${rightRailOpen ? "full" : "sidebarHidden"} ${rightSidebarEnabled ? "" : "is-disabled"}`}
                  title={rightRailToggle.title}
                >
                  <RightRailToggleIcon />
                </button>
              ) : null}
            </>
          )}
          {pluginHeader}
        </div>
      ) : showSearch ? (
        <div className="app-header-center drag-region app-drag-surface">
          <QuickOpenBar />
        </div>
      ) : null}

      <div className="app-header-trailing" data-header-menu>
        {/* Watching a PC window: team and notifications are Ducky's, so they wait until you're back. */}
        {streaming ? null : (
        <>
        <span className="app-header-editor-actions">
          {showProblemsBtn && showWorkflow && workflowAction && !problemsAction ? (
            <div
              className="app-header-verse-workflow no-drag"
              title={workflowAction.lastLog || "Verse workflow"}
            >
              <button
                type="button"
                className="connection-status-btn app-header-workflow-btn"
                onClick={workflowAction.onCompile}
                disabled={workflowAction.busy || workflowAction.buildState === 3}
                title="Build Verse project"
              >
                <img src={workflowAction.buildIconSrc} alt="" draggable={false} />
              </button>
              {workflowAction.canPush ? (
                <button
                  type="button"
                  className="connection-status-btn app-header-workflow-btn"
                  onClick={workflowAction.onPush}
                  disabled={workflowAction.busy}
                  title="Push Verse changes"
                >
                  <img src="./verse-workflow/verse-icon-upload.svg" alt="" draggable={false} />
                </button>
              ) : null}
            </div>
          ) : null}
          {showProblemsBtn && problemsAction ? (
            <span className="app-header-problems">
              <VerseProblemsDropdown
                {...problemsAction}
                onOpenChange={onProblemsOpenChange}
                workflow={showWorkflow ? workflowAction : null}
              />
            </span>
          ) : null}
          {showTerminalBtn && terminalAction ? (
            <span className="app-header-terminal">
              <TerminalHeaderDropdown {...terminalAction} />
            </span>
          ) : null}
          {showSandboxBtn ? <SandboxAppsDropdown /> : null}
          {showWorkflowsBtn ? (
            <button
                ref={workflowsTargetRef}
                type="button"
                className="icon-btn no-drag"
                title="Workflows"
                aria-label="Open Workflows"
                onClick={() => requestOpenWorkflowsTab()}
              >
                <Icons.GitBranch />
            </button>
          ) : null}
          {showLedgerBtn ? (
            <button
              ref={changesTargetRef}
              type="button"
              className="icon-btn app-header-changes-btn"
              title="Ledger — everything the AI changed, and how to undo it"
              aria-label="Open ledger"
              onClick={() => requestOpenChangesTab()}
            >
              <Icons.Diff />
            </button>
          ) : null}
        </span>
        {saveAction ? (
          <button
            type="button"
            className="app-header-save-btn"
            onClick={saveAction.onSave}
            disabled={saveAction.saving || !saveAction.dirty}
            title="Save (Ctrl+S)"
          >
            {saveAction.saving ? "Saving…" : "Save"}
          </button>
        ) : null}

        {pluginHeaderMenus.map((menu) => (
          <PluginSurfaceBoundary key={`${menu.plugin_id}:${menu.id}`} pluginId={menu.plugin_id || ""} surface="header-menu" compact>
            <PluginMenuButton menu={menu} />
          </PluginSurfaceBoundary>
        ))}
        {showActivityBtn ? <BackgroundActivityDropdown /> : null}

        {hasVisibleTrailingTools ? <div className="app-header-divider" /> : null}
        </>
        )}

        <Suspense fallback={null}>
          {isRemote() && onWatchWindowId && watchWindowId && watchWindowId !== REMOTE_TRACKPAD_ID ? <RemoteTypeToggle /> : null}
          {isRemote() && onWatchWindowId ? (
            <RemoteWindowSelect
              value={watchWindowId}
              onChange={onWatchWindowId}
              projectName={project.path?.trim() ? project.name : undefined}
            />
          ) : null}
        </Suspense>

        {isRemote() || mac ? null : (
        <div className="window-controls">
          <button type="button" onClick={handleMinimize} className="window-control-btn no-drag" title="Minimize">
            <Icons.Minimize />
          </button>
          <button
            type="button"
            onClick={() => void handleMaximize()}
            className="window-control-btn no-drag"
            title={isMaximized ? "Restore" : "Maximize"}
          >
            {isMaximized ? <Icons.WindowRestore /> : <Icons.Maximize />}
          </button>
          <button
            type="button"
            onClick={handleClose}
            className="window-control-btn is-close no-drag"
            title={isFocus ? "Close" : "Hide to tray"}
          >
            <Icons.Close />
          </button>
        </div>
        )}
      </div>
      {headerMenu.menu ? (
        <ContextMenu
          x={headerMenu.menu.x}
          y={headerMenu.menu.y}
          items={headerMenuItems}
          onClose={headerMenu.close}
        />
      ) : null}
    </header>
  );
}

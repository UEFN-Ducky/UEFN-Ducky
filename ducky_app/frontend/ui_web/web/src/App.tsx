import { lazy, type ReactNode, Suspense, useCallback, useEffect, useState } from "react";
import { ConfirmModalProvider } from "./contexts/ConfirmModalContext";
import { PluginModelPickerHost } from "./plugin-ui/PluginModelPickerHost";
import { installTerminalApprovals } from "./terminal/terminalApprovals";
import { EditorWorkspaceBridgeProvider } from "./contexts/EditorWorkspaceBridge";
import { QuickOpenBridgeProvider } from "./contexts/QuickOpenBridge";
import { AskAiBridgeProvider } from "./contexts/AskAiBridge";
import { ProblemsDuckyBridgeProvider } from "./contexts/ProblemsDuckyBridge";
import { AppearanceProvider } from "./theme/AppearanceContext";
import { ThemeProvider } from "./theme/ThemeProvider";
import { AppearanceFxBridge } from "./theme/AppearanceFxBridge";
import { AppearanceCssBridge } from "./theme/AppearanceCssBridge";
import { AppearanceSkinBridge } from "./theme/AppearanceSkinBridge";
import { SoundFxBridge } from "./sfx/SoundFxBridge";
import { MicPermissionModal } from "./voice/MicPermissionModal";
import { RemotePairModal } from "./components/RemotePairModal";
import { loadAudioSettings } from "./voice/audioSettings";
import { loadFollowCodeSettings } from "./verse-editor/queue/followCodeSettings";
import { DuckyCatalogProvider } from "./components/ducky/DuckyCatalogContext";
import { AppHeaderActionsProvider } from "./contexts/AppHeaderActionsContext";
import { VerseDiagnosticsSettingsProvider } from "./contexts/VerseDiagnosticsSettingsContext";
import { TerminalsSettingsProvider } from "./contexts/TerminalsSettingsContext";
import { ProjectFilesSettingsProvider } from "./contexts/ProjectFilesSettingsContext";
import { Header } from "./components/Header";
import { ZenHeader } from "./components/ZenHeader";
import { useUeFnLaunching } from "./components/useUeFnLaunching";
import { initialRemoteView, REMOTE_TRACKPAD_ID } from "./components/remoteTrackpadMath";
import { RemoteWindowSender } from "./components/RemoteWindowSender";
import { installDirectPeerOnDesktop } from "./remote/directPeer";
import { installLocalSecretFetch, loadLocalSecret } from "./remote/remoteSocket";
import { installLivePeerHostOnDesktop } from "./rtc/peerHost";
import { isRemote } from "./hooks/usePanelApi";
import { onApiReady } from "./hooks/onApiReady";
import { WindowDrag } from "./components/WindowDrag";
import { WindowResize } from "./components/WindowResize";
import { ChatView } from "./views/ChatView";
import { FocusView } from "./views/FocusView";
import { useListenerStatus } from "./hooks/useListenerStatus";
import { useConnectionIcon } from "./hooks/useConnectionIcon";
import { useProject } from "./hooks/useProject";
import { useVersionCheck } from "./hooks/useVersionCheck";
import { useChatLayoutMode } from "./hooks/useChatLayoutMode";
import { useOsFileDropGuard } from "./hooks/useOsFileDropGuard";
import { installAgentEventBus } from "./hooks/useAgentEventBus";
import { applyGraphFocusPush } from "./hooks/graphActivity";
import { installPanelPushBus, subscribePanelPush } from "./hooks/usePanelPushBus";
import { queuePluginTrustRequest } from "./hooks/pluginTrustRequest";
import { UpdateAvailableModal } from "./components/UpdateAvailableModal";
import { UpdateLockOverlay } from "./components/UpdateLockOverlay";
import { WhatsNewHost } from "./components/WhatsNewHost";
import { AutoUpdateActivity } from "./components/AutoUpdateActivity";
import {
  NavigationHistoryProvider,
  useNavigationHistoryOptional,
} from "./navigation/NavigationHistoryContext";
import { UndoHistoryProvider, useUndoHistoryOptional } from "./navigation/UndoHistoryContext";
import { useNavigationShortcuts } from "./navigation/useNavigationShortcuts";
import { useUndoShortcuts } from "./navigation/useUndoShortcuts";
import { requestOpenSettings } from "./navigation/openSettingsTab";
import { installDeepLinkListeners, peekStoreInstallRequest, requestOpenStore } from "./navigation/deepLinks";
import { installOpenFromNotification, installOpenFromParent } from "./remote/openFromParent";
import { nextChatLayoutMode } from "./types/panel";
import { WINDOW_ID } from "./tabs/tabRegistryClient";
import { persistDockSnapshot, readDockSnapshot } from "./workspace/workspaceDockStorage";
import { PluginShellBootBridge } from "./plugin-ui/shellBoot";
import { PluginCrashBanner } from "./plugin-ui/PluginCrashBanner";
import { installScopeAlerts } from "./plugin-ui/scopeAlerts";
import { installIslandUpdates } from "./hooks/islandUpdates";
import { installPluginFaultGuards } from "./plugin-ui/pluginCrashGuard";
import { useHydratePluginUiPrefs } from "./hooks/usePluginUiPrefs";
import { installModelsCatalogAutoRefresh } from "./hooks/modelsCatalogCache";
import { UiRpcBridge } from "./ui-targets/UiRpcBridge";
import { WalkthroughHost } from "./walkthrough";
import { ShowMeLayer } from "./showme/ShowMeLayer";
import { NativeTextMenu } from "./components/NativeTextMenu";
import { GatewaySetupNotice } from "./components/GatewaySetupNotice";
// App-level ErrorBoundary lives in main.tsx.

import { decodeFocusParam } from "./hooks/useFocusWindow";

// Remote view (phone watching the PC): its own chunk, loaded the first time it shows.
const remoteView = () => import("./components/RemoteWindowView");
const RemoteWindowOverlay = lazy(() => remoteView().then((m) => ({ default: m.RemoteWindowOverlay })));
const RemoteWindowLaunching = lazy(() => remoteView().then((m) => ({ default: m.RemoteWindowLaunching })));
const RemoteTrackpad = lazy(() => import("./components/RemoteTrackpad").then((m) => ({ default: m.RemoteTrackpad })));

// Ducky's own local server wants the launcher's secret from this PC's page (S2.5): learn
// it first thing, then every same-origin fetch and local socket carries it.
installLocalSecretFetch();
void loadLocalSecret();

const focusId = decodeFocusParam(new URLSearchParams(window.location.search).get("focus") ?? "");
const NOOP = () => {};

function PluginPrefsHydrate() {
  useHydratePluginUiPrefs();
  return null;
}
/** App-level wiring for history + undo gestures and view apply on back/forward. */
/** Agent enable of AI/local plugin → open Store + queue user trust confirm. */
/** Chat save/delete of a workflow opens the Workflows editor immediately. */
function GraphFocusBridge() {
  useEffect(() => {
    installAgentEventBus();
    installPanelPushBus();
    return subscribePanelPush((event) => {
      if (event.type === "graph_focus") applyGraphFocusPush(event);
    });
  }, []);
  return null;
}

/** Lock events (a refused agent write, a teammate's ask, a lost lock) whichever panels are open. */
function ScopeAlertsBridge() {
  useEffect(() => {
    installScopeAlerts();
    installIslandUpdates(); // another PC pushed to the open island
  }, []);
  return null;
}

function PluginTrustBridge() {
  useEffect(() => {
    // HTTP poll must run even before ChatView mounts — Store enable/uninstall
    // pushes uefn_plugins_changed over /__panel_events.
    installAgentEventBus();
    installPanelPushBus();
    return subscribePanelPush((event) => {
      if (event.type !== "uefn_plugin_trust_request") return;
      const pluginId = (event.plugin_id || "").trim();
      if (!pluginId) return;
      queuePluginTrustRequest({
        pluginId,
        source: event.source || "ai",
        detail: event.detail || "",
      });
      requestOpenSettings("Store");
    });
  }, []);
  return null;
}

function AppShortcutsBridge() {
  const nav = useNavigationHistoryOptional();
  const undo = useUndoHistoryOptional();
  useNavigationShortcuts(nav?.back ?? NOOP, nav?.forward ?? NOOP);
  useUndoShortcuts(undo?.undo ?? NOOP, undo?.redo ?? NOOP);
  return null;
}

/** Zen is the desktop window's: a phone has no window to make full screen. */
function DesktopZen({ children }: { children: ReactNode }) {
  return isRemote() ? <>{children}</> : <ZenHeader>{children}</ZenHeader>;
}

export default function App() {
  // Window-wide: never let an OS-file drop reach WebView2's default handler
  // (which pops the Windows "open with" dialog). Runs in focus windows too.
  useOsFileDropGuard();
  useEffect(() => installPluginFaultGuards(), []);
  // Agent command cards (in their chat, or the header list) in every window, focus ones too.
  useEffect(() => { installTerminalApprovals(); }, []);
  if (focusId) {
    return (
      <>
        <FocusView focusId={focusId} />
        <AutoUpdateActivity showActivity={false} />
      </>
    );
  }
  // The site's Ducky Mouse button opens the panel straight on the trackpad.
  const [watchWindowId, setWatchWindowId] = useState(() => (isRemote() ? initialRemoteView(window.location.search) : ""));
  const uefnLaunching = useUeFnLaunching();
  // Desktop only: answer direct (tunnel-free) Remote View offers.
  useEffect(() => installDirectPeerOnDesktop(), []);
  // Desktop main window only: the peer connections of live editing on a team copy.
  useEffect(() => installLivePeerHostOnDesktop(), []);
  const { mode: layoutMode, setMode: setLayoutMode } = useChatLayoutMode();
  const [sidebarRefresh, setSidebarRefresh] = useState(0);
  const [projectRefresh, setProjectRefresh] = useState(0);
  const listener = useListenerStatus(8000, projectRefresh);
  useConnectionIcon(listener);

  const bumpSidebar = useCallback(() => {
    setSidebarRefresh((n) => n + 1);
    setProjectRefresh((n) => n + 1);
  }, []);

  const project = useProject(15000, projectRefresh, bumpSidebar);
  const versionCheck = useVersionCheck();

  const hasProject = !!project.path?.trim();

  const cycleLayoutMode = useCallback(() => {
    const snapshot = readDockSnapshot(WINDOW_ID);
    const next = nextChatLayoutMode(layoutMode, snapshot.leftRailOpen);
    setLayoutMode(next);
    persistDockSnapshot({ ...snapshot, leftRailOpen: next === "full" }, WINDOW_ID);
  }, [layoutMode, setLayoutMode]);

  useEffect(() => {
    void loadAudioSettings();
    void loadFollowCodeSettings();
  }, []);

  // uefn-ducky:// deep links (website Store "Install in app") — live + cold start.
  useEffect(() => {
    return installDeepLinkListeners();
  }, []);

  // Remote View on the phone: a tapped "agent finished" notification opens that chat or workflow.
  useEffect(() => {
    return installOpenFromParent();
  }, []);

  // A clicked Windows notification (frontend/notifications.py) opens its chat or workflow.
  useEffect(() => installOpenFromNotification(), []);

  // Signed-out launch: Plugins library → Ducky Account details (do not auto-start pairing).
  useEffect(() => {
    if (isRemote()) return;
    return onApiReady((api) => {
      void (async () => {
        try {
          const row = await api.duckyos_get_status?.();
          if (!row || row.logged_in) return;
          if (peekStoreInstallRequest()) return;
          requestOpenStore({ slug: "account" });
        } catch {
          /* ignore */
        }
      })();
    });
  }, []);

  // Gateway Install/Enable/Disable → refresh Ducky model picker without restart.
  useEffect(() => {
    installModelsCatalogAutoRefresh();
  }, []);

  // Settings is only ever an editor tab in ChatView, with or without a project.
  const mainContent = (
    <ChatView
      layoutMode={layoutMode}
      sidebarRefresh={sidebarRefresh}
      projectSlug={project.slug}
      projectPath={project.path}
    />
  );

  return (
    <ConfirmModalProvider>
    <EditorWorkspaceBridgeProvider>
    <AskAiBridgeProvider>
    <ProblemsDuckyBridgeProvider>
    <QuickOpenBridgeProvider>
    <AppearanceProvider>
      <DuckyCatalogProvider>
      <AppHeaderActionsProvider>
      <TerminalsSettingsProvider>
      <ProjectFilesSettingsProvider>
      <VerseDiagnosticsSettingsProvider>
      <ThemeProvider />
      <PluginModelPickerHost />
      <AppearanceCssBridge />
      <AppearanceFxBridge />
      <AppearanceSkinBridge />
      <SoundFxBridge />
      <WindowResize />
      <WindowDrag />
      <NavigationHistoryProvider>
      <UndoHistoryProvider>
      <AppShortcutsBridge />
      <PluginTrustBridge />
      <GraphFocusBridge />
      <ScopeAlertsBridge />
      <PluginPrefsHydrate />
      <PluginShellBootBridge />
      <UiRpcBridge />
      <WalkthroughHost />
      <ShowMeLayer />
      <NativeTextMenu />
      <GatewaySetupNotice />
      <div className="app-container">
        <div id="ducky-skin-frame" className="ducky-skin-slot ducky-skin-slot--frame" aria-hidden="true" />
        <PluginCrashBanner />
        <DesktopZen>
        <Header
          isOnline={listener.online}
          isWedged={listener.wedged}
          statusText={listener.status_text}
          listenerStatus={listener}
          projectMatch={listener.project_match}
          uefnProjectName={listener.uefn_project_name}
          project={project}
          layoutMode={layoutMode}
          cycleLayoutMode={cycleLayoutMode}
          hasProject={hasProject}
          showQuickOpen={hasProject}
          onProjectChanged={bumpSidebar}
          watchWindowId={watchWindowId}
          onWatchWindowId={setWatchWindowId}
        />
        </DesktopZen>

        <main className="app-main">{mainContent}</main>
        {!isRemote() ? <RemoteWindowSender /> : null}
        <Suspense fallback={null}>
          {watchWindowId === REMOTE_TRACKPAD_ID ? (
            <RemoteTrackpad />
          ) : watchWindowId ? (
            <RemoteWindowOverlay hwnd={watchWindowId} />
          ) : uefnLaunching ? (
            <RemoteWindowLaunching label={uefnLaunching} />
          ) : null}
        </Suspense>
      </div>
      {versionCheck.status?.remote_version && !(versionCheck.status.update_pack && versionCheck.status.channel === "installed") && (
        <UpdateAvailableModal
          open={versionCheck.showModal}
          status={versionCheck.status}
          onDismiss={versionCheck.dismiss}
        />
      )}
      <UpdateLockOverlay />
      <WhatsNewHost />
      <AutoUpdateActivity showActivity />
      <MicPermissionModal />
      <RemotePairModal />
      </UndoHistoryProvider>
      </NavigationHistoryProvider>
      </VerseDiagnosticsSettingsProvider>
      </ProjectFilesSettingsProvider>
      </TerminalsSettingsProvider>
      </AppHeaderActionsProvider>
      </DuckyCatalogProvider>
    </AppearanceProvider>
    </QuickOpenBridgeProvider>
    </ProblemsDuckyBridgeProvider>
    </AskAiBridgeProvider>
    </EditorWorkspaceBridgeProvider>
    </ConfirmModalProvider>
  );
}

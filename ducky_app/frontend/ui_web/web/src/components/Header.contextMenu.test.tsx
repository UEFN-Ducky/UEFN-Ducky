// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AppHeaderActionsProvider, useRegisterAppHeaderActions } from "../contexts/AppHeaderActionsContext";
import { Header } from "./Header";
import { useEffect } from "react";

vi.mock("./ConnectionStatusDropdown", () => ({
  ConnectionStatusDropdown: () => <div data-testid="conn-status" />,
}));
vi.mock("./ProjectSelector", () => ({
  ProjectSelector: () => <div data-testid="project-selector" />,
}));
vi.mock("../contexts/QuickOpenBridge", () => ({
  useQuickOpenBridge: () => ({ openPalette: vi.fn() }),
}));
vi.mock("./quick-open/QuickOpenBar", () => ({
  QuickOpenBar: () => <div data-testid="quick-open" />,
}));
vi.mock("./SandboxAppsDropdown", () => ({
  SandboxAppsDropdown: () => <button type="button" data-testid="sandbox-btn">Sandbox</button>,
}));
vi.mock("./BackgroundActivityDropdown", () => ({
  BackgroundActivityDropdown: () => <button type="button" data-testid="activity-btn">Activity</button>,
}));
vi.mock("./PluginHeaderMenu", () => ({
  PluginMenuButton: ({ menu }: { menu: { id: string; title?: string } }) => (
    <button type="button" data-testid={`plugin-menu-${menu.id}`}>
      {menu.title || menu.id}
    </button>
  ),
}));
vi.mock("./VerseProblemsDropdown", () => ({
  VerseProblemsDropdown: () => <button type="button" data-testid="problems-btn">Problems</button>,
}));
vi.mock("../terminal/TerminalHeaderDropdown", () => ({
  TerminalHeaderDropdown: () => <button type="button" data-testid="terminal-btn">Terminals</button>,
}));
vi.mock("../hooks/usePluginContributions", () => ({
  usePluginContributions: () => ({
    header_buttons: [],
    header_menus: [{ id: "team", title: "Team", plugin_id: "team-sync", ui: "panel:team" }],
  }),
}));
vi.mock("../hooks/useRightRailOpen", () => ({
  useRightRailOpen: () => ({
    leftRailOpen: true,
    rightRailOpen: false,
    hasRightPanels: true,
    toggleRightRail: vi.fn(),
    leftRailEnabled: true,
    rightRailEnabled: true,
  }),
}));
vi.mock("../hooks/useNarrowLayout", () => ({ useNarrowLayout: () => false }));
vi.mock("../hooks/useOverlayRailSession", () => ({
  useOverlayRailSession: () => ({ left: false, right: false }),
}));
vi.mock("../hooks/useStoreUpdateBadge", () => ({
  useStoreUpdateBadge: () => ({ hasUpdates: false }),
}));
vi.mock("../hooks/usePanelApi", () => ({
  getApi: () => null,
  isRemote: () => false,
}));
vi.mock("../utils/nativeWindowChrome", () => ({
  isMacWindow: () => false,
  isNativeWindowChrome: () => false,
}));

function SeedActions() {
  const { setHeaderActions } = useRegisterAppHeaderActions();
  useEffect(() => {
    setHeaderActions({
      problems: {
        status: "ok",
        errorCount: 0,
        warningCount: 0,
        files: [],
        scanProgress: null,
        fullScanActive: false,
        scanInProgress: false,
        fileCheckInProgress: false,
        onNavigate: vi.fn(),
        onRefresh: vi.fn(),
        onRefreshActiveFile: null,
        activeFileName: null,
        onStopScan: vi.fn(),
      },
      terminal: {
        terminals: [],
        defaultShell: "bash",
        onShellChange: vi.fn(),
        onGotoTerminal: vi.fn(),
        onCloseTerminal: vi.fn(),
        onNewTerminal: vi.fn(),
      },
    });
  }, [setHeaderActions]);
  return null;
}

const mem = new Map<string, string>();

beforeEach(() => {
  mem.clear();
  vi.stubGlobal("localStorage", {
    getItem: (key: string) => mem.get(key) ?? null,
    setItem: (key: string, value: string) => {
      mem.set(key, String(value));
    },
    removeItem: (key: string) => {
      mem.delete(key);
    },
  });
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("Header right-click show/hide menu", () => {
  it("opens from right-side icons, lists all toolbar and plugin menu toggles, and hides/restores icons", () => {
    render(
      <AppHeaderActionsProvider>
        <SeedActions />
        <Header
          isOnline
          layoutMode="full"
          cycleLayoutMode={vi.fn()}
          hasProject
          showQuickOpen
        />
      </AppHeaderActionsProvider>,
    );

    const problemsBtn = screen.getByTestId("problems-btn");
    expect(problemsBtn).toBeTruthy();
    expect(screen.getByTestId("terminal-btn")).toBeTruthy();
    expect(screen.getByTestId("sandbox-btn")).toBeTruthy();
    expect(screen.getByLabelText("Open Workflows")).toBeTruthy();
    expect(screen.getByLabelText("Open ledger")).toBeTruthy();
    expect(screen.getByTestId("plugin-menu-team")).toBeTruthy();
    expect(screen.getByTestId("activity-btn")).toBeTruthy();

    // Right-clicking directly on a right-side header icon opens the Show/Hide menu.
    fireEvent.contextMenu(problemsBtn);

    const menuItems = screen
      .getAllByRole("menuitemcheckbox")
      .map((el) => el.querySelector(".context-menu-label")?.textContent?.trim());
    expect(menuItems).toEqual([
      "Left sidebar button",
      "Right sidebar button",
      "Search",
      "Problems",
      "Terminals",
      "Sandbox apps",
      "Workflows",
      "Ledger",
      "Background activity",
      "Team",
    ]);

    // Toggling Problems, Ledger, and Team off hides them immediately while keeping the menu open.
    fireEvent.click(screen.getByRole("menuitemcheckbox", { name: "Problems" }));
    fireEvent.click(screen.getByRole("menuitemcheckbox", { name: "Ledger" }));
    fireEvent.click(screen.getByRole("menuitemcheckbox", { name: "Team" }));

    expect(screen.queryByTestId("problems-btn")).toBeNull();
    expect(screen.queryByLabelText("Open ledger")).toBeNull();
    expect(screen.queryByTestId("plugin-menu-team")).toBeNull();

    // Toggling Problems back on restores it immediately.
    fireEvent.click(screen.getByRole("menuitemcheckbox", { name: "Problems" }));
    expect(screen.getByTestId("problems-btn")).toBeTruthy();
  });

  it("does not open the header visibility menu when right-clicking window controls", () => {
    render(
      <AppHeaderActionsProvider>
        <Header isOnline layoutMode="full" cycleLayoutMode={vi.fn()} hasProject />
      </AppHeaderActionsProvider>,
    );

    fireEvent.contextMenu(screen.getByTitle("Minimize"));
    expect(screen.queryByRole("menu")).toBeNull();
  });
});

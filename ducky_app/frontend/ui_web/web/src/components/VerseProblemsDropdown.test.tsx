// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { AppHeaderActionsProvider } from "../contexts/AppHeaderActionsContext";
import { VerseProblemsDropdown } from "./VerseProblemsDropdown";
import type { ScanFileStatus, ScanProgressState } from "../verse-editor/lsp/fileDiagnosticRegistry";

vi.mock("../contexts/ProblemsDuckyBridge", () => ({
  useProblemsDuckyBridge: () => ({ handlers: null }),
}));

afterEach(() => {
  cleanup();
});

function makeProgress(): ScanProgressState {
  const paths = [
    "content/verse/active_file.verse",
    "content/verse/broken.verse",
    "content/verse/clean_one.verse",
    "content/verse/pending_a.verse",
    "content/verse/pending_b.verse",
  ];
  const fileStatuses = new Map<string, ScanFileStatus>([
    ["content/verse/active_file.verse", "active"],
    ["content/verse/broken.verse", "done"],
    ["content/verse/clean_one.verse", "done"],
    ["content/verse/pending_a.verse", "pending"],
    ["content/verse/pending_b.verse", "pending"],
  ]);
  return {
    total: 5,
    done: 2,
    phase: "checking",
    currentPath: "content/verse/active_file.verse",
    message: "Checking active_file.verse (2/5)",
    startedAt: Date.now() - 4000,
    paths,
    fileStatuses,
  };
}

describe("VerseProblemsDropdown", () => {
  it("groups scan rows by active and problems first, collapsing pending and clean by default", () => {
    const onNavigate = vi.fn();
    render(
      <AppHeaderActionsProvider>
        <VerseProblemsDropdown
          status="scanning"
          errorCount={1}
          warningCount={0}
          files={[
            {
              path: "content/verse/broken.verse",
              errors: 1,
              warnings: 0,
              items: [{ line: 12, column: 4, message: "Unknown identifier `foo`", severity: "error" }],
            },
          ]}
          scanProgress={makeProgress()}
          fullScanActive
          scanInProgress
          fileCheckInProgress={false}
          onNavigate={onNavigate}
          onRefresh={vi.fn()}
          onRefreshActiveFile={null}
          activeFileName={null}
          onStopScan={vi.fn()}
        />
      </AppHeaderActionsProvider>,
    );

    fireEvent.click(screen.getByRole("button", { name: /Problems:/i }));

    // Active file and found problems are visible immediately without scrolling past Pending rows.
    expect(screen.getByText("active_file.verse")).toBeTruthy();
    expect(screen.getByText("broken.verse")).toBeTruthy();
    expect(screen.getByText("Unknown identifier `foo`")).toBeTruthy();
    expect(screen.getByText("2/5 files (40%)")).toBeTruthy();

    // Pending and clean rows are collapsed behind summary toggles by default.
    expect(screen.queryByText("pending_a.verse")).toBeNull();
    expect(screen.queryByText("clean_one.verse")).toBeNull();

    // Expanding Pending reveals pending files on demand.
    fireEvent.click(screen.getByRole("button", { name: /Pending/i }));
    expect(screen.getByText("pending_a.verse")).toBeTruthy();
    expect(screen.getByText("pending_b.verse")).toBeTruthy();

    // Clicking a found problem during a scan navigates directly to it.
    fireEvent.click(screen.getByText("Unknown identifier `foo`"));
    expect(onNavigate).toHaveBeenCalledWith("content/verse/broken.verse", 12, 4);
  });

  it("clamps menu maxHeight to available viewport space below trigger", () => {
    const origHeight = window.innerHeight;
    Object.defineProperty(window, "innerHeight", { value: 360, configurable: true });
    try {
      render(
        <AppHeaderActionsProvider>
          <VerseProblemsDropdown
            status="ok"
            errorCount={0}
            warningCount={0}
            files={[]}
            scanProgress={null}
            fullScanActive={false}
            scanInProgress={false}
            fileCheckInProgress={false}
            onNavigate={vi.fn()}
            onRefresh={vi.fn()}
            onRefreshActiveFile={null}
            activeFileName={null}
            onStopScan={vi.fn()}
          />
        </AppHeaderActionsProvider>,
      );

      fireEvent.click(screen.getByRole("button", { name: /Problems:/i }));
      const menu = document.querySelector(".verse-problems-menu") as HTMLElement | null;
      expect(menu).not.toBeNull();
      const maxH = parseInt(menu?.style.maxHeight || "0", 10);
      expect(maxH).toBeGreaterThanOrEqual(200);
      expect(maxH).toBeLessThanOrEqual(360 - 12);
    } finally {
      Object.defineProperty(window, "innerHeight", { value: origHeight, configurable: true });
    }
  });
});

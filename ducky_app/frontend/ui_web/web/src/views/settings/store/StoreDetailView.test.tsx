// @vitest-environment jsdom
import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { APP_CODE_WARNING, runsAppCode, StoreDetailView } from "./StoreDetailView";
import type { StoreItemHandlers } from "./StoreActions";

const handlers: StoreItemHandlers = {
  onInstall: vi.fn(),
  onToggle: vi.fn(),
  onUninstall: vi.fn(),
};

describe("StoreDetailView pending slug", () => {
  it("renders a loading pane instead of null while the catalog row is missing", () => {
    render(
      <StoreDetailView
        item={null}
        pendingSlug="blender"
        jobs={{}}
        actionBusy={{}}
        handlers={handlers}
        onBack={() => {}}
      />,
    );
    expect(screen.getByText("Back")).toBeTruthy();
    expect(screen.getByText("Loading blender…")).toBeTruthy();
  });

  it("returns nothing when there is no item and no pending slug", () => {
    const { container } = render(
      <StoreDetailView item={null} jobs={{}} actionBusy={{}} handlers={handlers} onBack={() => {}} />,
    );
    expect(container.innerHTML).toBe("");
  });

  it("shows not-found copy when the catalog loaded without that slug", () => {
    render(
      <StoreDetailView
        item={null}
        pendingSlug="blender"
        catalogReady
        jobs={{}}
        actionBusy={{}}
        handlers={handlers}
        onBack={() => {}}
      />,
    );
    expect(screen.getByText("No Plugins listing for blender.")).toBeTruthy();
  });
});

describe("plugins that run code in the main window", () => {
  const plugin = (contributes_summary: string[]) => ({
    slug: "fx", name: "Fx", kind: "plugin", state: "available", enabled: false, contributes_summary,
  });

  it("an appearance effect or skin is flagged; tools and themes are not", () => {
    expect(runsAppCode(plugin(["effects"]))).toBe(true);
    expect(runsAppCode(plugin(["skin", "sounds"]))).toBe(true);
    expect(runsAppCode(plugin(["themes", "tools"]))).toBe(false);
    expect(runsAppCode({ slug: "x" })).toBe(false);
  });

  it("the detail page says so for an effect plugin and not for others", () => {
    const { unmount } = render(
      <StoreDetailView item={plugin(["effects"])} jobs={{}} actionBusy={{}} handlers={handlers} onBack={() => {}} />,
    );
    expect(screen.getByTestId("store-app-code-warning").textContent).toBe(APP_CODE_WARNING);
    unmount();
    render(<StoreDetailView item={plugin(["tools"])} jobs={{}} actionBusy={{}} handlers={handlers} onBack={() => {}} />);
    expect(screen.queryByTestId("store-app-code-warning")).toBeNull();
  });
});

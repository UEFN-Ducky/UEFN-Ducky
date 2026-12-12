// @vitest-environment jsdom
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("./usePanelApi", () => ({ getApi: () => null }));

const { noteAppUpdateStatus, noteAutoUpdateStatus, resetAppUpdateBadgeForTests, useAppUpdateBadge } = await import(
  "./useAppUpdateBadge"
);
import type { AppUpdateStatus } from "../types/panel";

const feed = (over: Partial<AppUpdateStatus>): AppUpdateStatus => ({
  local_version: "1.2.548", remote_version: "1.2.549", update_available: false, installed: true,
  channel: "installed", install_location: null, install_scope: null, installer_url: null,
  installer_sha256: null, release_notes: null, download_url: "", error: null, ...over,
});

function Probe() {
  return <span data-testid="badge">{useAppUpdateBadge() ? "on" : "off"}</span>;
}

describe("the UEFN Ducky update badge", () => {
  afterEach(() => {
    cleanup();
    resetAppUpdateBadgeForTests();
  });

  it("lights while the feed offers a newer release, and goes out once it doesn't", () => {
    // Dec 12 2026: a new release sat unseen behind Settings → General → Check for updates.
    const view = render(<Probe />);
    expect(view.getByTestId("badge").textContent).toBe("off");
    act(() => noteAppUpdateStatus(feed({ update_available: true })));
    expect(view.getByTestId("badge").textContent).toBe("on");
    act(() => noteAppUpdateStatus(feed({ update_available: false, feed_status: "up_to_date" })));
    expect(view.getByTestId("badge").textContent).toBe("off");
  });

  it("stays off on a dev build, which never updates itself", () => {
    const view = render(<Probe />);
    act(() => noteAppUpdateStatus(feed({ update_available: true, channel: "dev" })));
    expect(view.getByTestId("badge").textContent).toBe("off");
  });

  it("lights while the background update downloads or waits to switch", () => {
    const view = render(<Probe />);
    for (const phase of ["downloading", "switching", "ready"] as const) {
      act(() => noteAutoUpdateStatus({ phase, version: "1.2.549" }));
      expect(view.getByTestId("badge").textContent).toBe("on");
    }
    for (const phase of ["idle", "updated", "failed", "off"] as const) {
      act(() => noteAutoUpdateStatus({ phase, version: "1.2.549" }));
      expect(view.getByTestId("badge").textContent).toBe("off");
    }
  });
});

// @vitest-environment jsdom
import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const api = {
  get_version: vi.fn(async () => "1.2.548"),
  get_app_patch_notes: vi.fn(async () => ({ versions: [] })),
  get_auto_update_status: vi.fn(async () => ({ phase: "idle", version: "" })),
  get_app_update_status: vi.fn(async () => ({
    local_version: "1.2.548", remote_version: "1.2.549", update_available: true, installed: true,
    channel: "installed", install_location: null, install_scope: null, installer_url: null,
    installer_sha256: null, release_notes: null, download_url: "", feed_status: "update_available", error: null,
  })),
  apply_auto_update_now: vi.fn(),
};
vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => api }));
vi.mock("../../components/ErrorBoundary", () => ({ UEFN_DUCKY_DOWNLOAD_PAGE: "https://uefnducky.org/download" }));
vi.mock("../../update/appUpdate", () => ({
  getAppUpdateState: () => ({ active: false, stage: "idle" }),
  subscribeAppUpdate: () => () => {},
  startAppUpdate: vi.fn(),
}));

const { AppSection } = await import("./AppSection");
const { startAppUpdate } = await import("../../update/appUpdate");

describe("Settings → General → App Info", () => {
  afterEach(cleanup);

  it("checks for an update as soon as it opens, without installing anything", async () => {
    // Dec 12 2026: an update sat unseen behind "Check for updates" until it was pressed.
    render(<AppSection />);
    await waitFor(() => expect(screen.getByRole("button", { name: "Update to v1.2.549" })).toBeTruthy());
    expect(api.get_app_update_status).toHaveBeenCalledTimes(1);
    expect(startAppUpdate).not.toHaveBeenCalled();
    expect(api.apply_auto_update_now).not.toHaveBeenCalled();
    // An update that is only available offers no web Setup: that is for updating that keeps failing.
    expect(screen.queryByRole("button", { name: "Get the new version" })).toBeNull();
  });
});

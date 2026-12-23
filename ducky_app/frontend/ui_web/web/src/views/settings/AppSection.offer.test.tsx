// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

// What the background updater says on each poll (every 3 s), in order; the last one repeats.
let polls: Array<Record<string, unknown>> = [];
const failedTry = (tries: number) => ({ phase: "failed", version: "1.2.553", error: "HTTP Error 503", failures: tries, offer_setup: tries >= 3 });

const api = {
  get_version: vi.fn(async () => "1.2.552"),
  get_app_patch_notes: vi.fn(async () => ({ versions: [] })),
  get_auto_update_status: vi.fn(async () => (polls.length > 1 ? polls.shift() : polls[0])),
  get_app_update_status: vi.fn(async () => ({
    local_version: "1.2.552", remote_version: "1.2.553", update_available: true, installed: true,
    channel: "installed", install_location: null, install_scope: null, installer_url: null,
    installer_sha256: null, release_notes: null, download_url: "https://uefnducky.org/download",
    feed_status: "update_available", error: null, update_pack: true,
  })),
  check_auto_update_now: vi.fn(async () => polls[0]),
  apply_auto_update_now: vi.fn(),
  open_external_url: vi.fn(async () => ({ ok: true })),
};
vi.mock("../../hooks/usePanelApi", () => ({ getApi: () => api }));
vi.mock("../../components/ErrorBoundary", () => ({ UEFN_DUCKY_DOWNLOAD_PAGE: "https://uefnducky.org/download" }));
vi.mock("../../update/appUpdate", () => ({
  getAppUpdateState: () => ({ active: false, stage: "idle" }),
  subscribeAppUpdate: () => () => {},
  startAppUpdate: vi.fn(),
}));

const { AppSection } = await import("./AppSection");

const offer = () => screen.queryByRole("button", { name: "Get the new version" });

describe("Settings → General → App Info: updating keeps failing", () => {
  afterEach(() => {
    cleanup();
    vi.clearAllMocks();
  });

  it("offers the download page after three failed tries and says chats and settings stay", async () => {
    // Dec 22 2026: a PC that couldn't update only saw "1.2.549 isn't ready."
    polls = [failedTry(1), failedTry(2), failedTry(3)];
    render(<AppSection />);
    await waitFor(() => expect(api.get_auto_update_status).toHaveBeenCalled());
    expect(offer()).toBeNull();
    await waitFor(() => expect(offer()).toBeTruthy(), { timeout: 8_000 });
    expect(screen.getByText(/Ducky couldn't update itself\. Get the new version/)).toBeTruthy();
    expect(screen.getByText(/your chats and\s+settings stay/)).toBeTruthy();
    fireEvent.click(offer()!);
    expect(api.open_external_url).toHaveBeenCalledWith("https://uefnducky.org/download");
  }, 15_000);

  it("offers it at once for a version marked bad", async () => {
    polls = [{ phase: "idle", version: "1.2.553", error: "", failures: 0, offer_setup: true }];
    render(<AppSection />);
    await waitFor(() => expect(offer()).toBeTruthy());
  });

  it("takes the offer away after one try that works", async () => {
    polls = [failedTry(3), { phase: "ready", version: "1.2.553", error: "", failures: 0, offer_setup: false }];
    render(<AppSection />);
    await waitFor(() => expect(offer()).toBeTruthy());
    await waitFor(() => expect(offer()).toBeNull(), { timeout: 5_000 });
    expect(screen.getByRole("button", { name: "Update now to v1.2.553" })).toBeTruthy();
  }, 10_000);
});

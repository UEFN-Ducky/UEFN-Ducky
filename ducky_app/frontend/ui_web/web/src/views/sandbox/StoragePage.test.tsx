// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { StoragePage, recoveryStatus, type StorageApi } from "./StoragePage";
import type { VolumeInfo } from "./VolumesPage";

const NOW = 1_797_000_000;

const vol = (over: Partial<VolumeInfo>): VolumeInfo => ({
  id: "v1",
  name: "shop-db",
  identity: "vol-1@1",
  owner: { project: "Shop", chat_exists: false },
  mounts: [],
  retained: true,
  size_mb: 100,
  latest_backup: { id: "b1", created: NOW - 60, size_mb: 90, verified: true },
  ...over,
});

function fakeApi(volumes: VolumeInfo[]): StorageApi & Record<string, ReturnType<typeof vi.fn>> {
  return {
    inventory: vi.fn(async () => ({ ok: true as const, generation: 1, online: true, at: NOW, volumes, binds: [] })),
    backup: vi.fn(),
    restore_copy: vi.fn(),
    job: vi.fn(),
    cancel: vi.fn(),
    cutover: vi.fn(),
    remove: vi.fn(),
    cache: vi.fn(async () => ({ ok: true as const, generation: 1, items: [{ id: "layers", label: "Image layers", size_mb: 2048 }] })),
    clear_cache: vi.fn(async () => ({ ok: true as const, generation: 2, freed_mb: 2048 })),
  };
}

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

it("before migrating, links each kept volume with its recovery status", async () => {
  const api = fakeApi([
    vol({}),
    vol({ id: "v2", name: "logs", latest_backup: null }),
    vol({ id: "v3", name: "live", retained: false }),
  ]);
  render(<StoragePage api={api} pollMs={0} now={() => NOW} />);
  const sec = within(screen.getByRole("region", { name: "Before you migrate" }));
  expect(await sec.findByText(/2 kept volumes, 1 without a verified backup/)).toBeTruthy();
  expect(sec.getByRole("link", { name: "shop-db" }).getAttribute("href")).toBe("#volume-v1");
  expect(sec.getByText("No backup")).toBeTruthy();
  expect(sec.queryByText("live")).toBeNull();
});

it("bulk cleanup clears only cache ids and says volumes were not touched", async () => {
  const api = fakeApi([vol({})]);
  render(<StoragePage api={api} pollMs={0} now={() => NOW} />);
  fireEvent.click(await screen.findByRole("button", { name: "Clear cache (2.0 GB)" }));
  await waitFor(() => expect(api.clear_cache).toHaveBeenCalledWith(["layers"]));
  expect(await screen.findByText(/Volumes and kept data were not touched/)).toBeTruthy();
  expect(api.remove).not.toHaveBeenCalled();
});

it("recoveryStatus: safe only with a verified backup", () => {
  expect(recoveryStatus(vol({}))).toBe("safe");
  expect(recoveryStatus(vol({ latest_backup: { id: "b", created: 1, size_mb: 1, verified: false } }))).toBe("unverified");
  expect(recoveryStatus(vol({ latest_backup: null }))).toBe("no_backup");
});

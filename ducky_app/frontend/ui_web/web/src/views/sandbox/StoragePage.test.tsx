// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import {
  StoragePage,
  reclaimable,
  recoveryStatus,
  type CleanupItem,
  type CleanupPreview,
  type CleanupResult,
  type StorageApi,
  type StorageUsage,
} from "./StoragePage";
import type { VolumeInfo } from "./VolumesPage";

const NOW = 1_797_000_000;
const DAY = 86400;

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

const usage = (over: Partial<StorageUsage> = {}): StorageUsage => ({
  host_free_mb: 50 * 1024,
  host_total_mb: 500 * 1024,
  vm_allocated_mb: 20 * 1024,
  active_data_mb: 1024,
  image_layers_mb: 3072,
  shared_layers_mb: 512,
  cache_mb: 2048,
  backups_mb: 256,
  ...over,
});

const item = (over: Partial<CleanupItem>): CleanupItem => ({
  id: "cache",
  kind: "cache",
  label: "Package downloads",
  project: "Shop",
  size_mb: 2048,
  unique_mb: 2048,
  last_used: NOW - 10 * DAY,
  ...over,
});

const preview = (items: CleanupItem[], over: Partial<CleanupPreview> = {}): CleanupPreview => ({
  preview_id: "p1",
  items,
  measured_at: NOW,
  stale: false,
  ...over,
});

function fakeApi(p: CleanupPreview, volumes: VolumeInfo[] = []): StorageApi & Record<string, ReturnType<typeof vi.fn>> {
  return {
    inventory: vi.fn(async () => ({ ok: true as const, generation: 1, online: true, at: NOW, volumes, binds: [] })),
    backup: vi.fn(),
    restore_copy: vi.fn(),
    job: vi.fn(),
    cancel: vi.fn(),
    cutover: vi.fn(),
    remove: vi.fn(),
    storage_usage: vi.fn(async () => ({ ok: true as const, generation: 1, usage: usage() })),
    storage_preview: vi.fn(async () => ({ ok: true as const, generation: 1, preview: p })),
    storage_apply: vi.fn(),
  };
}

const show = (api: StorageApi) => render(<StoragePage api={api} pollMs={0} now={() => NOW} />);
const cleanupRegion = async () => within(await screen.findByRole("region", { name: "Cleanup" }));

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

it("shows host free space, VM disk and each store part, explaining shared layers", async () => {
  show(fakeApi(preview([])));
  const u = within(screen.getByRole("region", { name: "Disk usage" }));
  expect(await u.findByText("50 GB")).toBeTruthy();
  expect(screen.getByRole("region", { name: "Disk usage" }).textContent).toContain("Linux VM disk 20 GB taken on this PC · Free on this PC 50 GB of 500 GB");
  expect(u.getByText(/512 MB of image layers are shared between images and counted once/)).toBeTruthy();
  expect(u.getByText(/not added to it/)).toBeTruthy();
});

it("a figure the backend never measured shows —, and a preview not measured yet says so", async () => {
  const api = fakeApi(preview([item({ size_mb: 0, unique_mb: 0, last_used: 0 })], { measured_at: null, stale: true }));
  // As `storage_usage_answer` sends it: unmeasured figures are 0 and named in `unknown`.
  vi.mocked(api.storage_usage).mockResolvedValue({ ok: true, generation: 1, usage: usage({ host_total_mb: 0, cache_mb: 0 }), unknown: ["host_total_mb", "cache_mb"] });
  show(api);
  const u = within(screen.getByRole("region", { name: "Disk usage" }));
  expect(await u.findByText("50 GB")).toBeTruthy(); // free, with no "of 0 MB"
  expect(u.getByText("Cache").nextElementSibling?.textContent).toBe("—");
  const c = await cleanupRegion();
  expect(await c.findByText(/Sizes are not measured yet/)).toBeTruthy();
  expect(c.queryByText(/days ago/)).toBeNull();
  expect(c.getByText(/size not measured/)).toBeTruthy();
  expect(screen.queryByText(/of 0 MB|frees 0 MB/)).toBeNull();
});

it("overlapping layers: the total counts only what each image frees on its own", async () => {
  const a = item({ id: "img-a", kind: "image", label: "node:20", size_mb: 1000, unique_mb: 300 });
  const b = item({ id: "img-b", kind: "image", label: "node:22", size_mb: 1000, unique_mb: 400 });
  expect(reclaimable([a, b])).toBe(700);
  show(fakeApi(preview([a, b])));
  const c = await cleanupRegion();
  expect(await c.findByText(/frees 300 MB of 1000 MB \(rest shared\)/)).toBeTruthy();
  fireEvent.click(c.getByLabelText(/node:20/));
  fireEvent.click(c.getByLabelText(/node:22/));
  expect(c.getByText("Remove 2 items, about 700 MB")).toBeTruthy();
});

it("zero reclaimable space: says so and offers no cleanup", async () => {
  show(fakeApi(preview([item({ protected: "Shop is running" })])));
  const c = await cleanupRegion();
  expect(await c.findByText("Nothing to clean up.")).toBeTruthy();
  expect(c.queryByRole("button", { name: "Clean up" })).toBeNull();
});

it("a running project's items are kept with the reason and can't be picked", async () => {
  show(fakeApi(preview([item({}), item({ id: "img", kind: "image", label: "shop-web", protected: "Shop is running" })])));
  const c = await cleanupRegion();
  expect(await c.findByText("Shop is running")).toBeTruthy();
  expect(c.queryByLabelText(/shop-web/)).toBeNull();
  expect(c.getByLabelText(/Package downloads/)).toBeTruthy();
});

it("groups items by project with size and age", async () => {
  show(fakeApi(preview([item({}), item({ id: "log", kind: "log", label: "old logs", project: undefined, last_used: NOW - 40 * DAY, unique_mb: 5, size_mb: 5 })])));
  const c = await cleanupRegion();
  expect(await c.findByRole("heading", { name: "Shop" })).toBeTruthy();
  expect(c.getByRole("heading", { name: "No project" })).toBeTruthy();
  expect(c.getByText(/frees 5 MB · used 40 days ago/)).toBeTruthy();
});

it("stale estimates: apply waits for a fresh measurement", async () => {
  const api = fakeApi(preview([item({})], { stale: true, measured_at: NOW - 2 * DAY }));
  show(api);
  const c = await cleanupRegion();
  expect(await c.findByText(/Sizes measured 2 days ago may be out of date/)).toBeTruthy();
  fireEvent.click(c.getByLabelText(/Package downloads/));
  expect((c.getByLabelText("Confirm cleanup") as HTMLInputElement).disabled).toBe(true);
  expect((c.getByRole("button", { name: "Clean up" }) as HTMLButtonElement).disabled).toBe(true);
  vi.mocked(api.storage_preview).mockResolvedValueOnce({ ok: true, generation: 2, preview: preview([item({})]) });
  fireEvent.click(c.getByRole("button", { name: "Measure again" }));
  await waitFor(() => expect(c.queryByText(/may be out of date/)).toBeNull());
});

it("needs a fresh confirmation; changing the selection clears it", async () => {
  const api = fakeApi(preview([item({}), item({ id: "bc", kind: "build_cache", label: "Build cache", unique_mb: 10, size_mb: 10 })]));
  show(api);
  const c = await cleanupRegion();
  fireEvent.click(await c.findByLabelText(/Package downloads/));
  const btn = c.getByRole("button", { name: "Clean up" }) as HTMLButtonElement;
  expect(btn.disabled).toBe(true);
  fireEvent.click(c.getByLabelText("Confirm cleanup"));
  expect(btn.disabled).toBe(false);
  fireEvent.click(c.getByLabelText(/Build cache Build cache/));
  expect(btn.disabled).toBe(true);
  expect(api.storage_apply).not.toHaveBeenCalled();
});

it("partial cleanup: shows each outcome, measured deltas and a refreshed preview for changed items", async () => {
  const items = [
    item({}),
    item({ id: "img", kind: "image", label: "old-img", unique_mb: 300, size_mb: 300 }),
    item({ id: "ctr", kind: "stopped_container", label: "old-ctr", unique_mb: 50, size_mb: 50 }),
  ];
  const api = fakeApi(preview(items));
  const result: CleanupResult = {
    outcomes: [
      { id: "cache", state: "removed", freed_mb: 2048 },
      { id: "img", state: "failed", freed_mb: 0, error: "in use" },
      { id: "ctr", state: "changed", freed_mb: 0 },
    ],
    store_delta_mb: -2048,
    host_free_delta_mb: 0,
  };
  vi.mocked(api.storage_apply).mockResolvedValue({ ok: true, generation: 2, result });
  show(api);
  const c = await cleanupRegion();
  for (const l of [/Package downloads/, /old-img/, /old-ctr/]) fireEvent.click(await c.findByLabelText(l));
  fireEvent.click(c.getByLabelText("Confirm cleanup"));
  fireEvent.click(c.getByRole("button", { name: "Clean up" }));
  await waitFor(() => expect(api.storage_apply).toHaveBeenCalledWith("p1", ["cache", "img", "ctr"]));
  const r = within(await c.findByRole("status"));
  expect(r.getByText("Package downloads: removed, 2 GB freed")).toBeTruthy();
  expect(r.getByText("old-img: failed: in use")).toBeTruthy();
  expect(r.getByText("old-ctr: changed since the preview, skipped")).toBeTruthy();
  // Different host and guest deltas: the store shrank, the PC's free space did not change.
  expect(r.getByText("Sandbox store: −2 GB · This PC: +0 MB free")).toBeTruthy();
  expect(r.getByText(/VM disk keeps its size on this PC/)).toBeTruthy();
  fireEvent.click(r.getByRole("button", { name: "Refresh the preview" }));
  await waitFor(() => expect(api.storage_preview).toHaveBeenCalledTimes(2));
});

it("matching host and store deltas need no VM note", async () => {
  const api = fakeApi(preview([item({})]));
  vi.mocked(api.storage_apply).mockResolvedValue({
    ok: true,
    generation: 2,
    result: { outcomes: [{ id: "cache", state: "removed", freed_mb: 2048 }], store_delta_mb: -2048, host_free_delta_mb: 2048 },
  });
  show(api);
  const c = await cleanupRegion();
  fireEvent.click(await c.findByLabelText(/Package downloads/));
  fireEvent.click(c.getByLabelText("Confirm cleanup"));
  fireEvent.click(c.getByRole("button", { name: "Clean up" }));
  expect(await c.findByText("Sandbox store: −2 GB · This PC: +2 GB free")).toBeTruthy();
  expect(c.queryByText(/VM disk keeps its size/)).toBeNull();
  expect(c.queryByRole("button", { name: "Refresh the preview" })).toBeNull();
});

it("before migrating, links each kept volume with its recovery status", async () => {
  show(fakeApi(preview([]), [vol({}), vol({ id: "v2", name: "logs", latest_backup: null }), vol({ id: "v3", name: "live", retained: false })]));
  const sec = within(screen.getByRole("region", { name: "Before you migrate" }));
  expect(await sec.findByText(/2 kept volumes, 1 without a verified backup/)).toBeTruthy();
  expect(sec.getByRole("link", { name: "shop-db" }).getAttribute("href")).toBe("#volume-v1");
  expect(sec.getByText("No backup")).toBeTruthy();
  expect(sec.queryByText("live")).toBeNull();
});

it("recoveryStatus: safe only with a verified backup", () => {
  expect(recoveryStatus(vol({}))).toBe("safe");
  expect(recoveryStatus(vol({ latest_backup: { id: "b", created: 1, size_mb: 1, verified: false } }))).toBe("unverified");
  expect(recoveryStatus(vol({ latest_backup: null }))).toBe("no_backup");
});

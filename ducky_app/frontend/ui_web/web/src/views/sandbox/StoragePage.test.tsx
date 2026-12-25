// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import {
  MEASURE_POLL_MS,
  StoragePage,
  reclaimable,
  recoveryStatus,
  type CleanupItem,
  type CleanupPreview,
  type CleanupResult,
  type StorageApi,
  type StorageUsage,
  type VmDiskState,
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

it("says what the installed languages take, once that is measured", async () => {
  const api = fakeApi(preview([]));
  vi.mocked(api.storage_usage).mockResolvedValue({ ok: true, generation: 1, usage: usage({ runtimes_mb: 700 }) });
  show(api);
  expect(await screen.findByText("Installed languages take 700 MB on this PC, outside the VM disk.")).toBeTruthy();
  cleanup();
  show(fakeApi(preview([])));
  await within(screen.getByRole("region", { name: "Disk usage" })).findByText("50 GB");
  expect(screen.queryByText(/Installed languages/)).toBeNull();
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

it("asks again until the engine has measured, not while something is ticked or the window is hidden", async () => {
  vi.useFakeTimers();
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  try {
    const api = fakeApi(preview([item({})]));
    // As `stale(storage_usage_answer(..))` sends it while a measurement runs.
    const running = { ok: true as const, generation: 1, live: false, measured_at: null, stale: true, measuring: true };
    vi.mocked(api.storage_usage).mockResolvedValue({ ...running, usage: usage({ cache_mb: 0, backups_mb: 0 }), unknown: ["cache_mb", "backups_mb"] });
    show(api);
    const wait = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
    await wait(0);
    const cache = () => within(screen.getByRole("region", { name: "Disk usage" })).getByText("Cache").nextElementSibling?.textContent;
    expect(cache()).toBe("—");
    // Nobody has looked at the backups yet: that is no "0 MB".
    expect(within(screen.getByRole("region", { name: "Disk usage" })).getByText("Backups").nextElementSibling?.textContent).toBe("—");

    const box = screen.getByLabelText(/Package downloads/) as HTMLInputElement;
    fireEvent.click(box);
    await wait(MEASURE_POLL_MS * 2);
    expect(api.storage_usage).toHaveBeenCalledTimes(1);
    expect(box.checked).toBe(true);
    fireEvent.click(box);

    hidden.mockReturnValue(true);
    document.dispatchEvent(new Event("visibilitychange"));
    await wait(MEASURE_POLL_MS * 2);
    expect(api.storage_usage).toHaveBeenCalledTimes(1);

    vi.mocked(api.storage_usage).mockResolvedValue({ ok: true, generation: 1, usage: usage() });
    hidden.mockReturnValue(false);
    document.dispatchEvent(new Event("visibilitychange"));
    await wait(0);
    expect(cache()).toBe("2 GB");
    await wait(MEASURE_POLL_MS * 3);
    expect(api.storage_usage).toHaveBeenCalledTimes(2);
  } finally {
    hidden.mockRestore();
    vi.useRealTimers();
  }
});

it("old figures are asked for again while a newer measurement runs, unknown ones without one are not", async () => {
  vi.useFakeTimers();
  const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(false);
  try {
    const wait = (ms: number) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
    // Every figure is there, only older: the page still waits for the new ones.
    const old = fakeApi(preview([]));
    vi.mocked(old.storage_usage).mockResolvedValueOnce({ ok: true, generation: 1, usage: usage(), unknown: [], measuring: true });
    show(old);
    await wait(0);
    await wait(MEASURE_POLL_MS);
    expect(old.storage_usage).toHaveBeenCalledTimes(2);
    await wait(MEASURE_POLL_MS * 2);
    expect(old.storage_usage).toHaveBeenCalledTimes(2);
    cleanup();
    // `last_preview` before the first measurement; it is asked for again too.
    const first = fakeApi(preview([]));
    vi.mocked(first.storage_preview).mockResolvedValueOnce({ ok: true, generation: 1, preview: preview([], { preview_id: "", measured_at: null, stale: true }), measuring: true });
    show(first);
    await wait(0);
    await wait(MEASURE_POLL_MS);
    expect(first.storage_preview).toHaveBeenCalledTimes(2);
    cleanup();
    // The VM is asleep: no measurement runs, so there is nothing to wait for.
    const asleep = fakeApi(preview([]));
    vi.mocked(asleep.storage_usage).mockResolvedValue({ ok: true, generation: 1, usage: usage({ cache_mb: 0 }), unknown: ["cache_mb"] });
    show(asleep);
    await wait(0);
    await wait(MEASURE_POLL_MS * 3);
    expect(asleep.storage_usage).toHaveBeenCalledTimes(1);
  } finally {
    hidden.mockRestore();
    vi.useRealTimers();
  }
});

it("a failed read is said once with Retry, and nothing is claimed about what wasn't read", async () => {
  const api = fakeApi(preview([]));
  const down = { ok: false as const, code: "disconnected" as const, error: "Ducky did not answer." };
  for (const call of ["storage_usage", "storage_preview", "inventory"] as const) vi.mocked(api[call]).mockResolvedValueOnce(down as never);
  show(api);
  const sizes = within(screen.getByRole("region", { name: "Disk usage" }));
  expect(await sizes.findByText("The sizes could not be read.")).toBeTruthy();
  await waitFor(() => expect(screen.getByText(/The volumes could not be read\./)).toBeTruthy());
  expect(screen.getAllByText(/Ducky did not answer\./)).toHaveLength(1);
  expect(screen.queryByText("No kept data left behind.")).toBeNull();
  expect(sizes.queryByText("Loading…")).toBeNull();
  fireEvent.click(within(screen.getByRole("alert")).getByRole("button", { name: "Retry" }));
  expect(await sizes.findByText("50 GB")).toBeTruthy();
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

it("a kept image and what holds it are named as the person knows them", async () => {
  const mark = "ducky-image-1a2b3c4d-2c9f514c7ec806026b06b800a09c40b9";
  show(fakeApi(preview([item({ id: "img", kind: "image", label: mark, protected: "in use by ducky-1a2b3c4d-shop-web-1" })])));
  const c = await cleanupRegion();
  expect(await c.findByText("in use by shop-web-1")).toBeTruthy();
  expect(c.getByText("built image (2c9f514c7ec8)").title).toBe(mark);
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

const GB = 1024;

/** As `vm_disk.rs`'s `read_answer` sends it. */
const vmDisk = (over: Partial<VmDiskState> = {}, disk: Partial<VmDiskState["disk"]> = {}): VmDiskState => ({
  disk: { size_mb: 60 * GB, used_mb: 12 * GB, file_mb: 34 * GB, slack_mb: 22 * GB, measured_at: NOW, live: true, ...disk },
  containers: ["shop-db", "shop-web"],
  shrink_stops: true,
  setting_gb: 60,
  min_gb: 13,
  max_gb: 2048,
  job: null,
  ...over,
});

function diskApi(state: VmDiskState) {
  const vm_disk = {
    read: vi.fn(async () => ({ ok: true as const, ...state })),
    resize: vi.fn(async () => ({ ok: true as const, started: true })),
    shrink: vi.fn(async () => ({ ok: true as const, started: true })),
  };
  return { api: { ...fakeApi(preview([])), vm_disk } as StorageApi, vm_disk };
}

const diskCard = async () => within(await screen.findByRole("region", { name: "Linux VM disk" }));
const off = (el: HTMLElement) => (el as HTMLButtonElement).disabled;

it("the VM disk shows used, size and file, and the file is what the PC gave", async () => {
  show(diskApi(vmDisk()).api);
  const d = await diskCard();
  expect(d.getByText("12 of 60 GB used · file 34 GB")).toBeTruthy();
  // The usage answer's 20 GB is not the file's size: the disk's own reading wins.
  await waitFor(() => expect(screen.getByRole("region", { name: "Disk usage" }).textContent).toContain("Linux VM disk 34 GB taken on this PC"));
});

it("no VM disk to change: no card and no error", async () => {
  const { api, vm_disk } = diskApi(vmDisk());
  vm_disk.read.mockResolvedValue({ ok: false, code: "unsupported", error: "later" } as never);
  show(api);
  await waitFor(() => expect(vm_disk.read).toHaveBeenCalled());
  expect(screen.queryByRole("region", { name: "Linux VM disk" })).toBeNull();
  expect(screen.queryByRole("alert")).toBeNull();
});

it("a size under use is marked and can't be sent", async () => {
  const { api, vm_disk } = diskApi(vmDisk());
  show(api);
  const d = await diskCard();
  fireEvent.click(d.getByRole("button", { name: "Change size…" }));
  const size = d.getByLabelText("Size in GB");
  fireEvent.change(size, { target: { value: "10" } });
  expect(size.getAttribute("aria-invalid")).toBe("true");
  expect(d.getByText("12 GB are used: choose 13 GB or more.")).toBeTruthy();
  expect(off(d.getByRole("button", { name: "Change to 10 GB" }))).toBe(true);
  fireEvent.change(size, { target: { value: "100" } });
  expect(size.getAttribute("aria-invalid")).toBe("false");
  expect(d.getByText(/with it shop-db, shop-web\. Ducky starts them again/)).toBeTruthy();
  fireEvent.click(d.getByRole("button", { name: "Change to 100 GB" }));
  await waitFor(() => expect(vm_disk.resize).toHaveBeenCalledWith(100));
});

it("the slack button shows its number and names what stops before anything happens", async () => {
  const { api, vm_disk } = diskApi(vmDisk());
  show(api);
  const d = await diskCard();
  fireEvent.click(d.getByRole("button", { name: "Give 22 GB back" }));
  expect(vm_disk.shrink).not.toHaveBeenCalled();
  expect(d.getByText(/shop-db, shop-web/)).toBeTruthy();
  fireEvent.click(d.getByRole("button", { name: "Stop and give back" }));
  await waitFor(() => expect(vm_disk.shrink).toHaveBeenCalledTimes(1));
});

it("under 1 GB or unknown there is nothing to give back", async () => {
  for (const slack_mb of [1023, null]) {
    show(diskApi(vmDisk({}, { slack_mb })).api);
    const d = await diskCard();
    expect(off(d.getByRole("button", { name: "Give space back" }))).toBe(true);
    cleanup();
  }
});

it("where nothing stops, giving back needs no question", async () => {
  const { api, vm_disk } = diskApi(vmDisk({ shrink_stops: false }));
  show(api);
  const d = await diskCard();
  fireEvent.click(d.getByRole("button", { name: "Give 22 GB back" }));
  await waitFor(() => expect(vm_disk.shrink).toHaveBeenCalledTimes(1));
});

it("a refusal shows why and what to do", async () => {
  const { api, vm_disk } = diskApi(vmDisk({ shrink_stops: false }));
  vm_disk.shrink.mockResolvedValue({ ok: false, code: "no_room", error: "This needs 25.0 GB free.", fix: "Free some space." } as never);
  show(api);
  const d = await diskCard();
  fireEvent.click(d.getByRole("button", { name: "Give 22 GB back" }));
  expect((await d.findByRole("alert")).textContent).toBe("This needs 25.0 GB free. Free some space.");
});

it("a running change shows its step, is followed to its end and then measured again", async () => {
  vi.useFakeTimers();
  try {
    const job = { what: "shrink" as const, step: "Writing a fresh disk", running: true, error: null, note: null };
    const { api, vm_disk } = diskApi(vmDisk({ job }));
    show(api);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    const d = within(screen.getByRole("region", { name: "Linux VM disk" }));
    expect(d.getByRole("status").textContent).toBe("Writing a fresh disk…");
    expect(d.queryByRole("button")).toBeNull();
    const done = vmDisk({ job: { ...job, running: false, note: "21.0 GB came back." } }, { file_mb: 13 * GB, slack_mb: GB });
    vm_disk.read.mockResolvedValue({ ok: true, ...done });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(d.getByRole("status").textContent).toBe("21.0 GB came back.");
    expect(api.storage_usage).toHaveBeenCalledTimes(2);
    const reads = vm_disk.read.mock.calls.length;
    await act(async () => {
      await vi.advanceTimersByTimeAsync(10_000);
    });
    expect(vm_disk.read).toHaveBeenCalledTimes(reads);
  } finally {
    vi.useRealTimers();
  }
});

it("a sleeping VM says when its disk was measured", async () => {
  show(diskApi(vmDisk({ containers: [] }, { live: false, measured_at: NOW - 2 * DAY })).api);
  const d = await diskCard();
  expect(d.getByText("The Linux VM is asleep; measured 2 days ago.")).toBeTruthy();
});

it("recoveryStatus: safe only with a verified backup", () => {
  expect(recoveryStatus(vol({}))).toBe("safe");
  expect(recoveryStatus(vol({ latest_backup: { id: "b", created: 1, size_mb: 1, verified: false } }))).toBe("unverified");
  expect(recoveryStatus(vol({ latest_backup: null }))).toBe("no_backup");
});

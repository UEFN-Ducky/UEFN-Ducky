// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { BackupRule, VolumeSchedule } from "./BackupSchedule";
import { VOLUMES_DRAWN, VolumesPage, deleteBlockers, mountName, sortVolumes, stopsFor, type VolumeInfo, type VolumeJob, type VolumesApi, type VolumesInventory } from "./VolumesPage";

const NOW = 1_797_000_000;

const vol = (over: Partial<VolumeInfo> = {}): VolumeInfo => ({
  id: "v-shop",
  name: "shop-db",
  identity: "vol-1@1796990000",
  owner: { person: "Sam", project: "Shop", conv_id: "chat-1", chat_exists: true },
  mounts: [],
  retained: false,
  size_mb: 512,
  latest_backup: { id: "b1", created: NOW - 7200, size_mb: 500, verified: true },
  references: [],
  ...over,
});

const inv = (over: Partial<VolumesInventory> = {}): VolumesInventory => ({
  online: true,
  at: NOW,
  volumes: [vol()],
  binds: [],
  ...over,
});

const job = (over: Partial<VolumeJob> = {}): VolumeJob => ({ id: "j1", action: "restore", state: "running", started: NOW, ...over });

function fakeApi(first: VolumesInventory): VolumesApi & Record<string, ReturnType<typeof vi.fn>> {
  return {
    inventory: vi.fn(async () => ({ ok: true as const, generation: 3, ...first })),
    backup: vi.fn(async () => ({ ok: true as const, generation: 3, job: job({ action: "backup" }) })),
    restore_copy: vi.fn(async () => ({ ok: true as const, generation: 3, job: job() })),
    job: vi.fn(async () => ({ ok: true as const, generation: 3, job: job({ state: "done", integrity: "pass", copy_id: "v-copy" }) })),
    cancel: vi.fn(async () => ({ ok: true as const, generation: 3 })),
    cutover: vi.fn(async () => ({ ok: true as const, generation: 4 })),
    remove: vi.fn(async () => ({ ok: true as const, generation: 4 })),
  };
}

const show = (api: VolumesApi) => render(<VolumesPage api={api} pollMs={0} now={() => NOW} />);
const card = (name: string) => screen.findByRole("article", { name: `Volume ${name}` });

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

it("lists owner, mounts, size, backup age and verification; bind files apart with their lifecycle", async () => {
  const api = fakeApi(
    inv({
      volumes: [vol({ mounts: [{ row_id: "r1", name: "web", writing: false }] })],
      binds: [{ id: "bn", host_label: "Shop/src", guest_path: "/app", row_name: "web", lifecycle: "yours" }],
    }),
  );
  show(api);
  const c = within(await card("shop-db"));
  expect(c.getByText("Sam · Shop")).toBeTruthy();
  expect(c.getByText("web")).toBeTruthy();
  expect(c.getByText("512 MB")).toBeTruthy();
  expect(c.getByText(/2 h ago · 500 MB · Verified/)).toBeTruthy();
  const binds = within(screen.getByRole("region", { name: "Bind-mounted files" }));
  expect(binds.getByText("Shop/src")).toBeTruthy();
  expect(binds.getByText(/Ducky never deletes them/)).toBeTruthy();
  expect(within(screen.getByRole("region", { name: "Data volumes" })).queryByText("Shop/src")).toBeNull();
});

it("draws many volumes in parts, and the rest on a click", async () => {
  const extra = 7;
  const volumes = Array.from({ length: VOLUMES_DRAWN + extra }, (_, i) => vol({ id: `v${i}`, name: `data-${String(i).padStart(3, "0")}`, identity: `vol-${i}@1` }));
  show(fakeApi(inv({ volumes })));
  await card("data-000");
  expect(screen.getAllByRole("article")).toHaveLength(VOLUMES_DRAWN);
  fireEvent.click(screen.getByRole("button", { name: `Show ${extra} more of ${extra}` }));
  expect(screen.getAllByRole("article")).toHaveLength(VOLUMES_DRAWN + extra);
  expect(screen.queryByRole("button", { name: /^Show \d+ more/ })).toBeNull();
});

it("names who mounts a volume plainly", () => {
  const v = vol({ owner: { project: "ducky-1a2b3c4d-shop", conv_id: "chat-1", chat_exists: true } });
  expect(mountName(v, "ducky-1a2b3c4d-shop-cache")).toBe("cache");
  expect(mountName(v, "ducky-1a2b3c4d-other")).toBe("other");
  expect(mountName(v, "redis-1")).toBe("redis-1");
});

it("says a volume isn't measured yet instead of 0 MB, and it can still be backed up", async () => {
  show(fakeApi(inv({ volumes: [vol({ size_mb: null, latest_backup: null })] })));
  const c = within(await card("shop-db"));
  expect(c.getByText("Size not measured yet")).toBeTruthy();
  expect(c.queryByText("0 MB")).toBeNull();
  expect(c.getByRole("button", { name: "Back up" })).toHaveProperty("disabled", false);
});

it("labels a volume the VM has without a record 'Owner unknown', with Back up and Delete as on any row", async () => {
  const api = fakeApi(
    inv({
      volumes: [
        vol({ id: "v-found", name: "ducky-vol-abc.shop.data", owner: { project: "shop", conv_id: "abc", chat_exists: true, known: false } }),
        vol(),
      ],
    }),
  );
  show(api);
  const found = within(await card("ducky-vol-abc.shop.data"));
  const label = found.getByText("Owner unknown");
  expect(label.getAttribute("title")).toBe("Found in the Linux VM without a record. You can export or delete it. Chat: abc");
  expect(found.queryByText("shop")).toBeNull();
  expect(found.queryByText(/chat removed/)).toBeNull();
  expect(found.getByRole("button", { name: "Back up" })).toHaveProperty("disabled", false);
  expect(found.getByText("Delete this volume")).toBeTruthy();
  expect(found.getByLabelText("Type ducky-vol-abc.shop.data to confirm")).toBeTruthy();
  // A row with its record is unchanged.
  const normal = within(await card("shop-db"));
  expect(normal.getByText("Sam · Shop")).toBeTruthy();
  expect(normal.queryByText("Owner unknown")).toBeNull();
});

it("keeps data whose chat is gone, listed under Kept data", async () => {
  const api = fakeApi(inv({ volumes: [vol({ retained: true, owner: { person: "Sam", project: "Shop", conv_id: "gone", chat_exists: false } })] }));
  show(api);
  const kept = within(await screen.findByRole("region", { name: "Kept data" }));
  expect(kept.getByText("shop-db")).toBeTruthy();
  expect(kept.getByText(/chat removed: data kept/)).toBeTruthy();
});

it("blocks backup and cutover while a row is writing, naming the writer", async () => {
  const api = fakeApi(inv({ volumes: [vol({ mounts: [{ row_id: "r1", name: "worker", writing: true }] })] }));
  show(api);
  const c = within(await card("shop-db"));
  expect((c.getByRole("button", { name: "Back up" }) as HTMLButtonElement).disabled).toBe(true);
  expect(c.getByText(/Writing now: worker/)).toBeTruthy();
  fireEvent.click(c.getByRole("button", { name: "Restore as copy" }));
  expect(await c.findByRole("button", { name: "Switch to the copy" })).toHaveProperty("disabled", true);
});

it("restores a verified backup as a copy into a new project, then switches only when asked", async () => {
  const api = fakeApi(inv({ volumes: [vol({ retained: true, owner: { person: "Sam", project: "Shop", chat_exists: false } })] }));
  show(api);
  const c = within(await card("shop-db"));
  fireEvent.change(c.getByLabelText("Restore into project"), { target: { value: "Shop 2" } });
  fireEvent.click(c.getByRole("button", { name: "Restore as copy" }));
  await c.findByText(/Copy restored and verified/);
  expect(api.restore_copy).toHaveBeenCalledWith("b1", "Shop 2", 3);
  expect(api.cutover).not.toHaveBeenCalled();
  fireEvent.click(c.getByRole("button", { name: "Switch to the copy" }));
  await waitFor(() => expect(api.cutover).toHaveBeenCalledWith("v-shop", "v-copy", 3));
});

it("a failed restore or failed integrity check offers no cutover and says the original is untouched", async () => {
  const api = fakeApi(inv());
  vi.mocked(api.job).mockResolvedValueOnce({ ok: true, generation: 3, job: job({ state: "failed", error: "disk full" }) });
  show(api);
  const c = within(await card("shop-db"));
  fireEvent.click(c.getByRole("button", { name: "Restore as copy" }));
  expect(await c.findByText(/Restore failed: disk full\. shop-db is untouched/)).toBeTruthy();
  expect(c.queryByRole("button", { name: "Switch to the copy" })).toBeNull();

  vi.mocked(api.job).mockResolvedValueOnce({ ok: true, generation: 3, job: job({ state: "done", integrity: "fail", copy_id: "v-bad" }) });
  fireEvent.click(c.getByRole("button", { name: "Restore as copy" }));
  expect(await c.findByText(/failed its integrity check/)).toBeTruthy();
  expect(c.queryByRole("button", { name: "Switch to the copy" })).toBeNull();
});

it("cancels a running restore", async () => {
  const api = fakeApi(inv());
  let release!: () => void;
  vi.mocked(api.job).mockImplementationOnce(
    () => new Promise((r) => (release = () => r({ ok: true, generation: 3, job: job({ state: "cancelled" }) }))),
  );
  show(api);
  const c = within(await card("shop-db"));
  fireEvent.click(c.getByRole("button", { name: "Restore as copy" }));
  fireEvent.click(await c.findByRole("button", { name: "Cancel" }));
  await waitFor(() => expect(api.cancel).toHaveBeenCalledWith("j1"));
  release();
  expect(await c.findByText(/Cancelled\. shop-db is untouched/)).toBeTruthy();
});

it("a job poll that fails lets go of the job, so the buttons work again", async () => {
  const api = fakeApi(inv());
  vi.mocked(api.job).mockRejectedValueOnce(new Error("connection reset"));
  show(api);
  const c = within(await card("shop-db"));
  fireEvent.click(c.getByRole("button", { name: "Restore as copy" }));
  expect(await c.findByText(/Could not check the job: connection reset/)).toBeTruthy();
  await waitFor(() => expect((c.getByRole("button", { name: "Restore as copy" }) as HTMLButtonElement).disabled).toBe(false));
});

it("offline inventory: shows the saved list, blocks backup, restore and delete", async () => {
  const api = fakeApi(inv({ online: false }));
  show(api);
  expect(await screen.findByText(/Engine offline: showing the saved inventory/)).toBeTruthy();
  const c = within(await card("shop-db"));
  for (const name of ["Back up", "Restore as copy", "Delete volume"]) {
    expect((c.getByRole("button", { name }) as HTMLButtonElement).disabled).toBe(true);
  }
  expect(c.getByText(/Can't delete: engine offline/)).toBeTruthy();
});

it("deletes only after typing the name, sending the exact identity", async () => {
  const api = fakeApi(inv());
  show(api);
  const c = within(await card("shop-db"));
  expect(c.getByText("vol-1@1796990000", { selector: "dd code" })).toBeTruthy();
  const del = c.getByRole("button", { name: "Delete volume" }) as HTMLButtonElement;
  expect(del.disabled).toBe(true);
  fireEvent.change(c.getByLabelText("Type shop-db to confirm"), { target: { value: "shop-db" } });
  expect(del.disabled).toBe(false);
  fireEvent.click(del);
  await waitFor(() => expect(api.remove).toHaveBeenCalledWith("v-shop", "vol-1@1796990000", 3));
});

it("a changed identity clears the typed confirmation", async () => {
  const api = fakeApi(inv());
  show(api);
  const c = within(await card("shop-db"));
  fireEvent.change(c.getByLabelText("Type shop-db to confirm"), { target: { value: "shop-db" } });
  vi.mocked(api.inventory).mockResolvedValueOnce({ ok: true, generation: 4, ...inv({ volumes: [vol({ identity: "vol-2@1797000000" })] }) });
  fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
  expect(await c.findByText(/This volume changed since you looked/)).toBeTruthy();
  expect((c.getByLabelText("Type shop-db to confirm") as HTMLInputElement).value).toBe("");
  expect((c.getByRole("button", { name: "Delete volume" }) as HTMLButtonElement).disabled).toBe(true);
  expect(api.remove).not.toHaveBeenCalled();
});

it("a newly attached volume appears and can't be deleted while mounted", async () => {
  const api = fakeApi(inv());
  show(api);
  await card("shop-db");
  vi.mocked(api.inventory).mockResolvedValueOnce({
    ok: true,
    generation: 4,
    ...inv({ volumes: [vol(), vol({ id: "v-new", name: "cache-db", identity: "vol-9@1", mounts: [{ row_id: "r2", name: "api", writing: true }] })] }),
  });
  fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
  const c = within(await card("cache-db"));
  expect(c.getByText(/Can't delete: mounted by api/)).toBeTruthy();
  expect((c.getByLabelText("Type cache-db to confirm") as HTMLInputElement).disabled).toBe(true);
});

it("deleteBlockers names each reason: mounted, offline, unverified, referenced", () => {
  expect(deleteBlockers(vol(), true)).toEqual([]);
  expect(
    deleteBlockers(
      vol({ mounts: [{ row_id: "r", name: "web", writing: false }], latest_backup: { id: "b", created: 1, size_mb: 1, verified: null }, references: ["shop stack"] }),
      false,
    ),
  ).toEqual(["mounted by web", "engine offline", "no verified backup", "referenced by shop stack"]);
  expect(deleteBlockers(vol({ latest_backup: null }), true)).toEqual(["no verified backup"]);
});

it("shows a refusal with its fix instead of an empty list", async () => {
  const api = fakeApi(inv());
  vi.mocked(api.inventory).mockResolvedValueOnce({ ok: false, code: "disconnected", error: "Ducky-Backend is not answering.", fix: "Restart Ducky." });
  show(api);
  expect((await screen.findByRole("alert")).textContent).toBe("Ducky-Backend is not answering. Restart Ducky. Retry");
  // Retry asks again, and the list comes.
  fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  await waitFor(() => expect(screen.queryByRole("alert")).toBeNull());
});

function attachApi(first: VolumesInventory) {
  return {
    ...fakeApi(first),
    attach: vi.fn(async () => ({ ok: true as const, generation: 4 })),
    detach: vi.fn(async () => ({ ok: true as const, generation: 5 })),
  };
}

it("attaches a volume to a target of its own chat, read-only unless asked, and shows where it is attached", async () => {
  const api = attachApi(inv());
  show(api);
  const c = within(await card("shop-db"));
  expect(c.getByText("Nowhere else")).toBeTruthy();
  const button = c.getByRole("button", { name: "Attach" }) as HTMLButtonElement;
  expect(button.disabled).toBe(true);
  fireEvent.change(c.getByLabelText("Attach to"), { target: { value: " report/api " } });
  fireEvent.change(c.getByLabelText("Attach mode"), { target: { value: "rw" } });
  fireEvent.change(c.getByLabelText("Attach path"), { target: { value: "/data" } });
  vi.mocked(api.inventory).mockResolvedValueOnce({ ok: true, generation: 4, ...inv({ volumes: [vol({ attached_to: [{ target: "report/api", mode: "rw", path: "/data" }] })] }) });
  fireEvent.click(button);
  await waitFor(() => expect(api.attach).toHaveBeenCalledWith("v-shop", "report/api", "rw", "chat-1", "/data"));
  expect(await c.findByText(/report\/api at/)).toBeTruthy();
  expect(c.getAllByText(/\(read-write\)/).length).toBeGreaterThan(0);
});

it("detaches from one target and keeps the data; an attached volume can't be deleted", async () => {
  const api = attachApi(inv({ volumes: [vol({ attached_to: [{ target: "container:tool", mode: "ro", path: "/mnt/Shop/shop-db" }] })] }));
  show(api);
  const c = within(await card("shop-db"));
  expect(c.getByText(/Can't delete: attached to container:tool: detach it first/)).toBeTruthy();
  fireEvent.click(c.getByRole("button", { name: "Detach from container:tool" }));
  await waitFor(() => expect(api.detach).toHaveBeenCalledWith("v-shop", "container:tool", "chat-1"));
  expect(await c.findByText(/Detached from container:tool\. shop-db and its data stay\./)).toBeTruthy();
});

it("shows the refusal when a second writer is attached, and offers no Attach on a Ducky without it", async () => {
  const api = attachApi(inv());
  api.attach.mockResolvedValueOnce({ ok: false, code: "conflict", error: "Shop/shop-db already has a writer (report/api); stop the writers first" } as never);
  show(api);
  const c = within(await card("shop-db"));
  fireEvent.change(c.getByLabelText("Attach to"), { target: { value: "tool" } });
  fireEvent.change(c.getByLabelText("Attach mode"), { target: { value: "rw" } });
  fireEvent.click(c.getByRole("button", { name: "Attach" }));
  expect((await c.findByRole("alert")).textContent).toMatch(/stop the writers first/);
  cleanup();
  show(fakeApi(inv()));
  expect(within(await card("shop-db")).queryByRole("button", { name: "Attach" })).toBeNull();
});

const day = (t: number) => new Date(t * 1000).toLocaleString();
const names = () => screen.getAllByRole("article").map((x) => x.getAttribute("aria-label")?.replace("Volume ", ""));
const enabled = (b: HTMLElement) => waitFor(() => expect((b as HTMLButtonElement).disabled).toBe(false));

/** An api whose restore settles in its own call, as the backend's does; each one keeps `b-kept`. */
function restoreApi(first: VolumesInventory) {
  return {
    ...fakeApi(first),
    restore: vi.fn(async () => ({ ok: true as const, generation: 3, job: job({ state: "done", integrity: "pass", kept_id: "b-kept" }) })),
  };
}

it("the restore confirm names the date, what stops and the kept data, and nothing runs before it", async () => {
  const api = restoreApi(
    inv({
      volumes: [
        vol({
          owner: { project: "shop", conv_id: "chat-1", chat_exists: true },
          mounts: [{ row_id: "r1", name: "ducky-1a2b3c4d-shop-db", writing: true }],
          attached_to: [{ target: "blog/report", mode: "ro", path: "/data" }],
          latest_backup: { id: "b1", created: NOW - 7200, size_mb: 500, verified: null },
        }),
      ],
    }),
  );
  show(api);
  const c = within(await card("shop-db"));
  fireEvent.click(c.getByRole("button", { name: "Restore" }));
  const ask = within(c.getByRole("alertdialog", { name: "Restore shop-db" }));
  const said = c.getByRole("alertdialog").textContent ?? "";
  expect(said).toContain(`Restores shop-db to ${day(NOW - 7200)}.`);
  expect(said).toContain("Stops db, blog/report for a moment.");
  expect(said).toContain("kept as a backup");
  expect(api.restore).not.toHaveBeenCalled();
  fireEvent.click(ask.getByRole("button", { name: "Restore it" }));
  await waitFor(() => expect(api.restore).toHaveBeenCalledWith("b1", 3));
  expect(await c.findByText(/Restored to/)).toBeTruthy();
});

it("Undo restores the kept backup with the generation after the restore", async () => {
  const api = restoreApi(inv());
  show(api);
  const c = within(await card("shop-db"));
  vi.mocked(api.inventory).mockResolvedValue({ ok: true, generation: 8, ...inv() });
  fireEvent.click(c.getByRole("button", { name: "Restore" }));
  expect(c.getByRole("alertdialog").textContent).toContain("Nothing uses it now.");
  fireEvent.click(c.getByRole("button", { name: "Restore it" }));
  const undo = await c.findByRole("button", { name: "Undo" });
  await enabled(undo);
  fireEvent.click(undo);
  await waitFor(() => expect(api.restore).toHaveBeenLastCalledWith("b-kept", 8));
  expect(await c.findByText(/Restored to what it was before/)).toBeTruthy();
});

it("a stale answer loads the list again and restores nothing; a failed restore says what became of the data", async () => {
  const api = restoreApi(inv());
  api.restore.mockResolvedValueOnce({ ok: false, code: "stale_generation", error: "The volumes changed since the page loaded; nothing was restored." } as never);
  show(api);
  const c = within(await card("shop-db"));
  expect(api.inventory).toHaveBeenCalledTimes(1);
  fireEvent.click(c.getByRole("button", { name: "Restore" }));
  fireEvent.click(c.getByRole("button", { name: "Restore it" }));
  expect((await c.findByRole("alert")).textContent).toMatch(/nothing was restored\. The list is up to date now/);
  expect(api.inventory).toHaveBeenCalledTimes(2);
  expect(c.queryByRole("button", { name: "Undo" })).toBeNull();

  api.restore.mockResolvedValueOnce({ ok: true, generation: 3, job: job({ state: "failed", error: "disk full; the data from before is back" }) } as never);
  await enabled(c.getByRole("button", { name: "Restore" }));
  fireEvent.click(c.getByRole("button", { name: "Restore" }));
  fireEvent.click(c.getByRole("button", { name: "Restore it" }));
  expect(await c.findByText(/Restore failed: disk full; the data from before is back/)).toBeTruthy();
  expect(c.queryByText(/untouched/)).toBeNull();
});

it("lists every backup with its own Restore, and a check that passed counts for Delete", async () => {
  const api = {
    ...restoreApi(inv({ volumes: [vol({ latest_backup: { id: "b2", created: NOW - 60, size_mb: 1, verified: null } })] })),
    backups: vi.fn(async (_id: string, cursor: string) => ({
      ok: true as const,
      generation: 3,
      items: cursor ? [{ id: "b1", row_id: "v-shop", created: NOW - 9000, size_mb: 2, verified: false }] : [{ id: "b2", row_id: "v-shop", created: NOW - 60, size_mb: 1, verified: true }],
      next_cursor: cursor ? null : "1",
    })),
  };
  show(api);
  const c = within(await card("shop-db"));
  expect(c.getByText(/Can't delete: no verified backup/)).toBeTruthy();
  fireEvent.click(c.getByRole("button", { name: "All backups" }));
  const good = await c.findByRole("button", { name: `Restore ${day(NOW - 60)}` });
  await enabled(good);
  expect((c.getByRole("button", { name: `Restore ${day(NOW - 9000)}` }) as HTMLButtonElement).disabled).toBe(true);
  expect(c.queryByText(/Can't delete/)).toBeNull();
  fireEvent.click(good);
  fireEvent.click(c.getByRole("button", { name: "Restore it" }));
  await waitFor(() => expect(api.restore).toHaveBeenCalledWith("b2", 3));
});

it("shows each volume's own schedule and marks the backups it made", async () => {
  const schedule: VolumeSchedule = {
    volume_id: "v-shop", volume: "shop-db", project: "Shop", chat_id: "chat-1", rule: { every: "week", keep: 3, stop: false },
    running: false, next: NOW + 3 * 86400, due_since: null, awake: true, last: null, failed: null,
  };
  const api = {
    ...fakeApi(inv({ volumes: [vol(), vol({ id: "v-other", name: "cache", identity: "other" })] })),
    backups: vi.fn(async () => ({
      ok: true as const,
      generation: 3,
      items: [{ id: "b2", row_id: "v-shop", created: NOW - 60, size_mb: 1, verified: true, scheduled: true }, { id: "b1", row_id: "v-shop", created: NOW - 9000, size_mb: 2, verified: true, scheduled: false }],
      next_cursor: null,
    })),
  };
  const clock = {
    all: vi.fn(async () => ({ ok: true as const, schedules: [schedule] })),
    get: vi.fn(async () => ({ ok: true as const, schedule })),
    set: vi.fn(async (_id: string, rule: BackupRule) => ({ ok: true as const, schedule: { ...schedule, rule } })),
    tryNow: vi.fn(async () => ({ ok: true as const, schedule })),
  };
  show({ ...api, schedule: clock as never });
  const c = within(await card("shop-db"));
  expect(await c.findByText("Backups by themselves: Every week")).toBeTruthy();
  expect(within(await card("cache")).getByText("Backups by themselves: Off")).toBeTruthy();
  fireEvent.click(c.getByLabelText("Every day"));
  expect(await c.findByText("Backups by themselves: Every day")).toBeTruthy();
  expect(clock.set).toHaveBeenCalledWith("v-shop", { every: "day", keep: 3, stop: false });
  fireEvent.click(c.getByRole("button", { name: "All backups" }));
  await waitFor(() => expect(c.getByRole("list", { name: "Backups of shop-db" }).textContent?.match(/by schedule/g)).toHaveLength(1));
});

it("offers no Restore, tools, schedule or New volume on a Ducky without them", async () => {
  show(fakeApi(inv()));
  const c = within(await card("shop-db"));
  expect(c.queryByText(/Backups by themselves/)).toBeNull();
  for (const name of ["Restore", "All backups", "More for shop-db"]) expect(c.queryByRole("button", { name })).toBeNull();
  expect(screen.queryByRole("button", { name: "New volume" })).toBeNull();
});

it("makes an empty volume from the dialog, and keeps what was typed when it is refused", async () => {
  const create = vi.fn(async () => ({ ok: true as const, generation: 4 }));
  const api = { ...fakeApi(inv({ volumes: [vol({ owner: { project: "shop", conv_id: "chat-1", chat_exists: true } })] })), create };
  create.mockResolvedValueOnce({ ok: false, code: "invalid", error: "shop/uploads is taken; pick another name" } as never);
  show(api);
  fireEvent.click(await screen.findByRole("button", { name: "New volume" }));
  const d = within(screen.getByRole("dialog", { name: "New volume" }));
  const make = d.getByRole("button", { name: "Create volume" }) as HTMLButtonElement;
  expect(make.disabled).toBe(true);
  expect((d.getByLabelText("Volume project") as HTMLInputElement).value).toBe("shop");
  fireEvent.change(d.getByLabelText("Volume name"), { target: { value: " uploads " } });
  fireEvent.change(d.getByLabelText("Volume note"), { target: { value: "photos" } });
  fireEvent.click(make);
  expect(await screen.findByText(/is taken; pick another name/)).toBeTruthy();
  expect((d.getByLabelText("Volume name") as HTMLInputElement).value).toBe(" uploads ");
  await enabled(make);
  fireEvent.click(make);
  expect(await screen.findByText(/uploads is ready, empty/)).toBeTruthy();
  expect(create).toHaveBeenLastCalledWith("uploads", "shop", "photos");
  expect(screen.queryByRole("dialog")).toBeNull();
  await waitFor(() => expect(api.inventory).toHaveBeenCalledTimes(2));
});

const three = () => [
  vol({ id: "v-b", name: "b-cache", identity: "b", size_mb: 100, last_used: NOW - 10, latest_backup: null }),
  vol({ id: "v-c", name: "c-old", identity: "c", size_mb: 2048, last_used: NOW - 9000 }),
  vol({ id: "v-a", name: "a-live", identity: "a", size_mb: null, mounts: [{ row_id: "r", name: "web", writing: true }] }),
];

it("sorts by name, size and last use, and filters by use", async () => {
  show(fakeApi(inv({ volumes: three() })));
  await card("a-live");
  expect(names()).toEqual(["a-live", "b-cache", "c-old"]);
  fireEvent.change(screen.getByLabelText("Sort by"), { target: { value: "size" } });
  expect(names()).toEqual(["c-old", "b-cache", "a-live"]);
  fireEvent.change(screen.getByLabelText("Sort by"), { target: { value: "age" } });
  expect(names()).toEqual(["c-old", "b-cache", "a-live"]);
  fireEvent.click(screen.getByRole("button", { name: "In use" }));
  expect(names()).toEqual(["a-live"]);
  fireEvent.click(screen.getByRole("button", { name: "Unused" }));
  expect(names()).toEqual(["c-old", "b-cache"]);
  const list = three();
  sortVolumes(list, "size");
  expect(list.map((v) => v.id)).toEqual(["v-b", "v-c", "v-a"]);
});

it("a used volume can't be ticked; the ticked ones go after one list of names, each with a fresh generation", async () => {
  const api = fakeApi(inv({ volumes: three() }));
  let gen = 3;
  vi.mocked(api.inventory).mockImplementation(async () => ({ ok: true, generation: gen, ...inv({ volumes: three() }) }));
  vi.mocked(api.remove).mockImplementation(async () => ({ ok: true, generation: ++gen }));
  show(api);
  await card("a-live");
  expect((screen.getByLabelText("Tick a-live") as HTMLInputElement).disabled).toBe(true);
  fireEvent.click(screen.getByLabelText("Tick b-cache"));
  fireEvent.click(screen.getByLabelText("Tick c-old"));
  const bar = within(screen.getByRole("group", { name: "Ticked volumes" }));
  fireEvent.click(bar.getByRole("button", { name: "Delete ticked" }));
  expect(bar.getByText(/2 volumes, frees 2\.1 GB: b-cache, c-old/)).toBeTruthy();
  expect(bar.getByText("No checked backup: b-cache.")).toBeTruthy();
  expect(api.remove).not.toHaveBeenCalled();
  fireEvent.click(bar.getByRole("button", { name: "Delete 2 volumes" }));
  expect(await screen.findByText("Deleted: b-cache, c-old.")).toBeTruthy();
  expect(vi.mocked(api.remove).mock.calls).toEqual([["v-b", "b", 3], ["v-c", "c", 4]]);
});

it("a volume that came into use while others were deleted is kept, and the answer says so", async () => {
  const api = fakeApi(inv({ volumes: three() }));
  show(api);
  await card("a-live");
  fireEvent.click(screen.getByLabelText("Tick b-cache"));
  fireEvent.click(screen.getByLabelText("Tick c-old"));
  fireEvent.click(screen.getByRole("button", { name: "Delete ticked" }));
  const [b, c, a] = three();
  vi.mocked(api.inventory).mockResolvedValue({ ok: true, generation: 4, ...inv({ volumes: [b, { ...c, references: ["shop"] }, a] }) });
  fireEvent.click(screen.getByRole("button", { name: "Delete 2 volumes" }));
  expect(await screen.findByText("Deleted: b-cache. c-old changed meanwhile. The rest were kept.")).toBeTruthy();
  expect(api.remove).toHaveBeenCalledTimes(1);
});

/** VolumeFiles' calls: every tool starts a job, and the first look at it finds it done. */
function toolsApi() {
  const start = (id: string) => vi.fn(async () => ({ ok: true as const, job: { id, state: "running" as const } }));
  return {
    facts: vi.fn(async () => ({ ok: true as const, volume_id: "v-shop", name: "shop-db", project: "shop", bytes: 1, busy: false, stops: [], users: [] })),
    look: vi.fn(),
    save: vi.fn(),
    remove: vi.fn(),
    download: vi.fn(),
    clone: start("t-clone"),
    empty: start("t-empty"),
    exportFile: start("t-export"),
    importFile: start("t-import"),
    backups: vi.fn(),
    job: vi.fn(async (id: string) => ({ ok: true as const, job: { id, state: "done" as const, result: { ok: true, name: "shop-test", path: "Downloads/shop-db.tar" } } })),
    cancel: vi.fn(),
  };
}

it("the menu calls the right method, each after saying what it stops", async () => {
  const files = toolsApi();
  show({ ...fakeApi(inv({ volumes: [vol({ mounts: [{ row_id: "r1", name: "web", writing: false }] })] })), files: files as never });
  const c = within(await card("shop-db"));
  const pick = async (name: string) => {
    const more = c.getByRole("button", { name: "More for shop-db" });
    if (more.getAttribute("aria-expanded") !== "true") fireEvent.click(more);
    await enabled(c.getByRole("menuitem", { name }));
    fireEvent.click(c.getByRole("menuitem", { name }));
    expect(c.getByRole("alertdialog").textContent).toContain("Stops web for that time.");
  };
  await pick("Export");
  expect(files.exportFile).not.toHaveBeenCalled();
  fireEvent.click(c.getByRole("button", { name: "Export it" }));
  expect(await c.findByText(/Saved to Downloads\/shop-db\.tar/)).toBeTruthy();
  expect(files.exportFile).toHaveBeenCalledWith("v-shop");
  expect(files.job).toHaveBeenCalledWith("t-export");
  await pick("Clone");
  fireEvent.change(c.getByLabelText("Name of the clone"), { target: { value: " shop-test " } });
  fireEvent.click(c.getByRole("button", { name: "Make the clone" }));
  expect(await c.findByText(/Cloned to shop-test/)).toBeTruthy();
  expect(files.clone).toHaveBeenCalledWith("v-shop", "shop-test");
  await pick("Empty");
  fireEvent.click(c.getByRole("button", { name: "Empty it" }));
  expect(await c.findByText(/Emptied\./)).toBeTruthy();
  expect(files.empty).toHaveBeenCalledWith("v-shop", "vol-1@1796990000", true);
  await pick("Import");
  fireEvent.click(c.getByRole("button", { name: "Pick a file" }));
  expect(await c.findByText(/Imported into/)).toBeTruthy();
  expect(files.importFile).toHaveBeenCalledWith("v-shop", "shop-db");
});

it("a tool that fails says why and lets the menu work again", async () => {
  const files = toolsApi();
  files.job.mockResolvedValueOnce({ ok: true, job: { id: "t-export", state: "failed", error: "the disk is full" } } as never);
  show({ ...fakeApi(inv()), files: files as never });
  const c = within(await card("shop-db"));
  fireEvent.click(c.getByRole("button", { name: "More for shop-db" }));
  fireEvent.click(c.getByRole("menuitem", { name: "Export" }));
  fireEvent.click(c.getByRole("button", { name: "Export it" }));
  expect((await c.findByRole("alert")).textContent).toBe("the disk is full");
  fireEvent.click(c.getByRole("button", { name: "More for shop-db" }));
  await enabled(c.getByRole("menuitem", { name: "Export" }));
});

it("a click on the name opens the volume's own page", async () => {
  const files = toolsApi();
  show({ ...fakeApi(inv()), files: files as never });
  const c = within(await card("shop-db"));
  const name = c.getByRole("button", { name: "shop-db" });
  expect(files.facts).not.toHaveBeenCalled();
  fireEvent.click(name);
  expect(name.getAttribute("aria-expanded")).toBe("true");
  expect(await c.findByRole("tab", { name: "Files" })).toBeTruthy();
  expect(files.facts).toHaveBeenCalledWith("v-shop");
  fireEvent.click(c.getByRole("button", { name: "All volumes" }));
  expect(c.queryByRole("tab", { name: "Files" })).toBeNull();
});

it("stopsFor gives plain names, once each", () => {
  const mount = (name: string) => ({ row_id: name, name, writing: true });
  expect(stopsFor(vol({ owner: { project: "shop", chat_exists: true }, mounts: [mount("ducky-1a2b3c4d-shop-db"), mount("web")], attached_to: [{ target: "web", mode: "ro", path: "/x" }] }))).toEqual(["db", "web"]);
  expect(stopsFor(vol())).toEqual([]);
});

it("deleteBlockers names an attach", () => {
  expect(deleteBlockers(vol({ attached_to: [{ target: "report/api", mode: "ro", path: "/x" }] }), true)).toEqual(["attached to report/api: detach it first"]);
});

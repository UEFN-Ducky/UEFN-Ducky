// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { VolumesPage, deleteBlockers, type VolumeInfo, type VolumeJob, type VolumesApi, type VolumesInventory } from "./VolumesPage";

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
  expect((await screen.findByRole("alert")).textContent).toBe("Ducky-Backend is not answering. Restart Ducky.");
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

it("deleteBlockers names an attach", () => {
  expect(deleteBlockers(vol({ attached_to: [{ target: "report/api", mode: "ro", path: "/x" }] }), true)).toEqual(["attached to report/api: detach it first"]);
});

// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import VolumeFiles, { doneText, stopsText, type VolumeAt, type VolumeFacts, type VolumeFilesApi, type VolumeToolJob, type VolumeToolResult } from "./VolumeFiles";

const DB = "ducky-vol-chat-1.shop.db-data";

const facts = (busy: boolean): VolumeFacts => ({
  volume_id: DB,
  name: "db-data",
  project: "shop",
  bytes: 1.2 * 1024 ** 3,
  busy,
  stops: busy ? ["shop/db"] : [],
  users: [
    { container: "ducky-1a-shop-db-1", service: "shop/db", image: "postgres:17", ports: ["55432 → 5432/tcp"], path: "/var/lib/postgresql", writes: true, running: busy },
  ],
});

const TREE: Record<string, VolumeAt> = {
  "/": { kind: "dir", path: "/", entries: [{ name: "PG_VERSION", kind: "file", size: 2 }], truncated: false },
  "/PG_VERSION": { kind: "text", path: "/PG_VERSION", text: "17", size: 2, truncated: false, seen: "abc" },
};

function fake(busy: boolean, result: VolumeToolResult = { ok: true }) {
  const running: VolumeToolJob = { id: "tab-volume-x", state: "running" };
  const started = () => vi.fn(async () => ({ ok: true as const, job: running }));
  return {
    facts: vi.fn(async () => ({ ok: true as const, ...facts(busy) })),
    look: vi.fn(async (_id: string, path: string) => ({ ok: true as const, ...facts(busy), at: TREE[path]! })),
    save: vi.fn(async () => ({ ok: true as const })),
    remove: vi.fn(async () => ({ ok: true as const })),
    download: started(),
    clone: started(),
    empty: started(),
    exportFile: started(),
    importFile: started(),
    backups: vi.fn(async () => ({ ok: true as const, items: [{ id: "b1", created: 1_797_000_000, size_mb: 212, verified: true }] })),
    job: vi.fn(async () => ({ ok: true as const, job: { ...running, state: "done" as const, result } })),
    cancel: vi.fn(async () => ({ ok: true as const })),
  } satisfies VolumeFilesApi;
}

const show = (api: VolumeFilesApi) => render(<VolumeFiles api={api} volumeId={DB} pollMs={0} />);
const button = (name: string | RegExp) => screen.findByRole("button", { name });
const press = async (name: string | RegExp) => fireEvent.click(await button(name));
const disabled = (el: HTMLElement) => (el as HTMLButtonElement).disabled;

afterEach(cleanup);

it("a busy volume is read only and says who uses it", async () => {
  const api = fake(true);
  show(api);
  expect(await screen.findByText(/1\.2 GB · used by shop\/db at \/var\/lib\/postgresql/)).toBeTruthy();
  expect(screen.getByText("postgres:17")).toBeTruthy();
  expect(screen.getByText("55432 → 5432/tcp")).toBeTruthy();
  fireEvent.click(screen.getByRole("tab", { name: "Files" }));
  await press("PG_VERSION");
  expect(await screen.findByText("17")).toBeTruthy();
  expect(screen.getByText(/Read only: shop\/db uses this volume/)).toBeTruthy();
  expect(disabled(await button("Edit"))).toBe(true);
  expect(disabled(await button("Delete"))).toBe(true);
  expect(disabled(await button("Download"))).toBe(false);
});

it("a free volume's text file is edited and deleted", async () => {
  const api = fake(false);
  show(api);
  fireEvent.click(await screen.findByRole("tab", { name: "Files" }));
  await press("PG_VERSION");
  await press("Edit");
  expect(disabled(await button("Save"))).toBe(true);
  fireEvent.change(screen.getByLabelText("Edit /PG_VERSION"), { target: { value: "18" } });
  await press("Save");
  await waitFor(() => expect(api.save).toHaveBeenCalledWith(DB, "/PG_VERSION", "18", "abc"));
  // The saved file is read again before it can be changed again.
  await waitFor(() => expect(disabled(screen.getByRole("button", { name: "Delete" }))).toBe(false));
  await press("Delete");
  expect(api.remove).not.toHaveBeenCalled();
  await press("Yes, delete");
  await waitFor(() => expect(api.remove).toHaveBeenCalledWith(DB, "/PG_VERSION"));
  await waitFor(() => expect(api.look).toHaveBeenLastCalledWith(DB, "/"));
});

it("Empty offers the backup first and says what it stops", async () => {
  const api = fake(true, { ok: true, backup: "db-data-1-ab" });
  show(api);
  await press("Empty");
  expect(screen.getByText(/Stops shop\/db for about the copy, then starts it again/)).toBeTruthy();
  expect((screen.getByLabelText("Back it up first") as HTMLInputElement).checked).toBe(true);
  expect(disabled(await button("Back up and empty"))).toBe(true);
  fireEvent.change(screen.getByLabelText("Type db-data to confirm"), { target: { value: "db-data" } });
  await press("Back up and empty");
  expect(api.empty).toHaveBeenCalledWith(DB, "db-data", true);
  expect(await screen.findByText("Emptied. Its old data is in Backups.")).toBeTruthy();
});

it("Import makes a new volume, and typing the volume's own name replaces its data", async () => {
  const api = fake(true, { ok: true, picked: false });
  show(api);
  await press("Import");
  expect(screen.queryByText(/This replaces the data/)).toBeNull();
  fireEvent.change(screen.getByLabelText("Into volume"), { target: { value: "db-data" } });
  expect(screen.getByText(/This replaces the data in db-data; it is backed up first\. Stops shop\/db/)).toBeTruthy();
  await press("Pick a file and replace");
  expect(api.importFile).toHaveBeenCalledWith(DB, "db-data");
  expect(await screen.findByText("No file was picked. Nothing changed.")).toBeTruthy();
});

it("a running job can be cancelled, and a failed one says why", async () => {
  const api = fake(false);
  let state: VolumeToolJob = { id: "tab-volume-x", state: "running" };
  const following = { ...api, job: vi.fn(async () => ({ ok: true as const, job: state })) };
  following.cancel.mockImplementation(async () => {
    state = { ...state, state: "failed", error: "Cancelled. db-data is as it was." };
    return { ok: true as const };
  });
  show(following);
  await press("Clone");
  fireEvent.change(screen.getByLabelText("New volume"), { target: { value: "db-test" } });
  fireEvent.click(screen.getAllByRole("button", { name: "Clone" })[1]!);
  expect(following.clone).toHaveBeenCalledWith(DB, "db-test");
  await waitFor(async () => expect(disabled(await button("Cancel"))).toBe(false));
  await press("Cancel");
  expect((await screen.findByRole("alert")).textContent).toBe("Cancelled. db-data is as it was.");
});

it("lists the backups with their check", async () => {
  show(fake(false));
  fireEvent.click(await screen.findByRole("tab", { name: "Backups" }));
  expect(await screen.findByText("Verified")).toBeTruthy();
  expect(screen.getByText("212 MB")).toBeTruthy();
});

it("says what stops and what did not start again", () => {
  expect(stopsText([])).toBe("No running container uses it, so nothing is stopped.");
  expect(stopsText(["a", "b"])).toContain("Stops a, b for about the copy, then starts them again");
  expect(doneText("clone", { name: "db-test", files: 3, bytes: 2048, not_started: ["shop/api"] })).toBe(
    "Cloned to db-test (3 files, 2 KB); the copy has the same hash. Did not start again: shop/api.",
  );
});

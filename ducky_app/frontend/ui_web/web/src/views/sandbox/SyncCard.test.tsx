/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import SyncCard, { syncLine, type SyncAnswer, type SyncCardApi, type SyncedFolder } from "./SyncCard";

afterEach(cleanup);

const flush = () => act(async () => {});
const web = (over: Partial<SyncedFolder> = {}): SyncedFolder => ({
  id: "a1", name: "web", folder: "work/web", files: 90112, links: 0, bytes: 1288490189, state: "watching", behind: false, problems: [], conflicts: [], used_by: [], ...over,
});
const answer = (...folders: SyncedFolder[]): SyncAnswer => ({ ok: true, folders });
const fake = (first: SyncAnswer) => ({
  list: vi.fn<SyncCardApi["list"]>(async () => first),
  add: vi.fn<SyncCardApi["add"]>(async () => answer(web({ state: "copying", files: 0, bytes: 0 }))),
  pause: vi.fn<SyncCardApi["pause"]>(async () => answer(web({ state: "paused" }))),
  resume: vi.fn<SyncCardApi["resume"]>(async () => answer(web())),
  remove: vi.fn<SyncCardApi["remove"]>(async () => ({ ok: true, removed: true })),
  keep: vi.fn<SyncCardApi["keep"]>(async () => answer(web())),
});
const show = async (api: SyncCardApi) => {
  render(<ConfirmModalProvider><SyncCard api={api} pollMs={0} /></ConfirmModalProvider>);
  await flush();
};
const click = async (name: string | RegExp) => {
  fireEvent.click(screen.getByRole("button", { name }));
  await flush();
};

describe("SyncCard", () => {
  it("says what it is for, and one line per folder", async () => {
    await show(fake(answer(web({ used_by: ["shop-web"] }))));
    expect(screen.getByText("Faster for big folders, and dev servers reload when you save.")).toBeTruthy();
    expect(screen.getByText("web · 90,112 files · 1.2 GB in the VM · watching · used by shop-web")).toBeTruthy();
    expect(syncLine(web({ files: 1, links: 2, bytes: 10 }))).toBe("web · 1 file · 2 links · under 1 MB in the VM · watching");
  });

  it.each(["copying", "watching", "paused", "problem"] as const)("shows the state %s", async (state) => {
    await show(fake(answer(web({ state, problems: state === "problem" ? ["The Linux VM's disk is full."] : [] }))));
    expect(screen.getByText(new RegExp(`· ${state}$`))).toBeTruthy();
    expect(screen.queryByText("The Linux VM's disk is full.") !== null).toBe(state === "problem");
    expect(screen.queryByRole("button", { name: "Resume web" }) !== null).toBe(state === "paused");
    expect(screen.queryByRole("button", { name: "Pause web" }) !== null).toBe(state !== "paused");
  });

  it("adds a folder and empties the field, and keeps it when that is refused", async () => {
    const api = fake(answer());
    api.add.mockResolvedValueOnce({ ok: false, code: "invalid", error: "There is no folder work/web in this sandbox." });
    await show(api);
    expect(screen.getByText("No folder is synced.")).toBeTruthy();
    const field = screen.getByLabelText(/Folder in this sandbox/) as HTMLInputElement;
    fireEvent.change(field, { target: { value: " work/web " } });
    await click("Sync this folder");
    expect(screen.getByRole("alert").textContent).toBe("There is no folder work/web in this sandbox.");
    expect(field.value).toBe(" work/web ");
    await click("Sync this folder");
    expect(api.add).toHaveBeenLastCalledWith("work/web");
    expect(field.value).toBe("");
    expect(screen.queryByRole("alert")).toBeNull();
    expect(screen.getByText(/· copying$/)).toBeTruthy();
  });

  it("pauses and goes on", async () => {
    const api = fake(answer(web()));
    await show(api);
    await click("Pause web");
    expect(api.pause).toHaveBeenCalledWith("work/web");
    await click("Resume web");
    expect(api.resume).toHaveBeenCalledWith("work/web");
    expect(screen.getByText(/· watching$/)).toBeTruthy();
  });

  it("before a removal says the PC's files stay and names the containers", async () => {
    const api = fake(answer(web({ used_by: ["shop-web", "shop-worker"] })));
    await show(api);
    await click("Remove web");
    expect(screen.getByText(/The files on this PC stay\..*shop-web, shop-worker use the copy in the VM/)).toBeTruthy();
    await click(/^Cancel/);
    expect(api.remove).not.toHaveBeenCalled();
    await click("Remove web");
    api.list.mockResolvedValue(answer());
    api.remove.mockResolvedValueOnce({ ok: true, removed: true, kept_volume: "ducky-vol-1", kept_because: "a container uses it" });
    await click(/^Stop syncing/);
    expect(api.remove).toHaveBeenCalledWith("work/web");
    expect(screen.getByText("No folder is synced.")).toBeTruthy();
    expect(screen.getByRole("status").textContent).toContain("kept as ducky-vol-1: a container uses it");
  });

  it("settles a conflict either way", async () => {
    const api = fake(answer(web({ conflicts: ["src/a.txt.conflict"] })));
    api.keep.mockResolvedValueOnce(answer(web({ conflicts: ["src/a.txt.conflict"] })));
    await show(api);
    await click("Keep mine: src/a.txt.conflict");
    expect(api.keep).toHaveBeenLastCalledWith("work/web/src/a.txt.conflict", "mine");
    await click("Keep theirs: src/a.txt.conflict");
    expect(api.keep).toHaveBeenLastCalledWith("work/web/src/a.txt.conflict", "theirs");
    expect(screen.queryByText(/Changed here and in the VM/)).toBeNull();
  });

  it("is not shown on a Ducky that can't do it", async () => {
    await show(fake({ ok: false, code: "unsupported", error: "Not here yet." }));
    expect(screen.queryByLabelText("Synced folders")).toBeNull();
  });
});

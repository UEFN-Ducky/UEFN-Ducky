/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import SnapshotsCard, { snapshotLine, stopNames, type SnapshotsCardApi, type VmSnapshot, type VmSnapshots } from "./SnapshotsCard";

afterEach(cleanup);

const GB = 1024 ** 3;
const flush = () => act(async () => {});
const snap = (over: Partial<VmSnapshot> = {}): VmSnapshot => ({
  id: "a1", label: "before-6.3", at: Date.UTC(2026, 11, 23, 12) / 1000, size_bytes: 12.1 * GB, engine: "6.2.1", older: false, ...over,
});
const state = (over: Partial<VmSnapshots> = {}): VmSnapshots => ({
  snapshots: [snap()], engine: "6.2.1", vm: true, stops: ["shop-db", "web"], stops_token: "t1", needs_bytes: 12 * GB, free_bytes: 200 * GB,
  holds_keys: "A snapshot holds saved sign-ins and keys.", trouble: "", ...over,
});
const fake = (first: VmSnapshots) => ({
  list: vi.fn<SnapshotsCardApi["list"]>(async () => ({ ok: true, ...first })),
  save: vi.fn<SnapshotsCardApi["save"]>(async () => ({ ok: true })),
  restore: vi.fn<SnapshotsCardApi["restore"]>(async () => ({ ok: true })),
  remove: vi.fn<SnapshotsCardApi["remove"]>(async () => ({ ok: true })),
});
const show = async (api: SnapshotsCardApi) => {
  render(<ConfirmModalProvider><SnapshotsCard api={api} /></ConfirmModalProvider>);
  await flush();
};
const click = async (name: string | RegExp) => {
  fireEvent.click(screen.getByRole("button", { name }));
  await flush();
};
const type = (text: string) => fireEvent.change(screen.getByLabelText(/^Name/), { target: { value: text } });

describe("SnapshotsCard", () => {
  it("one line per snapshot, and that it holds keys", async () => {
    await show(fake(state()));
    expect(screen.getByText("before-6.3 · 12.1 GB · 23 December 2026 · engine 6.2.1")).toBeTruthy();
    expect(screen.getByText("A snapshot holds saved sign-ins and keys.")).toBeTruthy();
    expect(snapshotLine(snap({ engine: "" }))).toBe("before-6.3 · 12.1 GB · 23 December 2026");
  });

  it("names the running containers before Save and sends what was seen", async () => {
    const api = fake(state());
    await show(api);
    expect(screen.getByText(/Saving stops the VM.*shop-db, web/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Save" })).toHaveProperty("disabled", true);
    type(" before-move ");
    await click("Save");
    expect(api.save).toHaveBeenCalledWith("before-move", "t1");
    expect(screen.getByRole("status").textContent).toBe("before-move is saved.");
  });

  it("names what stops as the person knows it", () => {
    expect(stopNames(["ducky-1a2b3c4d-shop-cache-1", "ducky-box-port-adeeb8a654c2", "ducky-box-port-0123456789ab", "web"])).toBe("shop-cache-1, the ports you opened, web");
  });

  it("a container started since shows the new list", async () => {
    const api = fake(state());
    await show(api);
    api.save.mockResolvedValueOnce({ ok: false, code: "stale", error: "These run in it: mail.", fix: "Look at the list and save again." });
    api.list.mockResolvedValue({ ok: true, ...state({ stops: ["mail"], stops_token: "t2" }) });
    type("again");
    await click("Save");
    expect(screen.getByRole("alert").textContent).toBe("These run in it: mail. Look at the list and save again.");
    expect(screen.getByText(/Saving stops the VM.*mail/)).toBeTruthy();
    await click("Save");
    expect(api.save).toHaveBeenLastCalledWith("again", "t2");
  });

  it("Restore asks once more and says what is lost", async () => {
    const api = fake(state());
    await show(api);
    await click("Restore before-6.3");
    expect(screen.getByText(/since 23 December 2026 is lost.*shop-db, web will stop/)).toBeTruthy();
    await click(/^Cancel/);
    expect(api.restore).not.toHaveBeenCalled();
    await click("Restore before-6.3");
    await click(/^Restore \(/);
    expect(api.restore).toHaveBeenCalledWith("a1");
  });

  it("names an older engine in the list and in the question", async () => {
    await show(fake(state({ engine: "6.3.0", snapshots: [snap({ older: true })] })));
    expect(screen.getByText("Made with the older engine 6.2.1; now it is 6.3.0.")).toBeTruthy();
    await click("Restore before-6.3");
    expect(screen.getByText(/made with engine 6\.2\.1, older than 6\.3\.0/)).toBeTruthy();
  });

  it("too little space is said before the click", async () => {
    await show(fake(state({ free_bytes: 3 * GB })));
    type("x");
    expect(screen.getByRole("button", { name: "Save" })).toHaveProperty("disabled", true);
    expect(screen.getByText("Needs about 12.0 GB; 3.0 GB free")).toBeTruthy();
  });

  it("without a VM there is nothing to save, and an older Ducky shows no card", async () => {
    await show(fake(state({ vm: false, snapshots: [], stops: [] })));
    expect(screen.getByText(/not set up yet/)).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
    cleanup();
    const old = fake(state());
    old.list.mockResolvedValue({ ok: false, code: "unsupported", error: "Not here yet." });
    await show(old);
    expect(screen.queryByLabelText("VM snapshots")).toBeNull();
  });
});

/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import LocationDialog, { type LocationCheck, type LocationDialogApi, type LocationJob, type LocationState } from "./LocationDialog";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const GB = 1024 ** 3;
const parts = { vm: 22 * GB, sandboxes: 8 * GB, backups: GB };
const flush = () => act(async () => {});
type Ok = Extract<LocationState, { ok: true }>;
const at = (more: Partial<Ok> = {}): LocationState => ({ ok: true, folder: "C:\\Data", missing: null, parts, job: null, old: null, ...more });
const job = (more: Partial<LocationJob> = {}): LocationJob => ({
  to: "D:\\Ducky", step: "Copying the VM's disk", done_bytes: 11 * GB, total_bytes: 30 * GB, can_cancel: true, state: "running", error: null, ...more,
});
const passed: LocationCheck = { ok: true, folder: "D:\\Ducky", parts, needed: 33 * GB, free: 200 * GB, stops: ["The sandbox VM with 2 containers", "vite"] };

const fake = (first: LocationState, check: LocationCheck = passed) => ({
  state: vi.fn<LocationDialogApi["state"]>(async () => first),
  pick: vi.fn<LocationDialogApi["pick"]>(async () => "D:\\Ducky"),
  check: vi.fn<LocationDialogApi["check"]>(async () => check),
  move: vi.fn<LocationDialogApi["move"]>(async () => at({ parts: null, job: job() })),
  cancel: vi.fn<LocationDialogApi["cancel"]>(async () => at({ parts: null, job: job({ can_cancel: false }) })),
  deleteOld: vi.fn<LocationDialogApi["deleteOld"]>(async () => at({ folder: "D:\\Ducky" })),
});
const show = async (api: LocationDialogApi, onClose?: () => void) => {
  const view = render(<ConfirmModalProvider><LocationDialog api={api} onClose={onClose} /></ConfirmModalProvider>);
  await flush();
  return view;
};
const button = (name: RegExp | string) => screen.getByRole("button", { name }) as HTMLButtonElement;
const click = async (name: RegExp | string) => {
  fireEvent.click(button(name));
  await flush();
};

describe("LocationDialog", () => {
  it("shows the present folder and the size of each part", async () => {
    await show(fake(at()));
    expect(screen.getByText("C:\\Data")).toBeTruthy();
    expect(screen.getByText("VM disk 22 GB · Sandboxes 8 GB · Backups 1 GB")).toBeTruthy();
  });

  it("keeps Move off until the check passes, and names what stops", async () => {
    const api = fake(at());
    let answer: (r: LocationCheck) => void = () => {};
    api.check.mockImplementationOnce(() => new Promise((res) => (answer = res)));
    await show(api);
    expect(button("Move").disabled).toBe(true);
    await click("Choose…");
    expect(api.check).toHaveBeenCalledWith("D:\\Ducky");
    expect(button("Move").disabled).toBe(true);
    await act(async () => answer(passed));
    expect(button("Move").disabled).toBe(false);
    expect(screen.getByLabelText("Stops during the move").textContent).toBe("The sandbox VM with 2 containersvite");
    await click("Move");
    expect(api.move).toHaveBeenCalledWith("D:\\Ducky");
    expect(screen.getByRole("status").textContent).toBe("Copying the VM's disk · 11 GB of 30 GB");
  });

  it("keeps Move off when the check refuses, and says why", async () => {
    const api = fake(at(), { ok: false, code: "no_space", error: "D: has 12 GB free; 31 GB needed" });
    await show(api);
    await click("Choose…");
    expect(screen.getByRole("alert").textContent).toBe("D: has 12 GB free; 31 GB needed");
    expect(button("Move").disabled).toBe(true);
    expect(api.move).not.toHaveBeenCalled();
  });

  it("checks nothing when no folder was chosen", async () => {
    const api = fake(at());
    api.pick.mockResolvedValueOnce("");
    await show(api);
    await click("Choose…");
    expect(api.check).not.toHaveBeenCalled();
    expect(button("Move").disabled).toBe(true);
  });

  it("goes on moving when it is closed, and shows the move when it is opened again", async () => {
    const api = fake(at({ parts: null, job: job() }));
    const onClose = vi.fn();
    const view = await show(api, onClose);
    await click("Close");
    expect(onClose).toHaveBeenCalledOnce();
    view.unmount();
    await flush();
    expect(api.cancel).not.toHaveBeenCalled();
    await show(api);
    expect(screen.getByLabelText("Copied")).toBeTruthy();
    await click("Cancel the move");
    expect(api.cancel).toHaveBeenCalledOnce();
    expect(button("Cancel the move").disabled).toBe(true);
  });

  it("follows the move to its end and then offers to delete the old copy", async () => {
    vi.useFakeTimers();
    const api = fake(at({ parts: null, job: job() }));
    await show(api);
    expect(screen.queryByRole("button", { name: /Delete the old copy/ })).toBeNull();
    api.state.mockResolvedValue(at({ folder: "D:\\Ducky", job: job({ state: "done", can_cancel: false }), old: { bytes: 31 * GB } }));
    await act(async () => void (await vi.advanceTimersByTimeAsync(1000)));
    const asked = api.state.mock.calls.length;
    await act(async () => void (await vi.advanceTimersByTimeAsync(5000)));
    expect(api.state.mock.calls.length).toBe(asked);
    vi.useRealTimers();

    await click("Delete the old copy (31 GB)");
    expect(api.deleteOld).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: /^Cancel/ }));
    await flush();
    expect(api.deleteOld).not.toHaveBeenCalled();
    await click("Delete the old copy (31 GB)");
    await click(/^Delete(?! the old)/);
    expect(api.deleteOld).toHaveBeenCalledOnce();
    expect(screen.queryByRole("button", { name: /Delete the old copy/ })).toBeNull();
  });

  it("says that the drive is away and offers no move", async () => {
    await show(fake(at({ folder: "D:\\Ducky", missing: "D: is not connected. Ducky's sandboxes are in D:\\Ducky." })));
    expect(screen.getByRole("alert").textContent).toContain("D: is not connected");
    expect(screen.queryByRole("button", { name: "Choose…" })).toBeNull();
    expect(button("Move").disabled).toBe(true);
  });
});

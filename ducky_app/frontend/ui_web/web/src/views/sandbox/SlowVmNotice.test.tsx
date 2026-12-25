/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import SlowVmNotice, { type SlowVmAnswer, type SlowVmNoticeApi } from "./SlowVmNotice";

afterEach(cleanup);

const flush = () => act(async () => {});
const FIX = "Turn on virtualization in the PC's BIOS/UEFI settings and restart.";
const answer = (needed: boolean, on: boolean, qemu_fix = ""): SlowVmAnswer => ({
  ok: true, needed, on, slow: needed && on, virtualization_fix: needed ? FIX : "", qemu_fix,
});
const fake = (first: SlowVmAnswer) => ({
  get: vi.fn<SlowVmNoticeApi["get"]>(async () => first),
  set: vi.fn<SlowVmNoticeApi["set"]>(async (on) => answer(true, on)),
});
const show = async (api: SlowVmNoticeApi) => {
  render(<SlowVmNotice api={api} />);
  await flush();
};
const card = () => screen.queryByRole("region", { name: "Slow VM" });

describe("SlowVmNotice", () => {
  it("shows nothing on a PC with virtualization, even with the choice still on", async () => {
    await show(fake(answer(false, true)));
    expect(card()).toBeNull();
  });

  it("offers both ways without KVM, virtualization first, and turns nothing on by itself", async () => {
    const api = fake(answer(true, false));
    await show(api);
    const ways = screen.getAllByRole("listitem").map((li) => li.textContent!);
    expect(ways).toHaveLength(2);
    expect(ways[0]).toContain(FIX);
    expect(ways[1]).toContain("many times slower");
    expect(screen.queryByText("slow VM")).toBeNull();
    expect(api.set).not.toHaveBeenCalled();
  });

  it("shows the chip and the reason only when on, and one click turns it off", async () => {
    const api = fake(answer(true, false));
    await show(api);
    fireEvent.click(screen.getByRole("button", { name: "Use the slow VM" }));
    await flush();
    expect(api.set).toHaveBeenLastCalledWith(true);
    expect(screen.getByText("slow VM")).toBeTruthy();
    expect(screen.getByText("No virtualization on this PC")).toBeTruthy();
    expect(screen.getByText(/^Containers run, many times slower\./)).toBeTruthy();

    fireEvent.click(screen.getByRole("button", { name: "Turn off the slow VM" }));
    await flush();
    expect(api.set).toHaveBeenLastCalledWith(false);
    expect(screen.queryByText("slow VM")).toBeNull();
    expect(screen.getByRole("button", { name: "Use the slow VM" })).toBeTruthy();
  });

  it("names what to install when QEMU is missing", async () => {
    await show(fake(answer(true, false, "Install QEMU: sudo apt install qemu-system-x86 qemu-utils, then try again.")));
    expect(screen.getByText(/^Install QEMU:/)).toBeTruthy();
  });

  it("stays as it was when the change is refused, and says why", async () => {
    const api = fake(answer(true, false));
    api.set.mockResolvedValueOnce({ ok: false, code: "busy", error: "The choice could not be saved: disk full" });
    await show(api);
    fireEvent.click(screen.getByRole("button", { name: "Use the slow VM" }));
    await flush();
    expect(screen.getByRole("alert").textContent).toBe("The choice could not be saved: disk full");
    expect(screen.queryByText("slow VM")).toBeNull();
  });

  it("shows nothing when the look fails or this Ducky can't do it", async () => {
    await show(fake({ ok: false, code: "unsupported", error: "Not here yet." }));
    expect(card()).toBeNull();
    cleanup();
    const api = fake(answer(true, false));
    api.get.mockRejectedValueOnce(new Error("offline"));
    await show(api);
    expect(card()).toBeNull();
  });
});

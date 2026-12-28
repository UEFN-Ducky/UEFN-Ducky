/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import DevicesCard, { type DevicesAnswer, type DevicesCardApi } from "./DevicesCard";

afterEach(cleanup);

const flush = () => act(async () => {});
const answer = (allowed: string[], note?: string): DevicesAnswer => ({
  ok: true,
  note,
  devices: [
    { id: "fuse", use_for: "mount disk images inside the container", means: "Programs could show a disk image as a folder.", allowed: allowed.includes("fuse") },
    { id: "kvm", use_for: "run virtual machines", means: "Programs could start virtual machines.", allowed: allowed.includes("kvm") },
  ],
});
const fake = (first: DevicesAnswer) => ({
  list: vi.fn<DevicesCardApi["list"]>(async () => first),
  allow: vi.fn<DevicesCardApi["allow"]>(async (d) => answer([d], "Make them again to use the change.")),
  takeBack: vi.fn<DevicesCardApi["takeBack"]>(async () => answer([])),
});
const show = async (api: DevicesCardApi) => {
  render(<ConfirmModalProvider><DevicesCard api={api} /></ConfirmModalProvider>);
  await flush();
};
const sw = (id: string) => screen.getByRole("switch", { name: `Allow ${id}` }) as HTMLInputElement;

describe("DevicesCard", () => {
  it("is off by default and says what each device is for", async () => {
    await show(fake(answer([])));
    expect(sw("fuse").checked).toBe(false);
    expect(sw("kvm").checked).toBe(false);
    expect(sw("fuse").closest("li")!.textContent!.trim()).toBe("fuse · mount disk images inside the container · off");
    expect(screen.queryByText(/^device: /)).toBeNull();
  });

  it("asks before it allows, and a no changes nothing", async () => {
    const api = fake(answer([]));
    await show(api);
    fireEvent.click(sw("fuse"));
    await flush();
    expect(screen.getByText(/Programs could show a disk image as a folder\./)).toBeTruthy();
    expect(api.allow).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: /^Cancel/ }));
    await flush();
    expect(api.allow).not.toHaveBeenCalled();
    expect(sw("fuse").checked).toBe(false);

    fireEvent.click(sw("fuse"));
    await flush();
    fireEvent.click(screen.getByRole("button", { name: /^Allow/ }));
    await flush();
    expect(api.allow).toHaveBeenCalledWith("fuse");
    expect(sw("fuse").checked).toBe(true);
    expect(sw("kvm").checked).toBe(false);
    expect(screen.getByText("device: fuse")).toBeTruthy();
    expect(screen.getByRole("status").textContent).toBe("Make them again to use the change.");
  });

  it("takes back with one click", async () => {
    const api = fake(answer(["fuse"]));
    await show(api);
    fireEvent.click(sw("fuse"));
    await flush();
    expect(api.takeBack).toHaveBeenCalledWith("fuse");
    expect(sw("fuse").checked).toBe(false);
    expect(screen.queryByText("device: fuse")).toBeNull();
  });

  it("keeps the switch as it was when saving fails, and says why", async () => {
    const api = fake(answer(["fuse"]));
    api.takeBack.mockResolvedValueOnce({ ok: false, code: "busy", error: "The device choice could not be saved." });
    await show(api);
    fireEvent.click(sw("fuse"));
    await flush();
    expect(sw("fuse").checked).toBe(true);
    expect(screen.getByRole("alert").textContent).toBe("The device choice could not be saved.");
  });

  it("is not shown on a Ducky that can't do it", async () => {
    await show(fake({ ok: false, code: "unsupported", error: "Not here yet." }));
    expect(screen.queryByLabelText("Devices")).toBeNull();
  });
});

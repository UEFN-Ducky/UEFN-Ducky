// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import OsPicker, { VM_NOT_READY, type OsPickerApi, type SandboxOsInfo } from "./OsPicker";

const INFO: { ok: true } & SandboxOsInfo = {
  ok: true, os: "", pc: "windows", vm_ready: true,
  choices: [{ id: "debian", label: "Debian" }, { id: "ubuntu", label: "Ubuntu" }, { id: "fedora", label: "Fedora" }, { id: "alpine", label: "Alpine" }],
};
const NO_OS = "Choosing a Linux OS for a sandbox is not in this version of Ducky.";

function fakeApi(info: Partial<SandboxOsInfo> = {}) {
  return {
    get: vi.fn<OsPickerApi["get"]>(async () => ({ ...INFO, ...info })),
    set: vi.fn<OsPickerApi["set"]>(async (os) => ({ ok: true, os })),
  };
}
const chip = (name: string) => screen.getByRole("radio", { name });

afterEach(cleanup);

it("four choices show as chips beside this PC", async () => {
  render(<OsPicker api={fakeApi()} />);
  expect(await screen.findByRole("radiogroup", { name: "Operating system" })).toBeTruthy();
  expect(screen.getAllByRole("radio").map((c) => c.textContent)).toEqual(["This PC (Windows)", "Debian", "Ubuntu", "Fedora", "Alpine"]);
  expect(chip("This PC (Windows)").getAttribute("aria-checked")).toBe("true");
  expect(screen.getByText(/Linux runs in Ducky's Linux VM/)).toBeTruthy();
  expect(screen.queryByText(/isn't set up on this PC yet/)).toBeNull();
});

it("a pressed chip is saved and read back; the chosen one sends nothing", async () => {
  const api = fakeApi();
  render(<OsPicker api={api} />);
  await screen.findByRole("radiogroup");
  fireEvent.click(chip("This PC (Windows)"));
  expect(api.set).not.toHaveBeenCalled();
  api.get.mockResolvedValue({ ...INFO, os: "ubuntu" });
  fireEvent.click(chip("Ubuntu"));
  expect(api.set).toHaveBeenCalledWith("ubuntu");
  await waitFor(() => expect(api.get).toHaveBeenCalledTimes(2));
  expect(chip("Ubuntu").getAttribute("aria-checked")).toBe("true");
});

it("arrows move between chips without changing the system", async () => {
  const api = fakeApi();
  render(<OsPicker api={api} />);
  await screen.findByRole("radiogroup");
  chip("This PC (Windows)").focus();
  fireEvent.keyDown(document.activeElement!, { key: "ArrowRight" });
  expect(document.activeElement).toBe(chip("Debian"));
  expect(api.set).not.toHaveBeenCalled();
});

it("a refusal restores the saved system", async () => {
  const api = fakeApi();
  api.set.mockResolvedValueOnce({ ok: false, code: "busy", error: "A command is still running." });
  render(<OsPicker api={api} />);
  await screen.findByRole("radiogroup");
  fireEvent.click(chip("Debian"));
  expect((await screen.findByRole("alert")).textContent).toBe("A command is still running.");
  expect(chip("This PC (Windows)").getAttribute("aria-checked")).toBe("true");
});

it("a VM that isn't set up offers the set-up, then reads again", async () => {
  const api = fakeApi({ vm_ready: false });
  const setUpVm = vi.fn(async () => undefined);
  render(<OsPicker api={api} setUpVm={setUpVm} />);
  expect(await screen.findByText(new RegExp(VM_NOT_READY))).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Set up the Linux VM" }));
  await waitFor(() => expect(api.get).toHaveBeenCalledTimes(2));
  expect(setUpVm).toHaveBeenCalledTimes(1);
});

it("a Linux OS left out: no picker for a sandbox on this PC", async () => {
  const { container } = render(<OsPicker api={fakeApi({ choices: [], note: NO_OS })} />);
  await act(async () => {});
  expect(container.textContent).toBe("");
});

it("a sandbox set to Linux earlier shows the sentence and goes back to this PC", async () => {
  const api = fakeApi({ os: "ubuntu", choices: [], note: NO_OS });
  render(<OsPicker api={api} />);
  expect(await screen.findByText(NO_OS)).toBeTruthy();
  expect(screen.queryByRole("radio")).toBeNull();
  fireEvent.click(screen.getByRole("button", { name: "Switch back to this PC" }));
  await waitFor(() => expect(api.set).toHaveBeenCalledWith(""));
});

it("a Ducky without the picker shows nothing", async () => {
  const api = fakeApi();
  api.get.mockResolvedValue({ ok: false, code: "unsupported", error: "This Ducky can't do that yet." });
  const { container } = render(<OsPicker api={api} />);
  await act(async () => {});
  expect(container.textContent).toBe("");
});

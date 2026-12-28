/** @vitest-environment jsdom */
import type { ReactNode } from "react";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import * as nav from "../../navigation/openSandboxTab";
import { fixtureRow } from "../../types/sandboxFixtures";
import {
  LIMITS_PANE,
  LimitsPopover,
  RowLimitsButton,
  openSandboxLimits,
  type LimitsInfo,
  type SetBudget,
  type SetLimits,
} from "./LimitsPopover";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const wrap = (ui: ReactNode) => render(<ConfirmModalProvider>{ui}</ConfirmModalProvider>);
const flush = () => act(async () => {});
const okBudget = () => vi.fn<SetBudget>(async () => ({ ok: true as const, generation: 2 }));

const info = (over: Partial<LimitsInfo> = {}): LimitsInfo => ({
  os: "windows",
  idle_stop_minutes: 10,
  budgets: [
    { kind: "containers", auto: false, memory_mb: 6144, cpus: 4, used_memory_mb: 2150, enforced_by: "os" },
    { kind: "clusters", auto: true, memory_mb: 4096, cpus: 2 },
    { kind: "apps", auto: false, memory_mb: 2048, cpus: 2, enforced_by: "watchdog" },
  ],
  ...over,
});

describe("LimitsPopover", () => {
  it("shows use against the budget", () => {
    wrap(<LimitsPopover info={info()} setBudget={okBudget()} onClose={() => {}} />);
    expect(screen.getByTestId("group-containers").querySelector("legend")!.textContent).toBe("Containersheld by Windows2.1 GB in use");
    expect(screen.getByTestId("limits-total").textContent).toContain("At most 12 GB in total.");
  });

  it("names this PC's memory and what Windows lets Linux use, with its settings", () => {
    const openWslSettings = vi.fn(async () => ({ ok: true }));
    wrap(<LimitsPopover info={info({ pc_memory_mb: 32768, linux_ceiling_mb: 15974 })} setBudget={okBudget()} openWslSettings={openWslSettings} onClose={() => {}} />);
    expect(screen.getByTestId("limits-total").textContent).toContain("At most 12 GB in total on this 32 GB PC.");
    expect(screen.getByRole("dialog").textContent).toContain("Windows lets Linux use up to 15.6 GB on this PC.");
    expect(screen.getByLabelText("Containers memory slider").getAttribute("max")).toBe("32");
    fireEvent.click(screen.getByRole("button", { name: "Open WSL Settings" }));
    expect(openWslSettings).toHaveBeenCalled();
  });

  it("saves the three budgets", async () => {
    const setBudget = okBudget();
    const onClose = vi.fn();
    wrap(<LimitsPopover info={info()} setBudget={setBudget} onClose={onClose} />);
    fireEvent.change(screen.getByLabelText("Containers memory slider"), { target: { value: "8" } });
    fireEvent.change(screen.getByLabelText("Apps and terminals cores"), { target: { value: "3" } });
    fireEvent.change(screen.getByLabelText("Idle minutes"), { target: { value: "20" } });
    expect(screen.getByTestId("limits-total").textContent).toContain("At most 14 GB in total.");
    fireEvent.click(screen.getByText("Save"));
    await flush();
    expect(setBudget).toHaveBeenCalledWith({
      sandbox_memory_budget_gb: 8,
      sandbox_cpu_budget: 4,
      sandbox_cluster_memory_gb: 0,
      sandbox_cluster_cpu_budget: 0,
      sandbox_apps_memory_gb: 2,
      sandbox_apps_cpu_budget: 3,
      sandbox_idle_stop_minutes: 20,
    });
    expect(onClose).toHaveBeenCalled();
  });

  it("Automatic sends 0", async () => {
    const setBudget = okBudget();
    wrap(<LimitsPopover info={info()} setBudget={setBudget} onClose={() => {}} />);
    // Memory and cores have an Automatic each.
    fireEvent.click(screen.getByLabelText("Containers automatic"));
    expect((screen.getByLabelText("Containers memory GB") as HTMLInputElement).disabled).toBe(true);
    expect((screen.getByLabelText("Containers cores") as HTMLInputElement).disabled).toBe(false);
    fireEvent.click(screen.getByText("Save"));
    await flush();
    expect(setBudget.mock.calls[0][0]).toMatchObject({ sandbox_memory_budget_gb: 0, sandbox_cpu_budget: 4 });
    fireEvent.click(screen.getByLabelText("Containers cores automatic"));
    fireEvent.click(screen.getByText("Save"));
    await flush();
    expect(setBudget.mock.calls[1][0]).toMatchObject({ sandbox_memory_budget_gb: 0, sandbox_cpu_budget: 0 });
  });

  it("says who holds each limit", () => {
    wrap(
      <LimitsPopover
        info={info({ level: "per_row", caps_why: { why: "This Windows build can't cap a group of processes.", fix: "Update Windows to 24H2." } })}
        setBudget={okBudget()}
        onClose={() => {}}
      />,
    );
    expect(screen.getByTestId("group-containers").textContent).toContain("held by Windows");
    expect(screen.getByTestId("group-clusters").textContent).toContain("held by Windows");
    expect(screen.getByTestId("group-apps").textContent).toContain("held by Ducky, checked every 5 s");
    expect(screen.getByTestId("caps-why").textContent).toBe("This Windows build can't cap a group of processes. Update Windows to 24H2.");
    cleanup();
    const linux = info({ os: "linux", level: "total", caps_why: { why: "x" } });
    linux.budgets[0].enforced_by = "watchdog";
    wrap(<LimitsPopover info={linux} setBudget={okBudget()} onClose={() => {}} />);
    expect(screen.getByTestId("group-containers").textContent).toContain("held by Ducky, checked every 15 s");
    expect(screen.getByTestId("group-clusters").textContent).toContain("held by Linux");
    expect(screen.queryByTestId("caps-why")).toBeNull();
  });

  it("asks before lowering under current use", async () => {
    const setBudget = okBudget();
    const base = info();
    base.budgets[0].used_memory_mb = 5325;
    wrap(<LimitsPopover info={base} setBudget={setBudget} onClose={() => {}} />);
    fireEvent.change(screen.getByLabelText("Containers memory GB"), { target: { value: "4" } });
    fireEvent.click(screen.getByText("Save"));
    await flush();
    expect(screen.getByText("Containers use 5.2 GB now. A 4 GB budget will stop the largest ones.")).toBeTruthy();
    // The confirm dialog renders after the popover: its Cancel is the last one.
    fireEvent.click(screen.getAllByRole("button", { name: /^Cancel/ }).at(-1)!);
    await flush();
    expect(setBudget).not.toHaveBeenCalled();
    fireEvent.click(screen.getByText("Save"));
    await flush();
    fireEvent.click(screen.getByRole("button", { name: /^Lower it/ }));
    await flush();
    expect(setBudget).toHaveBeenCalledTimes(1);
    expect(setBudget.mock.calls[0][0]).toMatchObject({ sandbox_memory_budget_gb: 4 });
  });

  it("adds a project's budget and sends the full map", async () => {
    const setBudget = okBudget();
    const projects = { budgets: { api: { memory_gb: 1, cores: 1 }, old: { memory_gb: 1, cores: 0 } }, used_mb: { shop: 1126 } };
    wrap(<LimitsPopover info={info({ projects })} setBudget={setBudget} onClose={() => {}} />);
    const add = screen.getByRole("button", { name: "Add project" }) as HTMLButtonElement;
    expect(add.disabled).toBe(true);
    fireEvent.change(screen.getByLabelText("Project"), { target: { value: "api" } });
    expect(add.disabled).toBe(true); // it has a budget already
    fireEvent.change(screen.getByLabelText("Project"), { target: { value: " shop " } });
    fireEvent.click(add);
    expect(screen.getByTestId("project-shop").textContent).toContain("shop 1.1 of 2 GB");
    expect(screen.getByLabelText("shop memory use").getAttribute("aria-valuenow")).toBe("55");
    fireEvent.click(screen.getByLabelText("Remove old's budget"));
    fireEvent.click(screen.getByText("Save"));
    await flush();
    expect(setBudget.mock.calls[0][0]).toMatchObject({ sandbox_idle_stop_minutes: 10 });
    expect(setBudget.mock.calls[0][0].sandbox_project_budgets).toEqual({ api: { memory_gb: 1, cores: 1 }, shop: { memory_gb: 2, cores: 0 } });
  });

  it("a typed stack name saves the running stack's own name, unless two chats have one", async () => {
    const setBudget = okBudget();
    const used_mb = { "ducky-1a2b3c4d-shop": 512, "ducky-1a2b3c4d-api": 100, "ducky-5e6f7a8b-api": 100 };
    wrap(<LimitsPopover info={info({ projects: { budgets: {}, used_mb } })} setBudget={setBudget} onClose={() => {}} />);
    for (const typed of ["shop", "api"]) {
      fireEvent.change(screen.getByLabelText("Project"), { target: { value: typed } });
      fireEvent.click(screen.getByRole("button", { name: "Add project" }));
    }
    fireEvent.click(screen.getByText("Save"));
    await flush();
    expect(Object.keys(setBudget.mock.calls[0][0].sandbox_project_budgets as object)).toEqual(["ducky-1a2b3c4d-shop", "api"]);
  });

  it("takes the focus, keeps Tab inside, and Escape closes it and gives the focus back", () => {
    const onClose = vi.fn();
    const page = (open: boolean) => (
      <ConfirmModalProvider>
        <button type="button">Limits…</button>
        {open ? <LimitsPopover info={info()} setBudget={okBudget()} onClose={onClose} /> : null}
      </ConfirmModalProvider>
    );
    const { rerender } = render(page(false));
    const opener = screen.getByRole("button", { name: "Limits…" });
    opener.focus();
    rerender(page(true));
    const dialog = screen.getByRole("dialog", { name: "Sandbox limits" });
    expect(document.activeElement).toBe(dialog);
    const stops = [...dialog.querySelectorAll<HTMLElement>("input:not([disabled]), select:not([disabled]), button:not([disabled])")];
    const [first, last] = [stops[0], stops[stops.length - 1]];
    last.focus();
    fireEvent.keyDown(last, { key: "Tab" });
    expect(document.activeElement).toBe(first);
    fireEvent.keyDown(first, { key: "Tab", shiftKey: true });
    expect(document.activeElement).toBe(last);
    fireEvent.keyDown(last, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
    rerender(page(false));
    expect(document.activeElement).toBe(opener);
  });

  it("names a project plainly and shows a small use in MB", () => {
    const own = "ducky-1a2b3c4d-shop";
    const projects = { budgets: { [own]: { memory_gb: 2, cores: 0 } }, used_mb: { [own]: 17 } };
    wrap(<LimitsPopover info={info({ projects })} setBudget={okBudget()} onClose={() => {}} />);
    const line = screen.getByTestId(`project-${own}`);
    expect(line.textContent).toContain("shop 17 MB of 2 GB");
    expect(line.textContent).not.toContain(own);
  });

  it("marks a project over the containers budget before saving", () => {
    const projects = { budgets: { shop: { memory_gb: 2, cores: 0 } }, used_mb: {} };
    wrap(<LimitsPopover info={info({ projects })} setBudget={okBudget()} onClose={() => {}} />);
    const memory = screen.getByLabelText("shop memory GB");
    expect(memory.getAttribute("aria-invalid")).toBe("false");
    fireEvent.change(memory, { target: { value: "7" } });
    expect(memory.getAttribute("aria-invalid")).toBe("true");
    expect(screen.getByTestId("project-shop").textContent).toContain("More than the 6 GB containers budget: shop gets 6 GB.");
    // Raising the total clears it.
    fireEvent.change(screen.getByLabelText("Containers memory GB"), { target: { value: "8" } });
    expect(memory.getAttribute("aria-invalid")).toBe("false");
  });

  it("without the saved project budgets the part is hidden and nothing is sent for them", async () => {
    const setBudget = okBudget();
    wrap(<LimitsPopover info={info()} setBudget={setBudget} onClose={() => {}} />);
    expect(screen.queryByTestId("group-projects")).toBeNull();
    fireEvent.click(screen.getByText("Save"));
    await flush();
    expect(setBudget.mock.calls[0][0]).not.toHaveProperty("sandbox_project_budgets");
  });

  it("applies a cap from a row's Limits button", async () => {
    const setLimits = vi
      .fn<SetLimits>()
      .mockResolvedValueOnce({ ok: false, code: "invalid", error: "It uses more now.", ask: "web uses 700 MB now. Cap it at 512 MB and restart it?" })
      .mockResolvedValueOnce({ ok: true, generation: 3 });
    wrap(<RowLimitsButton row={fixtureRow({ limits: { memory_mb: 1024, cpus: 2, enforced_by: "os" } })} setLimits={setLimits} />);
    fireEvent.click(screen.getByText("Limits"));
    fireEvent.change(screen.getByLabelText("Memory cap (MB)"), { target: { value: "512" } });
    fireEvent.change(screen.getByLabelText("CPU cap"), { target: { value: "1" } });
    fireEvent.click(screen.getByText("Apply"));
    await flush();
    expect(setLimits).toHaveBeenNthCalledWith(1, "row-web", { memory_mb: 512, cpus: 1 });
    fireEvent.click(screen.getByRole("button", { name: /^Apply anyway/ }));
    await flush();
    expect(setLimits).toHaveBeenNthCalledWith(2, "row-web", { memory_mb: 512, cpus: 1 }, true);
    expect(screen.queryByLabelText("Memory cap (MB)")).toBeNull();
  });

  it("offers the resize on a Mac", async () => {
    const resizeVm = vi.fn(async () => ({ ok: true as const, generation: 4 }));
    const setBudget = okBudget();
    wrap(<LimitsPopover info={info({ os: "macos", vm_memory_mb: 6144 })} setBudget={setBudget} resizeVm={resizeVm} onClose={() => {}} />);
    expect(screen.queryByText("Resize the Linux VM (containers restart)")).toBeNull();
    fireEvent.change(screen.getByLabelText("Containers memory GB"), { target: { value: "8" } });
    fireEvent.click(screen.getByLabelText("Resize the Linux VM (containers restart)"));
    fireEvent.click(screen.getByText("Save"));
    await flush();
    expect(setBudget).toHaveBeenCalled();
    expect(resizeVm).toHaveBeenCalledWith(8192);
    cleanup();
    wrap(<LimitsPopover info={info({ os: "windows", vm_memory_mb: 6144 })} setBudget={okBudget()} resizeVm={resizeVm} onClose={() => {}} />);
    fireEvent.change(screen.getByLabelText("Containers memory GB"), { target: { value: "8" } });
    expect(screen.queryByText("Resize the Linux VM (containers restart)")).toBeNull();
  });

  it("App data opens the Sandbox tab", () => {
    const open = vi.fn();
    const off = nav.registerOpenSandboxTab(open);
    openSandboxLimits();
    off();
    expect(open).toHaveBeenCalledTimes(1);
    expect(LIMITS_PANE).toBe("limits");
  });
});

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

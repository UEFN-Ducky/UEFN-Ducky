/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { EngineBar, formatSize, type EngineBarOverview, type SandboxVmInfo } from "./EngineBar";

afterEach(cleanup);

const TOTALS = { images: 4, images_mb: 2250, sandboxes: 2, sandboxes_mb: 640 };

function overview(vm: Partial<SandboxVmInfo> | null, os: EngineBarOverview["os"] = "windows"): EngineBarOverview {
  return {
    os,
    vm: vm === null ? null : { state: "running", machine_mb: 1200, running: [], ...vm },
    totals: TOTALS,
  };
}

describe("EngineBar", () => {
  it("formats sizes", () => {
    expect(formatSize(640)).toBe("640 MB");
    expect(formatSize(1200)).toBe("1.2 GB");
  });

  it("shows the VM state and sizes", () => {
    render(<EngineBar overview={overview({ running: ["web-1", "db-1", "cache-1"] })} actions={{ stop: vi.fn() }} />);
    expect(screen.getByText("Sandbox VM")).toBeTruthy();
    expect(screen.getByTestId("vm-state").textContent).toBe("running · 3 containers");
    expect(screen.getByTestId("vm-sizes").textContent).toBe("machine 1.2 GB · images 2.2 GB");
    expect(screen.getByTestId("sandbox-total").textContent).toBe("sandboxes 640 MB");
    expect(screen.getByRole("button", { name: "Stop" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
  });

  it("a small use stands in MB, never as 0 of the budget", () => {
    const use = { memory_mb: 17, cpu_percent: 0, budget_mb: 8192, cores: 4 };
    const { rerender } = render(<EngineBar overview={overview({})} actions={{}} use={use} />);
    expect(screen.getByTestId("engine-use").textContent).toContain("Memory 17 MB of 8 GB");
    rerender(<EngineBar overview={overview({})} actions={{}} use={{ ...use, memory_mb: 2150 }} />);
    expect(screen.getByTestId("engine-use").textContent).toContain("Memory 2.1 of 8 GB");
  });

  it("reads the overview's own vm: running with two containers, no machine size", () => {
    render(<EngineBar overview={{ os: "windows", vm: { state: "running", running: ["uiweb-1", "web-1"] } }} actions={{}} />);
    expect(screen.getByTestId("vm-state").textContent).toBe("running · 2 containers");
  });

  it("Stop names what it stops", async () => {
    const stop = vi.fn().mockResolvedValue({ ok: true, generation: 2 });
    render(<EngineBar overview={overview({ running: ["web-1", "db-1"] })} actions={{ stop }} />);
    fireEvent.click(screen.getByRole("button", { name: "Stop" }));
    const dialog = screen.getByRole("alertdialog", { name: "Stop the sandbox VM?" });
    expect(dialog.textContent).toContain("This stops 2 running containers");
    expect(dialog.textContent).toContain("web-1");
    expect(dialog.textContent).toContain("db-1");
    expect(stop).not.toHaveBeenCalled();
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Stop the VM" }));
    });
    expect(stop).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("alertdialog")).toBeNull();
  });

  it("removes the VM only after its own confirm and shows a refusal", async () => {
    const removeVm = vi.fn().mockResolvedValue({ ok: false, code: "busy", error: "A stack is still running.", fix: "Stop it first." });
    render(<EngineBar overview={overview({ state: "stopped" })} actions={{ removeVm, start: vi.fn() }} />);
    fireEvent.click(screen.getByRole("button", { name: "Remove the sandbox VM…" }));
    expect(screen.getByRole("alertdialog", { name: "Remove the sandbox VM?" }).textContent).toContain("1.2 GB");
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(removeVm).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Remove the sandbox VM…" }));
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Remove the VM" }));
    });
    expect(removeVm).toHaveBeenCalledTimes(1);
    expect(screen.getByRole("alert").textContent).toBe("A stack is still running. Stop it first.");
  });

  it("never starts the machine by itself; stopped shows last known sizes and Start", () => {
    const start = vi.fn();
    render(<EngineBar overview={overview({ state: "stopped" })} actions={{ start }} />);
    expect(start).not.toHaveBeenCalled();
    expect(screen.getByTestId("vm-state").textContent).toBe("stopped");
    expect(screen.getByTestId("vm-sizes").textContent).toContain("(last known)");
    fireEvent.click(screen.getByRole("button", { name: "Start" }));
    expect(start).toHaveBeenCalledTimes(1);
  });

  it("says after a start which containers don't run", async () => {
    const note = "Not running now: shop/cache, lonely. They ended in the last 10 minutes, with the sandbox VM or before it. Start them when you need them.";
    const start = vi.fn().mockResolvedValue({ ok: true, started_again: [], still_stopped: ["shop/cache", "lonely"], note });
    render(<EngineBar overview={overview({ state: "stopped" })} actions={{ start }} />);
    fireEvent.click(screen.getByRole("button", { name: "Start" }));
    expect((await screen.findByText(note)).getAttribute("role")).toBe("status");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("a start that is still on its way is a note, never an error, and goes once the VM runs", async () => {
    const said = "Setting up the sandbox VM (first time, a few minutes). Try again shortly.";
    const start = vi.fn().mockResolvedValue({ ok: false, code: "setting_up", error: said });
    const { rerender } = render(<EngineBar overview={overview({ state: "stopped" })} actions={{ start }} />);
    fireEvent.click(screen.getByRole("button", { name: "Start" }));
    expect((await screen.findByText(said)).getAttribute("role")).toBe("status");
    expect(screen.queryByRole("alert")).toBeNull();
    rerender(<EngineBar overview={overview({ state: "running" })} actions={{ start }} />);
    expect(screen.queryByText(said)).toBeNull();
  });

  it("a VM that was never set up can be started from the bar, on Linux nothing is offered", async () => {
    const said = "Setting up the sandbox VM (first time, a few minutes). Try again shortly.";
    const start = vi.fn().mockResolvedValue({ ok: false, code: "setting_up", error: said });
    const { rerender } = render(<EngineBar overview={overview(null)} actions={{ start }} />);
    expect(screen.getByTestId("vm-state").textContent).toBe("not set up");
    expect(start).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Start" }));
    expect((await screen.findByText(said)).getAttribute("role")).toBe("status");
    expect(start).toHaveBeenCalledTimes(1);
    rerender(<EngineBar overview={overview(null, "linux")} actions={{ start }} />);
    expect(screen.queryByRole("button", { name: "Start" })).toBeNull();
  });

  it("offers Turn on WSL for the WSL reason", () => {
    const turnOnWsl = vi.fn().mockResolvedValue({ ok: true });
    const { rerender } = render(
      <EngineBar
        overview={overview({ state: "unavailable", reason: "WSL is off", reason_code: "wsl_off" })}
        actions={{ turnOnWsl }}
      />,
    );
    expect(screen.getByTestId("vm-state").textContent).toBe("can't run: WSL is off");
    fireEvent.click(screen.getByRole("button", { name: "Turn on WSL" }));
    expect(turnOnWsl).toHaveBeenCalledTimes(1);
    rerender(
      <EngineBar
        overview={overview({ state: "unavailable", reason: "Virtualization is off in the BIOS", reason_code: "virtualization_off" })}
        actions={{ turnOnWsl }}
      />,
    );
    expect(screen.queryByRole("button", { name: "Turn on WSL" })).toBeNull();
  });

  it("a VM that gives no answer says so, and Stop and start asks, then does both in order", async () => {
    const calls: string[] = [];
    const stop = vi.fn(async () => void calls.push("stop"));
    const start = vi.fn(async () => void calls.push("start"));
    render(
      <EngineBar
        overview={overview({ state: "running", running: ["web"] })}
        actions={{ start, stop }}
        health={{ state: "not_responding", text: "Ducky's Linux VM is on but gives no answer.", fix: "Stop it and start it again." }}
      />,
    );
    expect(screen.getByText(/gives no answer\. Stop it and start it again\./)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Stop and start" }));
    expect(stop).not.toHaveBeenCalled();
    fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Stop and start" }));
    await waitFor(() => expect(calls).toEqual(["stop", "start"]));
  });

  it("a refused stop starts nothing and shows why", async () => {
    const start = vi.fn();
    render(
      <EngineBar overview={overview({ state: "running" })} health={{ state: "not_responding" }}
        actions={{ start, stop: async () => ({ ok: false, error: "The VM is being updated." }) }} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Stop and start" }));
    fireEvent.click(within(screen.getByRole("alertdialog")).getByRole("button", { name: "Stop and start" }));
    expect((await screen.findByRole("alert")).textContent).toContain("The VM is being updated.");
    expect(start).not.toHaveBeenCalled();
  });

  it("stops a VM on Linux too, without the buttons only Windows and macOS have", () => {
    render(<EngineBar overview={overview({ state: "running" }, "linux")} actions={{ start: vi.fn(), stop: vi.fn(), removeVm: vi.fn() }} />);
    expect(screen.getAllByRole("button").map((b) => b.textContent)).toEqual(["Stop"]);
  });

  it("hides VM buttons on Linux", () => {
    render(
      <EngineBar
        overview={overview(null, "linux")}
        actions={{ start: vi.fn(), stop: vi.fn(), removeVm: vi.fn(), turnOnWsl: vi.fn() }}
      />,
    );
    expect(screen.queryByRole("button")).toBeNull();
    expect(screen.queryByTestId("vm-state")).toBeNull();
    expect(screen.getByTestId("vm-sizes").textContent).toBe("images 2.2 GB");
    expect(screen.getByTestId("sandbox-total").textContent).toBe("sandboxes 640 MB");
  });

  it("shows setup progress", () => {
    render(
      <EngineBar
        overview={overview({ state: "setting_up", setup_step: "building the sandbox image", setup_percent: 40 })}
        actions={{ removeVm: vi.fn(), stop: vi.fn() }}
      />,
    );
    expect(screen.getByTestId("vm-state").textContent).toBe("setting up: building the sandbox image");
    const bar = screen.getByLabelText("Setting up: building the sandbox image") as HTMLProgressElement;
    expect(bar.value).toBe(40);
    expect(screen.queryByRole("button", { name: "Remove the sandbox VM…" })).toBeNull();
  });

  it("offers recovery and preserves the old store on migration failure", async () => {
    const recover = vi.fn().mockResolvedValue({ ok: true });
    render(
      <EngineBar
        overview={overview({
          state: "running",
          upgrade: { state: "failed", from_version: "5.2.1", to_version: "5.3.0", detail: "podman info did not answer" },
        })}
        actions={{ recover }}
      />,
    );
    const status = screen.getByRole("status");
    expect(status.textContent).toContain("Update to 5.3.0 failed: podman info did not answer");
    expect(status.textContent).toContain("Ducky kept engine 5.2.1 and its data");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Recover" }));
    });
    expect(recover).toHaveBeenCalledTimes(1);
  });

  it("guards a migration behind a confirm and says an update waits while work runs", async () => {
    const migrate = vi.fn().mockResolvedValue({ ok: true });
    const { rerender } = render(
      <EngineBar
        overview={overview({ upgrade: { state: "migration_offered", from_version: "5.2.1", to_version: "6.0.0" } })}
        actions={{ migrate }}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Migrate…" }));
    expect(screen.getByRole("alertdialog").textContent).toContain("Engine 5.2.1 and its data stay");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Migrate" }));
    });
    expect(migrate).toHaveBeenCalledTimes(1);
    rerender(
      <EngineBar
        overview={overview({ upgrade: { state: "waiting", from_version: "5.2.1", to_version: "5.3.0", detail: "a stack runs" } })}
        actions={{}}
      />,
    );
    expect(screen.getByRole("status").textContent).toContain("waits until nothing runs in the machine (a stack runs)");
  });

  const WAITING = { state: "waiting", from_version: "6.2.1", to_version: "6.3.0", detail: "2 containers run" } as const;

  it("a waiting update names the containers to stop and keeps Migrate off until they are", () => {
    const migrate = vi.fn();
    const { rerender } = render(
      <EngineBar overview={overview({ running: ["web", "db"], upgrade: WAITING })} actions={{ migrate }} />,
    );
    expect(screen.getByRole("status").textContent).toContain("Engine 6.3.0 is ready. Stop 2 containers to migrate: web, db.");
    expect((screen.getByRole("button", { name: "Migrate…" }) as HTMLButtonElement).disabled).toBe(true);
    rerender(<EngineBar overview={overview({ running: [], upgrade: WAITING })} actions={{ migrate }} />);
    expect((screen.getByRole("button", { name: "Migrate…" }) as HTMLButtonElement).disabled).toBe(false);
    expect(migrate).not.toHaveBeenCalled();
  });

  it("shows the update while Migrate runs, then a refusal with its fix", async () => {
    let answer: (r: unknown) => void = () => {};
    const migrate = vi.fn(() => new Promise<unknown>((resolve) => (answer = resolve)));
    render(<EngineBar overview={overview({ upgrade: WAITING })} actions={{ migrate }} />);
    fireEvent.click(screen.getByRole("button", { name: "Migrate…" }));
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Migrate" }));
    });
    const status = screen.getByRole("status");
    expect(status.getAttribute("data-upgrade")).toBe("upgrading");
    expect(status.textContent).toContain("Updating the engine 6.2.1 → 6.3.0");
    expect(screen.queryByRole("button", { name: "Migrate…" })).toBeNull();
    await act(async () => {
      answer({ ok: false, error: "web still runs.", fix: "Stop web first." });
    });
    expect(screen.getByRole("alert").textContent).toBe("web still runs. Stop web first.");
    expect(screen.getByRole("status").getAttribute("data-upgrade")).toBe("waiting");
  });

  it("a failed update shows the kept version and can be tried again", async () => {
    const migrate = vi.fn().mockResolvedValue({ ok: true });
    render(<EngineBar overview={overview({ upgrade: { ...WAITING, state: "failed", detail: "exit 125" } })} actions={{ migrate }} />);
    expect(screen.getByRole("status").textContent).toContain("Ducky kept engine 6.2.1 and its data");
    fireEvent.click(screen.getByRole("button", { name: "Try again…" }));
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Migrate" }));
    });
    expect(migrate).toHaveBeenCalledTimes(1);
  });
});

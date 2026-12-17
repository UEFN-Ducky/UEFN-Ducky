/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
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
});

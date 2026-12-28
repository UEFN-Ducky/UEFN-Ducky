/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { CheckDialog, WslCeiling, checkText, clampToCeiling, type CheckApi, type CheckLine } from "./CheckDialog";
import { EngineBar } from "./EngineBar";

afterEach(cleanup);

const QUICK: CheckLine[] = [
  { id: "walls", ok: true, text: "walls ok" },
  { id: "files", ok: true, text: "files ok" },
  { id: "local", ok: true, text: "local ok" },
  { id: "limits", ok: true, text: "limits: held by Windows" },
];

function fakeApi(batches: CheckLine[][]): CheckApi & { start: ReturnType<typeof vi.fn>; result: ReturnType<typeof vi.fn> } {
  let i = 0;
  return {
    start: vi.fn().mockResolvedValue({ ok: true, generation: 1, id: "chk-1" }),
    result: vi.fn().mockImplementation(async () => {
      const lines = batches[Math.min(i, batches.length - 1)];
      i += 1;
      return { ok: true, generation: 1, lines, done: i >= batches.length };
    }),
  };
}

describe("CheckDialog", () => {
  it("runs a quick check and lists its lines", async () => {
    const api = fakeApi([QUICK.slice(0, 2), QUICK]);
    render(<CheckDialog api={api} onClose={vi.fn()} pollMs={0} />);
    fireEvent.click(screen.getByRole("button", { name: "Quick check" }));
    expect(await screen.findByText("All 4 passed.")).toBeTruthy();
    expect(api.start).toHaveBeenCalledWith("quick");
    expect(api.result).toHaveBeenCalledWith("chk-1");
    expect(api.result).toHaveBeenCalledTimes(2);
    const list = screen.getByRole("list", { name: "Check results" });
    expect(within(list).getAllByRole("listitem").map((li) => li.textContent)).toEqual([
      "✓Wallswalls ok",
      "✓Your filesfiles ok",
      "✓This PClocal ok",
      "✓Limitslimits: held by Windows",
    ]);
  });

  it("shows what is still to come while it runs", async () => {
    let next: (v: { lines: CheckLine[]; done: boolean }) => void = () => {};
    const api = { start: vi.fn(async () => ({ id: "chk-1" })), result: vi.fn(() => new Promise<{ lines: CheckLine[]; done: boolean }>((r) => (next = r))) };
    render(<CheckDialog api={api} onClose={vi.fn()} pollMs={0} />);
    fireEvent.click(screen.getByRole("button", { name: "Full check" }));
    await waitFor(() => expect(api.result).toHaveBeenCalledTimes(1));
    next({ lines: QUICK.slice(0, 3), done: false });
    expect(await screen.findByText("3 of 9 done")).toBeTruthy();
    const waiting = [...document.querySelectorAll("li[data-wait]")].map((li) => li.textContent);
    expect(waiting).toEqual(["◌Limitschecking…", "·Linux VMwaiting", "·Docker imagewaiting", "·Memory capwaiting", "·Stackwaiting", "·Kubernetes filewaiting"]);
  });

  it("shows a failed line with its fix", async () => {
    const lines: CheckLine[] = [
      QUICK[0],
      { id: "local", ok: false, text: "local: a server on 127.0.0.1 answered", fix: "Turn on Ducky's Linux VM walls in Settings." },
    ];
    render(<CheckDialog api={fakeApi([lines])} onClose={vi.fn()} pollMs={0} />);
    fireEvent.click(screen.getByRole("button", { name: "Quick check" }));
    expect(await screen.findByText("1 of 2 failed.")).toBeTruthy();
    const bad = document.querySelector('li[data-line="local"]') as HTMLElement;
    expect(bad.dataset.ok).toBe("false");
    expect(within(bad).getByLabelText("failed")).toBeTruthy();
    expect(within(bad).getByText("Turn on Ducky's Linux VM walls in Settings.")).toBeTruthy();
  });

  it("turns a fixed line green", async () => {
    const old: CheckLine = { id: "wsl", ok: false, text: "WSL is too old", fix: "Update WSL. Windows asks for an administrator first.", repair: { id: "update_wsl", admin: true } };
    let repaired = false;
    const api = {
      start: vi.fn(async (mode: string) => {
        if (mode.startsWith("fix:")) repaired = true;
        return { id: mode };
      }),
      result: vi.fn(async (id: string) => {
        if (id.startsWith("fix:")) return { lines: [{ id: "update_wsl", ok: true, text: "WSL is updated" }], done: true };
        return { lines: [...QUICK, repaired ? { id: "wsl", ok: true, text: "WSL is up to date" } : old], done: true };
      }),
    };
    render(<CheckDialog api={api} onClose={vi.fn()} pollMs={0} />);
    fireEvent.click(screen.getByRole("button", { name: "Quick check" }));
    expect(await screen.findByText("1 of 5 failed.")).toBeTruthy();
    const button = screen.getByRole("button", { name: "Fix WSL" });
    // It says what comes before Windows asks.
    expect(button.textContent).toBe("Fix (asks for an administrator)");
    fireEvent.click(button);
    expect(await screen.findByText("All 5 passed.")).toBeTruthy();
    expect(api.start.mock.calls.map(([mode]) => mode)).toEqual(["quick", "fix:update_wsl", "quick"]);
    expect((document.querySelector('li[data-line="wsl"]') as HTMLElement).dataset.ok).toBe("true");
    expect(await screen.findByText("Fixed: WSL is updated.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Fix WSL" })).toBeNull();
  });

  it("keeps the lines and says why when a fix fails", async () => {
    const old: CheckLine = { id: "clock", ok: false, text: "the Linux VM's clock is 7 h behind", fix: "Set it.", repair: { id: "clock", admin: false } };
    const api = {
      start: vi.fn(async (mode: string) => ({ id: mode })),
      result: vi.fn(async (id: string) =>
        id === "fix:clock"
          ? { lines: [{ id: "clock", ok: false, text: "The clock could not be set.", fix: "Stop and start the VM." }], done: true }
          : { lines: [old], done: true },
      ),
    };
    render(<CheckDialog api={api} onClose={vi.fn()} pollMs={0} />);
    fireEvent.click(screen.getByRole("button", { name: "Quick check" }));
    fireEvent.click(await screen.findByRole("button", { name: "Fix Clock" }));
    expect((await screen.findByRole("alert")).textContent).toBe("The clock could not be set. Stop and start the VM.");
    expect(api.start).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("button", { name: "Fix Clock" })).toBeTruthy();
  });

  it("opens the resets and comes back", async () => {
    const reset = { preview: vi.fn(async () => ({ ok: false as const, error: "Not now." })), run: vi.fn(), exportVolume: vi.fn() };
    render(<CheckDialog api={fakeApi([QUICK])} onClose={vi.fn()} pollMs={0} reset={reset} />);
    fireEvent.click(screen.getByRole("button", { name: "Reset…" }));
    expect(screen.getByRole("dialog", { name: "Reset the sandbox" })).toBeTruthy();
    expect((await screen.findByRole("alert")).textContent).toBe("Not now.");
    expect(reset.run).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(screen.getByRole("dialog", { name: "Check this PC" })).toBeTruthy();
  });

  it("runs a full check with a real cluster when ticked", async () => {
    const api = fakeApi([QUICK]);
    render(<CheckDialog api={api} onClose={vi.fn()} pollMs={0} />);
    fireEvent.click(screen.getByRole("checkbox", { name: "also a real cluster" }));
    fireEvent.click(screen.getByRole("button", { name: "Full check" }));
    await screen.findByText("All 4 passed.");
    expect(api.start).toHaveBeenCalledWith("cluster");
  });

  it("copies the results as text", async () => {
    const copy = vi.fn().mockResolvedValue(undefined);
    const lines: CheckLine[] = [QUICK[0], { id: "cap", ok: false, text: "cap not held", fix: "Update WSL." }];
    render(<CheckDialog api={fakeApi([lines])} onClose={vi.fn()} pollMs={0} copy={copy} />);
    fireEvent.click(screen.getByRole("button", { name: "Quick check" }));
    await screen.findByText("1 of 2 failed.");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Copy results" }));
    });
    expect(copy).toHaveBeenCalledWith("ok   walls ok\nFAIL cap not held (fix: Update WSL.)");
    expect(screen.getByRole("button", { name: "Copied" })).toBeTruthy();
    expect(checkText([])).toBe("");
  });

  it("shows a refused check", async () => {
    const api: CheckApi = {
      start: vi.fn().mockResolvedValue({ ok: false, code: "busy", error: "A check is already running." }),
      result: vi.fn(),
    };
    render(<CheckDialog api={api} onClose={vi.fn()} pollMs={0} />);
    fireEvent.click(screen.getByRole("button", { name: "Quick check" }));
    expect((await screen.findByRole("alert")).textContent).toBe("A check is already running.");
    expect(api.result).not.toHaveBeenCalled();
  });

  it("shows Windows' ceiling and opens WSL Settings", async () => {
    const openWslSettings = vi.fn().mockResolvedValue({ ok: true });
    render(
      <CheckDialog api={fakeApi([QUICK])} onClose={vi.fn()} wsl={{ totalGb: 16, caps: "total", openWslSettings }} />,
    );
    expect(screen.getByText("Windows lets Linux use up to 16 GB on this PC.")).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Open WSL Settings" }));
    });
    expect(openWslSettings).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("wslconfig-lines")).toBeNull();
  });

  it("shows the two .wslconfig lines when WSL Settings isn't there", async () => {
    const openWslSettings = vi.fn().mockResolvedValue({ ok: false, code: "not_found", error: "wslsettings.exe not found" });
    render(<WslCeiling totalGb={16} openWslSettings={openWslSettings} />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Open WSL Settings" }));
    });
    expect(screen.getByTestId("wslconfig-lines").textContent).toBe("[wsl2]\nmemory=16GB");
  });

  it("offers Update WSL only below total", async () => {
    const updateWsl = vi.fn().mockResolvedValue({ ok: true });
    const onReread = vi.fn();
    const why = "Windows can hold these limits itself after a WSL update.";
    const { rerender } = render(<WslCeiling totalGb={16} caps="total" updateWsl={updateWsl} onReread={onReread} />);
    expect(screen.queryByRole("button", { name: "Update WSL" })).toBeNull();
    rerender(<WslCeiling totalGb={16} caps="watched" capsWhy={why} updateWsl={updateWsl} onReread={onReread} />);
    expect(screen.getByText(why)).toBeTruthy();
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Update WSL" }));
    });
    expect(updateWsl).toHaveBeenCalledTimes(1);
    expect(onReread).toHaveBeenCalledTimes(1);
  });

  it("says Windows didn't get permission when the prompt is declined", async () => {
    const updateWsl = vi.fn().mockResolvedValue({ ok: false, code: "forbidden", error: "declined" });
    const onReread = vi.fn();
    render(<WslCeiling totalGb={16} caps="each" updateWsl={updateWsl} onReread={onReread} />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Update WSL" }));
    });
    expect(screen.getByRole("status").textContent).toBe("Windows didn't get permission.");
    expect(onReread).not.toHaveBeenCalled();
  });

  it("shows a budget above the ceiling clamped", () => {
    expect(clampToCeiling(24, 16)).toEqual({ gb: 16, clamped: true });
    expect(clampToCeiling(8, 16)).toEqual({ gb: 8, clamped: false });
    render(<WslCeiling totalGb={16} budgetGb={24} />);
    expect(screen.getByTestId("budget-clamped").textContent).toBe(
      "Budget 16 GB (asked 24 GB): Windows lets Linux use up to 16 GB on this PC.",
    );
  });

  it("opens from the engine bar and shows the ceiling only on Windows", () => {
    const api = fakeApi([QUICK]);
    const wsl = { totalGb: 16 };
    const { rerender } = render(
      <EngineBar overview={{ os: "windows", vm: { state: "stopped" } }} actions={{}} checks={api} wsl={wsl} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Check this PC" }));
    const dialog = screen.getByRole("dialog", { name: "Check this PC" });
    expect(within(dialog).getByText("Windows lets Linux use up to 16 GB on this PC.")).toBeTruthy();
    expect(api.start).not.toHaveBeenCalled();
    fireEvent.click(within(dialog).getByRole("button", { name: "Close" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    rerender(<EngineBar overview={{ os: "linux", vm: null }} actions={{}} checks={api} wsl={wsl} />);
    fireEvent.click(screen.getByRole("button", { name: "Check this PC" }));
    expect(screen.queryByText("Windows lets Linux use up to 16 GB on this PC.")).toBeNull();
  });
});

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

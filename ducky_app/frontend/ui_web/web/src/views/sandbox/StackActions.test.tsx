/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { ConfirmModalProvider } from "../../contexts/ConfirmModalContext";
import StackActions, { type ClockJob, type StackActionsApi, type StackJobsAnswer, type StackRun } from "./StackActions";

beforeEach(() => void vi.useFakeTimers());
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

const flush = (ms = 0) => act(async () => void (await vi.advanceTimersByTimeAsync(ms)));
const JOB: ClockJob = { name: "import", when: "every day 03:00", command: "npm run import", scheduled: true, manual: true, on: false, changed: false, running: false, next: null, last: { at: 1, state: "done", exit_code: 0, seconds: 12, error: "" } };
const list = (job: Partial<ClockJob> = {}): StackJobsAnswer => ({
  ok: true,
  services: [
    { name: "api", copies: 1, memory_mb: 512, fixed_port: "8080" },
    { name: "worker", copies: 1, memory_mb: 512, fixed_port: null },
  ],
  jobs: [{ ...JOB, ...job }],
});
const running: StackRun = { id: "r1", service: "api", command: "npm run migrate", state: "running" };

/** `answers` by action; what isn't named lists. */
function fake(answers: Record<string, StackJobsAnswer> = {}) {
  return {
    job: vi.fn<StackActionsApi["job"]>(async () => ({ ok: true, run: running })),
    jobs: vi.fn<StackActionsApi["jobs"]>(async (action) => answers[action] ?? answers.list ?? list()),
    scale: vi.fn<StackActionsApi["scale"]>(async () => ({ ok: true })),
  };
}
async function show(api: StackActionsApi) {
  render(
    <ConfirmModalProvider>
      <StackActions api={api} project="shop" chatId="c1" />
    </ConfirmModalProvider>,
  );
  await flush();
}
const button = (name: string | RegExp) => screen.getByRole("button", { name }) as HTMLButtonElement;
const start = async (command: string) => {
  fireEvent.change(screen.getByLabelText(/^Command/), { target: { value: command } });
  fireEvent.click(button("Run"));
  await flush();
};

describe("StackActions", () => {
  it("shows the code of a failed job", async () => {
    const api = fake({ result: { ok: true, run: { ...running, state: "failed", exit_code: 3, output: "no table\n", lines: 1, seconds: 2 } } });
    await show(api);
    expect(button("Run").disabled).toBe(true);
    await start("npm run migrate");
    expect(api.job).toHaveBeenCalledWith("shop", "api", "npm run migrate", "c1");
    expect(screen.getByRole("status").textContent).toContain("running…");
    await flush(1000);
    expect(api.jobs).toHaveBeenCalledWith("result", "shop", "r1", "c1");
    expect(screen.getByRole("status").textContent).toContain("api: npm run migrate → exit 3, 2 s, 1 lines");
    expect(screen.getByLabelText("Output").textContent).toBe("no table\n");
    expect(screen.queryByRole("button", { name: "Cancel" })).toBeNull();
  });

  it("cancels the run it shows", async () => {
    const api = fake({ cancel: { ok: true, run: { ...running, state: "cancelling" } }, result: { ok: true, run: { ...running, state: "cancelled", seconds: 4 } } });
    await show(api);
    await start("sleep 60");
    fireEvent.click(button("Cancel"));
    await flush();
    expect(api.jobs).toHaveBeenCalledWith("cancel", "shop", "r1", "c1");
    expect(button("Cancelling…").disabled).toBe(true);
    await flush(1000);
    expect(screen.getByRole("status").textContent).toContain("cancelled, 4 s");
  });

  it("has no copies for a service with a fixed port, and says what more copies need", async () => {
    const api = fake();
    await show(api);
    expect((screen.getByLabelText("Copies of api") as HTMLSelectElement).disabled).toBe(true);
    expect(screen.getByText(/port 8080 of this PC/)).toBeTruthy();
    fireEvent.change(screen.getByLabelText("Copies of worker"), { target: { value: "3" } });
    await flush();
    expect(api.scale).toHaveBeenCalledWith("shop", "worker", 3, "c1");
    expect(screen.getByText("up to 1536 MB (512 MB each)")).toBeTruthy();
  });

  it("keeps the number when more copies are refused", async () => {
    const api = fake();
    api.scale.mockResolvedValueOnce({ ok: false, code: "invalid", error: "5 copies of worker may use 2560 MB.", fix: "Take fewer copies." });
    await show(api);
    fireEvent.change(screen.getByLabelText("Copies of worker"), { target: { value: "5" } });
    await flush();
    expect((screen.getByLabelText("Copies of worker") as HTMLSelectElement).value).toBe("1");
    expect(screen.getByRole("alert").textContent).toBe("5 copies of worker may use 2560 MB. Take fewer copies.");
  });

  it("asks before a job starts by itself, and again after its schedule changed", async () => {
    const api = fake({ on: list({ on: true, next: 1_800_000_000 }) });
    await show(api);
    expect(screen.getByText("import · every day 03:00 · last: exit 0, 12 s")).toBeTruthy();
    const flip = () => screen.getByRole("switch", { name: "Start import by itself" }) as HTMLInputElement;
    fireEvent.click(flip());
    await flush();
    fireEvent.click(button(/^Cancel/));
    await flush();
    expect(api.jobs).not.toHaveBeenCalledWith("on", "shop", "import", "c1");
    fireEvent.click(flip());
    await flush();
    fireEvent.click(button(/^Turn on/));
    await flush();
    expect(api.jobs).toHaveBeenCalledWith("on", "shop", "import", "c1");
    expect(flip().checked).toBe(true);
    expect(screen.getByText(/^next: /)).toBeTruthy();

    // The file has another time now: off, and the next yes is asked for again.
    api.jobs.mockImplementation(async () => list({ when: "every 5 minutes", changed: true }));
    await flush(15000);
    expect(flip().checked).toBe(false);
    expect(screen.getByText(/The file changed/)).toBeTruthy();
    fireEvent.click(flip());
    await flush();
    expect(screen.getByText(/import changed\. Turn it on again\?/)).toBeTruthy();
    expect(screen.getByText(/every 5 minutes: npm run import/)).toBeTruthy();
  });

  it("runs a job of the file now", async () => {
    const api = fake({ run: { ok: true, run: { ...running, service: "import", command: "", state: "done", exit_code: 0, lines: 12, seconds: 1 } } });
    await show(api);
    fireEvent.click(button("Run import now"));
    await flush();
    expect(api.jobs).toHaveBeenCalledWith("run", "shop", "import", "c1");
    expect(screen.getByRole("status").textContent).toContain("import → exit 0, 1 s, 12 lines");
  });

  it("writes the project as Kubernetes files and names what is still to do; no button without the call", async () => {
    const toKube = vi.fn<NonNullable<StackActionsApi["toKube"]>>(async () => ({
      ok: true, folder: "work/kubernetes-shop", files: ["app.yaml", "services.yaml"], placeholders: ["db POSTGRES_PASSWORD"], left_out: ["web: watch rules"],
    }));
    await show({ ...fake(), toKube });
    fireEvent.click(button("Make Kubernetes files"));
    await flush();
    expect(toKube).toHaveBeenCalledWith("shop", "c1");
    const made = screen.getByRole("status", { name: "Kubernetes files made" });
    expect(made.textContent).toContain("app.yaml, services.yaml in work/kubernetes-shop");
    expect(made.textContent).toContain("Put your own value in for: db POSTGRES_PASSWORD.");
    expect(screen.getByRole("list", { name: "Left out" }).textContent).toBe("web: watch rules");
    toKube.mockResolvedValueOnce({ ok: false, code: "not_found", error: "This chat has no stack 'shop'.", fix: "Start it first." });
    fireEvent.click(button("Make Kubernetes files"));
    await flush();
    expect(screen.getByRole("alert").textContent).toBe("This chat has no stack 'shop'. Start it first.");
    expect(screen.queryByRole("status", { name: "Kubernetes files made" })).toBeNull();
    cleanup();
    await show(fake());
    expect(screen.queryByRole("button", { name: "Make Kubernetes files" })).toBeNull();
  });

  it("is not shown on a Ducky that can't do it", async () => {
    await show(fake({ list: { ok: false, code: "unsupported", error: "Not here yet." } }));
    expect(screen.queryByText("Run a job")).toBeNull();
  });
});

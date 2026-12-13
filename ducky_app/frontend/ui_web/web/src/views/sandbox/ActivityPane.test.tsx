/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import ActivityPane, {
  ActivityApiError,
  mergeJobs,
  progressPercent,
  redact,
  suggestRecovery,
  type ActivityApi,
  type ActivityJob,
  type JobsReply,
  type TimelineReply,
} from "./ActivityPane";

afterEach(cleanup);

const NOW = 1_000_000;
const now = () => NOW;
const flush = () => act(async () => {});

function job(id: string, over: Partial<ActivityJob> = {}): ActivityJob {
  return { id, kind: "build", label: `Job ${id}`, phase: "active", queuedAt: NOW - 10_000, startedAt: NOW - 5_000, ...over };
}

function abortable<T>(signal: AbortSignal, p: Promise<T>): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const abort = () => {
      const e = new Error("aborted");
      e.name = "AbortError";
      reject(e);
    };
    if (signal.aborted) return abort();
    signal.addEventListener("abort", abort, { once: true });
    p.then(resolve, reject);
  });
}

/** Fake backend: `replies` feeds sandbox_jobs one reply (or error) per call; the last one repeats. */
function fakeApi(replies: Array<JobsReply | Error>, over: Partial<ActivityApi> = {}) {
  let i = 0;
  const api = {
    jobs: vi.fn((_s: AbortSignal) => {
      const r = replies[Math.min(i++, replies.length - 1)];
      return r instanceof Error ? Promise.reject(r) : Promise.resolve(structuredClone(r));
    }),
    cancel: vi.fn(async (_id: string, _s: AbortSignal) => {}),
    retry: vi.fn(async (id: string, _s: AbortSignal) => ({ jobId: `${id}-retry` })),
    timeline: vi.fn(
      async (jobId: string): Promise<TimelineReply> => ({ jobId, events: [], gaps: [] }),
    ),
    diagnosticPreview: vi.fn(async () => ({ text: "", versions: {}, reasonCodes: [], redactions: 0 })),
    checkPc: vi.fn(async () => ({ items: [] })),
    ...over,
  };
  return api as typeof api & ActivityApi;
}

function rows() {
  return screen.queryAllByRole("option");
}
function row(id: string) {
  const el = document.querySelector(`[data-job-id="${id}"][role="option"]`) as HTMLElement | null;
  if (!el) throw new Error(`no row ${id}`);
  return el;
}

describe("job strip", () => {
  it("shows queued, active and finished jobs with phase, elapsed, progress and service", async () => {
    const api = fakeApi([
      {
        jobs: [
          job("q", { phase: "queued", startedAt: undefined, service: "db" }),
          job("a", { progress: { done: 1, total: 4 }, service: "web" }),
          job("i", { kind: "pull" }),
          job("f", { phase: "finished", outcome: "ok", endedAt: NOW - 1000 }),
        ],
      },
    ]);
    render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    expect(rows().map((r) => r.dataset.jobId)).toEqual(["a", "i", "q", "f"]);
    expect(within(row("a")).getByLabelText("25%")).toBeTruthy();
    expect(within(row("i")).getByLabelText("In progress").hasAttribute("value")).toBe(false);
    expect(within(row("q")).getByTestId("job-phase").textContent).toBe("queued");
    expect(within(row("q")).getByTestId("job-elapsed").textContent).toBe("10s");
    expect(within(row("a")).getByText("web")).toBeTruthy();
    expect(progressPercent(job("x", { progress: { done: 3, total: 0 } }))).toBeNull();
  });

  it("after reopening, a pending build shows once", async () => {
    const reply = { jobs: [job("b1", { phase: "queued" })] };
    const api = fakeApi([reply, reply, reply]);
    const first = render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    first.unmount();
    render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    fireEvent.click(screen.getByText("Refresh"));
    await flush();
    expect(rows()).toHaveLength(1);
    expect(api.retry).not.toHaveBeenCalled();
  });
});

describe("reconnect", () => {
  it("backend interruption shows one message with a try count and keeps the last rows", async () => {
    const off = new ActivityApiError("offline", "Lost the connection to Ducky.");
    const api = fakeApi([{ jobs: [job("a")] }, off, off, { jobs: [job("a"), job("b")] }]);
    render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    fireEvent.click(screen.getByText("Refresh"));
    await flush();
    fireEvent.click(screen.getByText("Refresh"));
    await flush();
    expect(screen.getAllByTestId("activity-offline")).toHaveLength(1);
    expect(screen.getByTestId("activity-offline").textContent).toContain("2 tries");
    expect(rows()).toHaveLength(1);
    fireEvent.click(screen.getByText("Refresh"));
    await flush();
    expect(screen.queryByTestId("activity-offline")).toBeNull();
    expect(rows()).toHaveLength(2);
  });

  it("a partial reply keeps unseen jobs, greyed", async () => {
    const api = fakeApi([{ jobs: [job("a"), job("b")] }, { jobs: [job("a")], partial: true }]);
    render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    fireEvent.click(screen.getByText("Refresh"));
    await flush();
    expect(rows()).toHaveLength(2);
    expect(row("b").dataset.stale).toBe("true");
    expect(row("a").dataset.stale).toBeUndefined();
    expect(screen.getByTestId("activity-partial")).toBeTruthy();
    const full = mergeJobs(new Map([["b", job("b")]]), { jobs: [job("a")] });
    expect([...full.jobs.keys()]).toEqual(["a"]);
  });

  it("a dropped retry reply never launches twice", async () => {
    const failed = job("f", { phase: "finished", outcome: "failed", endedAt: NOW, retry: {} });
    const api = fakeApi([{ jobs: [failed] }, { jobs: [failed] }, { jobs: [failed, job("f2", { retryOf: "f" })] }], {
      retry: vi.fn(async () => {
        throw new ActivityApiError("offline", "reply lost");
      }),
    });
    render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    const button = within(row("f")).getByRole("button", { name: "Retry" });
    fireEvent.click(button);
    await flush();
    const after = within(row("f")).getByRole("button", { name: "Retrying…" }) as HTMLButtonElement;
    expect(after.disabled).toBe(true);
    fireEvent.click(after);
    await flush();
    fireEvent.click(screen.getByText("Refresh"));
    await flush();
    expect(rows()).toHaveLength(2);
    expect((within(row("f")).getByRole("button", { name: "Retrying…" }) as HTMLButtonElement).disabled).toBe(true);
    expect(api.retry).toHaveBeenCalledTimes(1);
  });

  it("an expired retry can't be pressed and a refused one says why", async () => {
    const expired = job("e", { phase: "finished", outcome: "failed", endedAt: NOW, retry: { expiresAt: NOW - 1 } });
    const live = job("l", { phase: "finished", outcome: "failed", endedAt: NOW, retry: { expiresAt: NOW + 60_000 } });
    const api = fakeApi([{ jobs: [expired, live] }], {
      retry: vi.fn(async () => {
        throw new ActivityApiError("retry_expired", "expired");
      }),
    });
    render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    const exp = within(row("e")).getByRole("button", { name: "Retry expired" }) as HTMLButtonElement;
    expect(exp.disabled).toBe(true);
    fireEvent.click(within(row("l")).getByRole("button", { name: "Retry" }));
    await flush();
    expect(screen.getByRole("alert").textContent).toContain("expired");
    // A refused retry (not a lost reply) can be pressed again.
    expect((within(row("l")).getByRole("button", { name: "Retry" }) as HTMLButtonElement).disabled).toBe(false);
  });
});

describe("cancel", () => {
  it("shows the pending cancel, sends it once and aborts on unmount", async () => {
    let release!: () => void;
    const signals: AbortSignal[] = [];
    const api = fakeApi([{ jobs: [job("a", { cancellable: true })] }], {
      cancel: vi.fn((_id: string, s: AbortSignal) => {
        signals.push(s);
        return abortable(s, new Promise<void>((r) => (release = r)));
      }),
    });
    const view = render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    fireEvent.click(within(row("a")).getByRole("button", { name: "Cancel" }));
    await flush();
    const pending = within(row("a")).getByRole("button", { name: "Cancelling…" }) as HTMLButtonElement;
    expect(pending.disabled).toBe(true);
    fireEvent.click(pending);
    expect(api.cancel).toHaveBeenCalledTimes(1);
    view.unmount();
    expect(signals[0].aborted).toBe(true);
    release();
  });

  it("a cancelled job is not a failure and offers no recovery", () => {
    const j = job("c", { phase: "finished", outcome: "cancelled" });
    expect(suggestRecovery(j)).toBe("");
  });
});

describe("selection and failure detail", () => {
  it("keeps the selection on the same job id across reorders and drops it when gone", async () => {
    const api = fakeApi([
      { jobs: [job("a"), job("b", { phase: "queued" })] },
      { jobs: [job("b"), job("a", { phase: "queued" })] },
      { jobs: [job("a")] },
    ]);
    render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    fireEvent.click(row("b"));
    await flush();
    fireEvent.click(screen.getByText("Refresh"));
    await flush();
    expect(rows()[0].dataset.jobId).toBe("b");
    expect(row("b").getAttribute("aria-selected")).toBe("true");
    expect(row("a").getAttribute("aria-selected")).toBe("false");
    expect(screen.getByTestId("job-detail").dataset.jobId).toBe("b");
    fireEvent.click(screen.getByText("Refresh"));
    await flush();
    expect(screen.queryByTestId("job-detail")).toBeNull();
    expect(row("a").getAttribute("aria-selected")).toBe("false");
  });

  it("tells OOM from an unknown exit", async () => {
    const oom = job("o", { phase: "finished", outcome: "oom", service: "api", reasonCode: "E_OOM", exitCode: 137 });
    const unk = job("u", { phase: "finished", outcome: "unknown_exit", exitCode: 1 });
    const api = fakeApi([{ jobs: [oom, unk] }]);
    render(<ActivityPane api={api} pollMs={0} now={now} initialJobId="o" />);
    await flush();
    expect(screen.getByTestId("detail-reason").textContent).toContain("Out of memory");
    expect(screen.getByTestId("detail-reason").textContent).toContain("E_OOM");
    expect(screen.getByTestId("detail-recovery").textContent).toContain("memory");
    expect(screen.getByTestId("detail-service").textContent).toBe("api");
    fireEvent.click(row("u"));
    await flush();
    expect(screen.getByTestId("detail-reason").textContent).toContain("Unknown exit");
    expect(screen.getByTestId("detail-recovery").textContent).not.toContain("memory");
    expect(screen.getByTestId("detail-recovery").textContent).toContain("exit 1");
  });

  it("links a build failure to its stage, logs and gaps, filtered by service and time", async () => {
    const failed = job("b", { phase: "finished", outcome: "failed", stage: "RUN npm ci", service: "web" });
    const timeline = vi.fn(
      async (jobId: string): Promise<TimelineReply> => ({
        jobId,
        events: [
          { at: NOW - 3000, kind: "stage", text: "step", stage: "RUN npm ci", service: "web" },
          { at: NOW - 1000, kind: "log", text: "token=abc123 failed", service: "db" },
        ],
        gaps: [{ from: NOW - 2500, to: NOW - 1500 }],
      }),
    );
    const api = fakeApi([{ jobs: [failed] }], { timeline });
    render(<ActivityPane api={api} pollMs={0} now={now} initialJobId="b" />);
    await flush();
    expect(screen.getByTestId("detail-stage").textContent).toBe("RUN npm ci");
    const items = within(screen.getByRole("list", { name: "Timeline" })).getAllByRole("listitem");
    expect(items.map((i) => i.dataset.testid ?? i.dataset.kind)).toEqual(["stage", "timeline-gap", "log"]);
    expect(items[2].textContent).not.toContain("abc123");
    fireEvent.change(screen.getByLabelText("Service"), { target: { value: "db" } });
    await flush();
    expect(timeline).toHaveBeenLastCalledWith("b", { service: "db" }, expect.anything());
    fireEvent.change(screen.getByLabelText("Time"), { target: { value: "5m" } });
    await flush();
    expect(timeline).toHaveBeenLastCalledWith("b", { service: "db", since: NOW - 300_000 }, expect.anything());
  });
});

describe("diagnostics", () => {
  it("redacts secrets, user folders and emails", () => {
    const r = redact("C:\\Users\\alice\\x token=s3cret me@example.com Bearer abc.def ghp_ABCDEFGH1234");
    expect(r.text).not.toMatch(/alice|s3cret|example\.com|abc\.def|ghp_/);
    expect(r.count).toBe(5);
  });

  it("copies only after a redacted preview with versions and reason codes, never uploads", async () => {
    const copy = vi.fn(async (_t: string) => {});
    const api = fakeApi([{ jobs: [] }], {
      diagnosticPreview: vi.fn(async () => ({
        text: "log at /home/bob/x password: hunter2",
        versions: { ducky: "1.2.600", engine: "wsl-2.3" },
        reasonCodes: ["E_OOM"],
        redactions: 1,
      })),
    });
    render(<ActivityPane api={api} pollMs={0} now={now} copy={copy} />);
    await flush();
    fireEvent.click(screen.getByText("Copy diagnostics…"));
    await flush();
    expect(copy).not.toHaveBeenCalled();
    const text = screen.getByTestId("diag-preview").textContent!;
    expect(text).toContain("ducky: 1.2.600");
    expect(text).toContain("E_OOM");
    expect(text).not.toMatch(/bob|hunter2/);
    expect(screen.getByRole("dialog").textContent).toContain("3 private items hidden");
    fireEvent.click(screen.getByRole("button", { name: "Copy" }));
    await flush();
    expect(copy).toHaveBeenCalledWith(text);
    expect(Object.keys(api).some((k) => /upload|send/i.test(k))).toBe(false);
  });

  it("Check this PC lists failures with their fix", async () => {
    const api = fakeApi([{ jobs: [] }], {
      checkPc: vi.fn(async () => ({
        items: [
          { id: "virt", ok: false, text: "Virtualization is off", fix: "Turn it on in the BIOS" },
          { id: "disk", ok: true, text: "Disk space" },
        ],
      })),
    });
    render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    fireEvent.click(screen.getByText("Check this PC"));
    await flush();
    const list = screen.getByRole("list", { name: "PC check" });
    expect(list.textContent).toContain("Turn it on in the BIOS");
  });
});

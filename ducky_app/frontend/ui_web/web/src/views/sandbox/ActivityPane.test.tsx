/** @vitest-environment jsdom */
import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import ActivityPane, {
  ActivityApiError,
  mergeJobs,
  progressPercent,
  redact,
  suggestRecovery,
  useNoticesFront,
  type ActivityApi,
  type ActivityJob,
  type Comparison,
  type JobsReply,
  type NoticesApi,
  type NoticesReply,
  type RecoveryApi,
  type RecoveryField,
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

describe("poll loop", () => {
  it("a refresh still waiting when polling stops starts no second loop", async () => {
    vi.useFakeTimers();
    try {
      let release!: (r: JobsReply) => void;
      let calls = 0;
      const api = fakeApi([{ jobs: [] }]);
      vi.mocked(api.jobs).mockImplementation(() => {
        calls++;
        return calls === 2 ? new Promise<JobsReply>((r) => (release = r)) : Promise.resolve({ jobs: [] });
      });
      const view = render(<ActivityPane api={api} pollMs={100} now={now} />);
      await act(async () => {
        await vi.advanceTimersByTimeAsync(100);
      });
      expect(calls).toBe(2);
      view.rerender(<ActivityPane api={api} pollMs={0} now={now} />);
      await act(async () => {
        release({ jobs: [] });
        await vi.advanceTimersByTimeAsync(1_000);
      });
      // Only the re-run's own refresh: the old loop must not reschedule itself.
      expect(calls).toBe(3);
    } finally {
      vi.useRealTimers();
    }
  });
});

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

describe("last healthy comparison", () => {
  const failedApi = job("x", { phase: "finished", outcome: "oom", service: "api" });
  const spec = (memory_mb: number) => ({ image: "shop/api:1", memory_mb, cpus: 1 });
  const changed: Comparison = {
    service: "api",
    verdict: "changed",
    reason: "out_of_memory",
    baseline: { at: "2026-12-13T10:00:00Z", seq: 3 },
    current: { at: "2026-12-13T11:00:00Z", seq: 9 },
    changes: [
      { field: "memory_mb", before: 512, after: 256, evidence: "correlation", link: { event_seq: 9 } },
      { field: "cpu_pct", before: 10, after: 90, evidence: "correlation", link: { metric: "cpu_pct", tool: "sandbox_stats" } },
      { field: "revision", before: "C:\\Users\\alice\\repo", after: "abc", evidence: "correlation", link: { event_seq: 9 } },
    ],
  };

  function recoveryApi(over: Partial<RecoveryApi> = {}): RecoveryApi {
    return {
      compare: vi.fn(async () => structuredClone(changed)),
      propose: vi.fn(async (service: string, field: RecoveryField) => ({
        service,
        preview: { id: 7, field, from: spec(256), to: spec(512) },
        writes: false as const,
      })),
      apply: vi.fn(async () => ({
        spec: spec(512),
        verdict: {
          verdict: "recovered" as const,
          before: { workload: "GET /health", ok: false, latency_ms: 0, memory_mb: 256 },
          after: { workload: "GET /health", ok: true, latency_ms: 40, memory_mb: 300 },
        },
      })),
      undo: vi.fn(async () => ({ spec: spec(256) })),
      ...over,
    };
  }

  async function open(recovery: RecoveryApi, onOpenLink?: (s: string, l: unknown) => void) {
    render(
      <ActivityPane
        api={fakeApi([{ jobs: [failedApi] }], { recovery })}
        pollMs={0}
        now={now}
        initialJobId="x"
        onOpenLink={onOpenLink}
      />,
    );
    await flush();
  }

  it("says when there is no baseline, apart from a healthy match", async () => {
    await open(recoveryApi({ compare: vi.fn(async () => ({ service: "api", verdict: "insufficient_evidence" as const, why: "x" })) }));
    expect(screen.getByTestId("baseline-none").textContent).toContain("No healthy run of api");
    expect(screen.queryByTestId("baseline-match")).toBeNull();
    cleanup();
    await open(recoveryApi({ compare: vi.fn(async () => ({ ...changed, verdict: "no_change" as const, changes: [] })) }));
    expect(screen.getByTestId("baseline-match")).toBeTruthy();
    expect(screen.queryByTestId("baseline-none")).toBeNull();
  });

  it("shows before/after with evidence labels, redacted values and links to the service", async () => {
    const onOpenLink = vi.fn();
    await open(recoveryApi(), onOpenLink);
    const table = screen.getByRole("table", { name: "Changes since last healthy run" });
    expect(table.textContent).toContain("512");
    expect(table.textContent).not.toContain("alice");
    expect(within(table).getAllByTestId("evidence").map((e) => e.textContent)).toEqual(["Correlated", "Correlated", "Correlated"]);
    fireEvent.click(within(table).getByText("Chart"));
    expect(onOpenLink).toHaveBeenCalledWith("api", { metric: "cpu_pct", tool: "sandbox_stats" });
  });

  it("marks partial diagnostics", async () => {
    await open(recoveryApi({ compare: vi.fn(async () => ({ ...changed, partial: true })) }));
    expect(screen.getByTestId("baseline").textContent).toContain("may be incomplete");
  });

  it("previews, applies, confirms the cap by the matched retry and undoes", async () => {
    const r = recoveryApi();
    await open(r);
    fireEvent.click(screen.getByText("Preview: return the limits"));
    await flush();
    expect(screen.getByTestId("recovery-preview").textContent).toContain("256 MB");
    expect(r.apply).not.toHaveBeenCalled();
    fireEvent.click(screen.getByText("Apply"));
    await flush();
    expect(r.apply).toHaveBeenCalledWith("api", 7, expect.anything());
    expect(screen.getByTestId("recovery-verdict").dataset.verdict).toBe("recovered");
    expect(screen.getByTestId("recovery-verdict").textContent).toContain("40 ms");
    const row = document.querySelector('[data-field="memory_mb"] [data-testid="evidence"]')!;
    expect(row.textContent).toBe("Confirmed by retry");
    fireEvent.click(screen.getByText("Undo"));
    await flush();
    expect(r.undo).toHaveBeenCalledTimes(1);
    expect(screen.queryByText("Undo")).toBeNull();
    expect(screen.queryByTestId("recovery-verdict")).toBeNull();
  });

  it("rejects a stale preview and drops it", async () => {
    await open(
      recoveryApi({
        apply: vi.fn(async () => {
          throw new Error("stale_preview: the service changed since the preview; make a new one.");
        }),
      }),
    );
    fireEvent.click(screen.getByText("Preview: return the limits"));
    await flush();
    fireEvent.click(screen.getByText("Apply"));
    await flush();
    expect(screen.queryByTestId("recovery-preview")).toBeNull();
    expect(screen.getByRole("alert").textContent).toContain("changed since this preview");
    expect(screen.getByText("Preview: return the limits")).toBeTruthy();
  });

  it("shows still failing and keeps undo when undo is refused", async () => {
    const r = recoveryApi({
      apply: vi.fn(async () => ({
        spec: spec(512),
        verdict: {
          verdict: "still_failing" as const,
          before: { workload: "w", ok: false, latency_ms: 0, memory_mb: 256 },
          after: { workload: "w", ok: false, latency_ms: 0, memory_mb: 512 },
        },
      })),
      undo: vi.fn(async () => {
        throw new ActivityApiError("failed", "Budget is full");
      }),
    });
    await open(r);
    fireEvent.click(screen.getByText("Preview: return the limits"));
    await flush();
    fireEvent.click(screen.getByText("Apply"));
    await flush();
    expect(screen.getByTestId("recovery-verdict").dataset.verdict).toBe("still_failing");
    expect(document.querySelector('[data-field="memory_mb"] [data-testid="evidence"]')!.textContent).toBe("Correlated");
    fireEvent.click(screen.getByText("Undo"));
    await flush();
    expect(screen.getByRole("alert").textContent).toContain("Budget is full");
    expect(screen.getByText("Undo")).toBeTruthy();
  });
});

describe("notices", () => {
  const reply = (over: Partial<NoticesReply> = {}): NoticesReply => ({
    notices: [
      { id: 2, row: "worker", kind: "crash", text: "worker keeps crashing: 6 times in 10 minutes, exit 1", error: true, count: 6, at_ms: NOW - 60_000, job: "" },
      { id: 1, row: "api", kind: "build", text: "Build api failed at line 12", error: true, count: 1, at_ms: NOW - 120_000, job: "b7" },
    ],
    switches: [
      { id: "build", label: "Builds", on: true },
      { id: "pull", label: "Image downloads", on: false },
    ],
    ...over,
  });
  function noticesApi(over: Partial<NoticesApi> = {}): NoticesApi {
    return {
      list: vi.fn(async () => reply()),
      set: vi.fn(async (id: string, on: boolean) => reply({ switches: reply().switches.map((s) => (s.id === id ? { ...s, on } : s)) })),
      clear: vi.fn(async () => reply({ notices: [] })),
      front: vi.fn(async () => ({ ok: true })),
      ...over,
    };
  }
  async function open(notices: NoticesApi) {
    render(<ActivityPane api={fakeApi([{ jobs: [job("b7", { phase: "finished", outcome: "failed" })] }], { notices })} pollMs={0} now={now} />);
    await flush();
  }

  it("lists them with their count, and a click opens the job", async () => {
    await open(noticesApi());
    const list = screen.getByRole("list", { name: "Notices" });
    expect(within(list).getAllByRole("listitem")[0].textContent).toContain("6 times · 1m 0s ago");
    fireEvent.click(within(list).getByRole("button", { name: "Build api failed at line 12" }));
    await flush();
    expect(screen.getByTestId("job-detail").dataset.jobId).toBe("b7");
  });

  it("each kind has its switch; a save that fails keeps the old state and says so", async () => {
    const api = noticesApi();
    await open(api);
    const builds = () => screen.getByLabelText("Builds") as HTMLInputElement;
    expect([builds().checked, (screen.getByLabelText("Image downloads") as HTMLInputElement).checked]).toEqual([true, false]);
    fireEvent.click(builds());
    await flush();
    expect(api.set).toHaveBeenCalledWith("build", false);
    expect(builds().checked).toBe(false);
    cleanup();
    await open(noticesApi({ set: vi.fn(async () => Promise.reject(new Error("The switch could not be saved"))) }));
    fireEvent.click(builds());
    await flush();
    expect(builds().checked).toBe(true);
    expect(screen.getByRole("alert").textContent).toContain("could not be saved");
  });

  it("the tab says it is in front while it is shown, and that it left", async () => {
    const api = noticesApi();
    function Tab() {
      useNoticesFront(api);
      return null;
    }
    const view = render(<Tab />);
    await flush();
    expect(api.front).toHaveBeenLastCalledWith(true);
    view.unmount();
    expect(api.front).toHaveBeenLastCalledWith(false);
  });
});

describe("diagnostics", () => {
  it("saves only the ticked parts, and a closed dialog keeps the choice", async () => {
    const save = vi.fn<NonNullable<ActivityApi["saveDiagnostics"]>>(async () => ({ saved: false }));
    const api = fakeApi([{ jobs: [] }], {
      diagnosticParts: vi.fn(async () => [
        { id: "versions", label: "Versions", file: "versions.json", bytes: 90 },
        { id: "events", label: "The last events", file: "events.json", bytes: 20_480 },
      ]),
      saveDiagnostics: save,
    });
    render(<ActivityPane api={api} pollMs={0} now={now} />);
    await flush();
    fireEvent.click(screen.getByText("Save diagnostics…"));
    await flush();
    const dialog = screen.getByRole("dialog", { name: "Save diagnostics" });
    expect(dialog.textContent).toContain("20 KB");
    expect(save).not.toHaveBeenCalled();
    fireEvent.click(within(dialog).getByLabelText("The last events"));
    fireEvent.click(within(dialog).getByRole("button", { name: "Save…" }));
    await flush();
    expect(save).toHaveBeenLastCalledWith(["versions"], expect.anything());
    expect((screen.getByLabelText("The last events") as HTMLInputElement).checked).toBe(false);
    fireEvent.click(screen.getByLabelText("Versions"));
    expect((screen.getByRole("button", { name: "Save…" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByLabelText("Versions"));
    save.mockResolvedValue({ saved: true, path: "D:/x.zip", bytes: 300 });
    fireEvent.click(screen.getByRole("button", { name: "Save…" }));
    await flush();
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.getByText("Saved to D:/x.zip.")).toBeTruthy();
  });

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

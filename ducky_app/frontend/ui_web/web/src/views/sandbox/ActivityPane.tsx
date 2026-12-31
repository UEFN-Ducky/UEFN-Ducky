// Sandbox activity: one strip of queued, active and finished jobs (builds, pulls,
// health checks...), a failure's timeline with logs, build stage, stats and a
// suggested recovery, and local diagnostics behind a redacted preview.
//
// The pane talks only to `ActivityApi`; the app maps it onto the backend methods
// sandbox_jobs, sandbox_job_cancel, sandbox_timeline, sandbox_diagnostic_preview,
// sandbox_diagnostics_save and sandbox_notices.
// Jobs are keyed by id: reopening or reconnecting shows each job once, and a
// retry carries the failed job's id so the backend can refuse a second launch.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { copyTextOrThrow } from "../../utils/copyText";
import { setVisibleInterval } from "../../utils/visibleInterval";
import styles from "./ActivityPane.module.css";

export type JobPhase = "queued" | "active" | "finished";
/** How a finished job ended. `oom` is only set when the engine reported it. */
export type JobOutcome = "ok" | "failed" | "cancelled" | "oom" | "unknown_exit" | "timeout";

export interface ActivityJob {
  id: string;
  /** e.g. "build", "pull", "health", "start". */
  kind: string;
  label: string;
  phase: JobPhase;
  /** Affected service, when the job belongs to one. */
  service?: string;
  /** Current or failing stage (a build step, a pull layer). */
  stage?: string;
  queuedAt: number;
  startedAt?: number;
  endedAt?: number;
  /** Measured progress; absent means indeterminate. */
  progress?: { done: number; total: number };
  outcome?: JobOutcome;
  exitCode?: number;
  reasonCode?: string;
  cancellable?: boolean;
  /** Retry offer; `expiresAt` (ms) after which the backend refuses it. */
  retry?: { expiresAt?: number };
  /** Set on a job started by retrying another job. */
  retryOf?: string;
}

export interface JobsReply {
  jobs: ActivityJob[];
  /** True when some jobs could not be read: the pane keeps the ones it knew. */
  partial?: boolean;
}

export interface TimelineEvent {
  at: number;
  kind: "log" | "stage" | "stats" | "state";
  text: string;
  service?: string;
  stage?: string;
}

export interface TimelineReply {
  jobId: string;
  events: TimelineEvent[];
  /** Spans with no data (the app or the engine was down). */
  gaps: Array<{ from: number; to: number }>;
  partial?: boolean;
}

export interface TimelineFilter {
  service?: string;
  /** Only events at or after this time (ms). */
  since?: number;
}

export interface DiagnosticPreview {
  /** Already redacted by the backend; the pane redacts again before showing or copying. */
  text: string;
  versions: Record<string, string>;
  reasonCodes: string[];
  redactions: number;
}

export interface PcCheck {
  items: Array<{ id: string; ok: boolean; text: string; fix?: string }>;
}

/** Thrown (or rejected) by the API with a machine reason code. */
export class ActivityApiError extends Error {
  constructor(
    public code: "offline" | "retry_expired" | "already_running" | "not_found" | "stale_preview" | "failed",
    message: string,
  ) {
    super(message);
    this.name = "ActivityApiError";
  }
}

export interface ActivityApi {
  jobs(signal: AbortSignal): Promise<JobsReply>;
  cancel(jobId: string, signal: AbortSignal): Promise<void>;
  /** Idempotent per `jobId`: the backend returns the existing retry if there is one. */
  retry(jobId: string, signal: AbortSignal): Promise<{ jobId: string }>;
  timeline(jobId: string, filter: TimelineFilter, signal: AbortSignal): Promise<TimelineReply>;
  diagnosticPreview(signal: AbortSignal): Promise<DiagnosticPreview>;
  checkPc(signal: AbortSignal): Promise<PcCheck>;
  /** Last-healthy comparison (backend sandbox/changes.rs); absent until the app wires it. */
  recovery?: RecoveryApi;
  /** What the person was told, and what they are told about (sandbox/notices.rs); absent until the app wires it. */
  notices?: NoticesApi;
  /** The parts of the diagnostics file. */
  diagnosticParts?(signal: AbortSignal): Promise<DiagnosticPart[]>;
  /** Asks where and writes the ticked parts there; `saved` is false when the person closed the dialog. */
  saveDiagnostics?(parts: readonly string[], signal: AbortSignal): Promise<{ saved: boolean; path?: string; bytes?: number }>;
}

export interface DiagnosticPart {
  id: string;
  label: string;
  file: string;
  bytes: number;
}

export interface SandboxNotice {
  id: number;
  /** The row it is about ('' = none). */
  row: string;
  kind: string;
  text: string;
  error: boolean;
  /** How often its cause happened. */
  count: number;
  at_ms: number;
  /** The job to open ('' = none). */
  job: string;
}

export interface NoticeSwitch {
  id: string;
  label: string;
  on: boolean;
}

export interface NoticesReply {
  notices: SandboxNotice[];
  switches: NoticeSwitch[];
}

export interface NoticesApi {
  list(signal: AbortSignal): Promise<NoticesReply>;
  set(id: string, on: boolean): Promise<NoticesReply>;
  clear(): Promise<NoticesReply>;
  /** The Sandbox tab is in front (or no longer): nothing is announced over it. */
  front(on: boolean): Promise<unknown>;
}

const FRONT_EVERY_MS = 5000;

/** Tells the backend the Sandbox tab is in front while the calling component is on screen and the window is
 * visible. It forgets by itself after 15 s, so a window that closed never silences anything. */
export function useNoticesFront(notices: Pick<NoticesApi, "front"> | undefined): void {
  useEffect(() => {
    if (!notices) return;
    const say = (on: boolean) => void notices.front(on).catch(() => undefined);
    if (!document.hidden) say(true);
    const stop = setVisibleInterval(() => say(true), FRONT_EVERY_MS);
    const onHide = () => document.hidden && say(false);
    document.addEventListener("visibilitychange", onHide);
    return () => {
      stop();
      document.removeEventListener("visibilitychange", onHide);
      say(false);
    };
  }, [notices]);
}

// Mirrors changes.rs JSON: compare / propose / apply / undo / verdict.
export interface ChangeLink {
  event_seq?: number;
  metric?: string;
  tool?: string;
  args?: Record<string, unknown>;
}

export interface ChangeRow {
  field: string;
  before: unknown;
  after: unknown;
  evidence: "confirmed" | "correlation";
  link: ChangeLink;
}

export type Comparison =
  | { service: string; verdict: "insufficient_evidence"; why: string }
  | {
      service: string;
      verdict: "no_change" | "changed";
      reason: string;
      baseline: { at: string; seq: number };
      current: { at: string; seq: number };
      changes: ChangeRow[];
      /** Some diagnostics couldn't be read. */
      partial?: boolean;
    };

export interface RecoverySpec {
  image: string;
  memory_mb: number;
  cpus: number;
}

export type RecoveryField = "cap" | "image";

export interface RecoveryPreview {
  service: string;
  preview: { id: number; field: RecoveryField; from: RecoverySpec; to: RecoverySpec };
  writes: false;
}

export interface ProbeRun {
  workload: string;
  ok: boolean;
  latency_ms: number;
  memory_mb: number;
}

export interface RecoveryResult {
  spec: RecoverySpec;
  /** The matched readiness probe before and after; absent when it couldn't run. */
  verdict?: { verdict: "recovered" | "still_failing" | "inconclusive"; before: ProbeRun; after: ProbeRun };
}

export interface RecoveryApi {
  compare(service: string, signal: AbortSignal): Promise<Comparison>;
  propose(service: string, field: RecoveryField, signal: AbortSignal): Promise<RecoveryPreview>;
  /** The backend rechecks owner, revision, budget and dependencies; a stale preview rejects with `stale_preview`. */
  apply(service: string, previewId: number, signal: AbortSignal): Promise<RecoveryResult>;
  undo(service: string, signal: AbortSignal): Promise<RecoveryResult>;
}

export interface ActivityPaneProps {
  api: ActivityApi;
  /** Poll period in ms; 0 turns polling off (tests refresh by hand). */
  pollMs?: number;
  now?: () => number;
  copy?: (text: string) => Promise<void>;
  /** Job to select first (a deep link or a failure toast). */
  initialJobId?: string;
  /** Open a comparison row's event or metric for its service. */
  onOpenLink?: (service: string, link: ChangeLink) => void;
}

// ---------------------------------------------------------------------------
// Pure helpers (exported for tests)

const SECRET_PATTERNS: RegExp[] = [
  /\b(?:sk|pk|ghp|gho|xox[abp])[-_][A-Za-z0-9_-]{8,}/g,
  /\b(?:token|password|passwd|secret|api[_-]?key|authorization)\s*[:=]\s*\S+/gi,
  /\bBearer\s+[A-Za-z0-9._~+/-]+=*/g,
  /[A-Za-z]:[\\/]+Users[\\/]+[^\\/\s]+/g,
  /\/(?:home|Users)\/[^/\s]+/g,
  /[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g,
];

/** Strip secrets, user folders and email addresses. Returns the text and how many spans went. */
export function redact(text: string): { text: string; count: number } {
  let count = 0;
  let out = text;
  for (const re of SECRET_PATTERNS) {
    out = out.replace(re, () => {
      count += 1;
      return "[redacted]";
    });
  }
  return { text: out, count };
}

export function formatElapsed(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${s % 60}s`;
  return `${Math.floor(m / 60)}h ${m % 60}m`;
}

export function elapsedOf(job: ActivityJob, now: number): number {
  const from = job.startedAt ?? job.queuedAt;
  return (job.endedAt ?? now) - from;
}

/** Percent from measured progress, or null when the job can't measure it. */
export function progressPercent(job: ActivityJob): number | null {
  const p = job.progress;
  if (!p || !(p.total > 0)) return null;
  return Math.min(100, Math.max(0, Math.round((p.done / p.total) * 100)));
}

export function isFailure(job: ActivityJob): boolean {
  return job.phase === "finished" && !!job.outcome && job.outcome !== "ok" && job.outcome !== "cancelled";
}

export function retryExpired(job: ActivityJob, now: number): boolean {
  return job.retry?.expiresAt !== undefined && job.retry.expiresAt <= now;
}

/** What the person can do next. Never a destructive fix: these are suggestions only. */
export function suggestRecovery(job: ActivityJob): string {
  if (job.phase === "queued") return "Waiting for a free slot in the budget. Raise the budget or stop another job.";
  switch (job.outcome) {
    case "oom":
      return "It ran out of memory. Raise this service's memory limit or its budget, then Retry.";
    case "unknown_exit":
      return `It stopped without saying why${job.exitCode !== undefined ? ` (exit ${job.exitCode})` : ""}. Read the last log lines before retrying.`;
    case "timeout":
      return job.kind === "pull"
        ? "The pull stopped making progress. Check the network or the registry, then Retry."
        : "It took too long. Check the logs for the stage it stopped on, then Retry.";
    case "failed":
      if (job.kind === "health")
        return "The health check failed; the service may still be running. Open its logs and check the port it listens on.";
      if (job.kind === "build")
        return `The build failed${job.stage ? ` at “${job.stage}”` : ""}. Fix that step, then Retry.`;
      return "It failed. Read the logs, then Retry.";
    default:
      return "";
  }
}

const PHASE_ORDER: Record<JobPhase, number> = { active: 0, queued: 1, finished: 2 };

/** Merge a jobs reply into what the pane knew: one entry per id; a partial reply keeps unseen jobs (marked stale). */
export function mergeJobs(
  known: ReadonlyMap<string, ActivityJob>,
  reply: JobsReply,
): { jobs: Map<string, ActivityJob>; stale: Set<string> } {
  const jobs = new Map<string, ActivityJob>();
  for (const j of reply.jobs) jobs.set(j.id, j);
  const stale = new Set<string>();
  if (reply.partial) {
    for (const [id, j] of known) {
      if (!jobs.has(id)) {
        jobs.set(id, j);
        stale.add(id);
      }
    }
  }
  return { jobs, stale };
}

export function sortJobs(jobs: Iterable<ActivityJob>): ActivityJob[] {
  return [...jobs].sort(
    (a, b) =>
      PHASE_ORDER[a.phase] - PHASE_ORDER[b.phase] ||
      (b.endedAt ?? b.startedAt ?? b.queuedAt) - (a.endedAt ?? a.startedAt ?? a.queuedAt) ||
      a.id.localeCompare(b.id),
  );
}

export const TIME_WINDOWS = [
  { id: "all", label: "All", ms: 0 },
  { id: "5m", label: "Last 5 min", ms: 5 * 60_000 },
  { id: "15m", label: "Last 15 min", ms: 15 * 60_000 },
  { id: "1h", label: "Last hour", ms: 60 * 60_000 },
] as const;

function isAbort(e: unknown): boolean {
  return (e as Error)?.name === "AbortError";
}

function errorText(e: unknown): string {
  if (isStale(e)) return "The service changed since this preview. Make a new one.";
  if (e instanceof ActivityApiError) {
    if (e.code === "retry_expired") return "This retry has expired. Start the job again from its page.";
    if (e.code === "already_running") return "It is already running.";
    if (e.code === "offline") return "Lost the connection to Ducky.";
  }
  return (e as Error)?.message || "Something went wrong.";
}

function isStale(e: unknown): boolean {
  return (e instanceof ActivityApiError && e.code === "stale_preview") || /^stale_preview\b/.test((e as Error)?.message ?? "");
}

const CAP_FIELDS = new Set(["memory_mb", "cpus"]);

/** Fields a preview touches, so a recovered retry can confirm them. */
export function previewFields(field: RecoveryField): Set<string> {
  return field === "cap" ? CAP_FIELDS : new Set(["image"]);
}

function shown(v: unknown): string {
  if (v === null || v === undefined) return "—";
  return redact(typeof v === "string" ? v : JSON.stringify(v)).text;
}

function specText(s: RecoverySpec): string {
  return redact(`${s.image} · ${s.memory_mb} MB · ${s.cpus} CPU`).text;
}

export function clock(ms: number): string {
  // A job with no time (NaN) shows none: toISOString throws "Invalid time value".
  return Number.isFinite(ms) ? new Date(ms).toISOString().slice(11, 19) : "";
}

// ---------------------------------------------------------------------------

type Action = "cancel" | "retry";
const NOTICES_EVERY_MS = 10_000;

export default function ActivityPane({
  api,
  pollMs = 2000,
  now = Date.now,
  copy = copyTextOrThrow,
  initialJobId,
  onOpenLink,
}: ActivityPaneProps) {
  const [jobs, setJobs] = useState<Map<string, ActivityJob>>(new Map());
  const [stale, setStale] = useState<Set<string>>(new Set());
  const [partial, setPartial] = useState(false);
  const [loaded, setLoaded] = useState(false);
  /** Consecutive failed refreshes: one message with a count, never a stream of toasts. */
  const [failures, setFailures] = useState(0);
  const [lastError, setLastError] = useState<string>();
  const [selectedId, setSelectedId] = useState<string | undefined>(initialJobId);
  const [pending, setPending] = useState<Map<string, Action>>(new Map());
  /** Jobs a retry was sent for whose new job hasn't shown up yet (the reply may have been lost). */
  const [retrySent, setRetrySent] = useState<Set<string>>(new Set());
  const [notice, setNotice] = useState<string>();
  const [, tick] = useState(0);
  const jobsRef = useRef(jobs);
  jobsRef.current = jobs;
  const mounted = useRef(new AbortController());

  useEffect(() => {
    const ac = new AbortController();
    mounted.current = ac;
    return () => ac.abort();
  }, []);

  const refresh = useCallback(async () => {
    const signal = mounted.current.signal;
    try {
      const reply = await api.jobs(signal);
      if (signal.aborted) return;
      const merged = mergeJobs(jobsRef.current, reply);
      jobsRef.current = merged.jobs;
      setJobs(merged.jobs);
      setStale(merged.stale);
      setPartial(!!reply.partial);
      setFailures(0);
      setLastError(undefined);
      setLoaded(true);
      setRetrySent((s) => {
        if (!s.size) return s;
        const seen = new Set([...merged.jobs.values()].map((j) => j.retryOf).filter(Boolean) as string[]);
        const next = new Set([...s].filter((id) => !seen.has(id)));
        return next.size === s.size ? s : next;
      });
    } catch (e) {
      if (isAbort(e)) return;
      setFailures((n) => n + 1);
      setLastError(errorText(e));
      setLoaded(true);
    }
  }, [api]);

  useEffect(() => {
    void refresh();
    if (!pollMs) return;
    let timer: ReturnType<typeof setTimeout> | undefined;
    // A refresh awaiting across a re-run must not start a second loop.
    let stopped = false;
    const loop = () => {
      timer = setTimeout(async () => {
        await refresh();
        if (stopped) return;
        tick((n) => n + 1);
        if (!mounted.current.signal.aborted) loop();
      }, pollMs);
    };
    loop();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [refresh, pollMs]);

  // Keep the selection on the same id; drop it when that job is gone.
  useEffect(() => {
    if (loaded && selectedId && !jobs.has(selectedId) && !failures) setSelectedId(undefined);
  }, [jobs, loaded, selectedId, failures]);

  const act = useCallback(
    async (job: ActivityJob, action: Action) => {
      if (pending.has(job.id)) return;
      if (action === "retry" && (retrySent.has(job.id) || [...jobsRef.current.values()].some((j) => j.retryOf === job.id)))
        return;
      setPending((p) => new Map(p).set(job.id, action));
      if (action === "retry") setRetrySent((s) => new Set(s).add(job.id));
      setNotice(undefined);
      const signal = mounted.current.signal;
      try {
        if (action === "cancel") await api.cancel(job.id, signal);
        else {
          const r = await api.retry(job.id, signal);
          if (!signal.aborted) setSelectedId(r.jobId);
        }
      } catch (e) {
        if (isAbort(e)) return;
        if (action === "retry" && e instanceof ActivityApiError && e.code !== "offline")
          setRetrySent((s) => {
            const n = new Set(s);
            n.delete(job.id);
            return n;
          });
        setNotice(errorText(e));
      } finally {
        if (!signal.aborted) {
          setPending((p) => {
            const n = new Map(p);
            n.delete(job.id);
            return n;
          });
          void refresh();
        }
      }
    },
    [api, pending, retrySent, refresh],
  );

  const ordered = useMemo(() => sortJobs(jobs.values()), [jobs]);
  const selected = selectedId ? jobs.get(selectedId) : undefined;
  const t = now();

  return (
    <section className={styles.pane} aria-label="Sandbox activity">
      <header className={styles.header}>
        <h3 className={styles.title}>Activity</h3>
        <button type="button" onClick={() => void refresh()}>
          Refresh
        </button>
      </header>

      {failures > 0 && (
        <div role="status" className={styles.banner} data-testid="activity-offline">
          {lastError ?? "Lost the connection to Ducky."} Jobs keep running; showing the last known state.
          {failures > 1 && <span className={styles.muted}> ({failures} tries)</span>}
        </div>
      )}
      {partial && (
        <div role="status" className={styles.note} data-testid="activity-partial">
          Some jobs couldn't be read; greyed rows are from the last full update.
        </div>
      )}
      {notice && (
        <div role="alert" className={styles.notice}>
          {notice}
          <button type="button" className={styles.link} onClick={() => setNotice(undefined)}>
            Dismiss
          </button>
        </div>
      )}

      {loaded && ordered.length === 0 && !failures && <p className={styles.muted}>No jobs yet.</p>}

      <ul className={styles.strip} role="listbox" aria-label="Jobs">
        {ordered.map((job) => (
          <JobRow
            key={job.id}
            job={job}
            now={t}
            stale={stale.has(job.id)}
            selected={job.id === selectedId}
            pending={pending.get(job.id)}
            retryWaiting={retrySent.has(job.id) || ordered.some((j) => j.retryOf === job.id)}
            onSelect={() => setSelectedId(job.id)}
            onAction={(a) => void act(job, a)}
          />
        ))}
      </ul>

      {selected && <FailureDetail key={selected.id} api={api} job={selected} now={now} onOpenLink={onOpenLink} />}

      {api.notices && <Notices api={api.notices} now={t} hasJob={(id) => jobs.has(id)} onOpenJob={setSelectedId} />}
      <Diagnostics api={api} copy={copy} />
    </section>
  );
}

/** What the person was told while they were elsewhere, and a switch per kind. */
function Notices({ api, now, hasJob, onOpenJob }: { api: NoticesApi; now: number; hasJob(id: string): boolean; onOpenJob(id: string): void }) {
  const [reply, setReply] = useState<NoticesReply>();
  const [busy, setBusy] = useState("");
  const [error, setError] = useState<string>();

  useEffect(() => {
    const ac = new AbortController();
    const ask = () =>
      void api.list(ac.signal).then(
        (r) => !ac.signal.aborted && setReply(r),
        () => undefined, // the jobs strip says already when Ducky doesn't answer
      );
    ask();
    const stop = setVisibleInterval(ask, NOTICES_EVERY_MS);
    return () => {
      ac.abort();
      stop();
    };
  }, [api]);

  const change = async (key: string, call: () => Promise<NoticesReply>) => {
    setBusy(key);
    setError(undefined);
    try {
      setReply(await call());
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy("");
    }
  };

  if (!reply) return null;
  return (
    <div className={styles.diagnostics}>
      <div className={styles.header}>
        <h4 className={styles.title}>Notices</h4>
        {reply.notices.length > 0 && (
          <button type="button" disabled={!!busy} onClick={() => void change("clear", () => api.clear())}>
            Clear
          </button>
        )}
      </div>
      {error && <p role="alert">{error}</p>}
      {reply.notices.length === 0 ? (
        <p className={styles.muted}>Nothing to tell. A long job's end or a crash shows up here.</p>
      ) : (
        <ul className={styles.checks} aria-label="Notices">
          {reply.notices.map((n) => (
            <li key={n.id} data-ok={!n.error}>
              {n.job && hasJob(n.job) ? (
                <button type="button" className={styles.link} onClick={() => onOpenJob(n.job)}>
                  {redact(n.text).text}
                </button>
              ) : (
                redact(n.text).text
              )}
              <span className={styles.muted}>
                {n.count > 1 ? ` · ${n.count} times` : ""} · {formatElapsed(now - n.at_ms)} ago
              </span>
            </li>
          ))}
        </ul>
      )}
      <details>
        <summary>What to tell me about</summary>
        <fieldset className={styles.filters} aria-label="Notice kinds">
          {reply.switches.map((s) => (
            <label key={s.id}>
              <input type="checkbox" checked={s.on} disabled={!!busy} onChange={() => void change(s.id, () => api.set(s.id, !s.on))} /> {s.label}
            </label>
          ))}
        </fieldset>
        <p className={styles.muted}>Failures and crashes are always told. Jobs count once they take over 30 seconds.</p>
      </details>
    </div>
  );
}

function JobRow({
  job,
  now,
  stale,
  selected,
  pending,
  retryWaiting,
  onSelect,
  onAction,
}: {
  job: ActivityJob;
  now: number;
  stale: boolean;
  selected: boolean;
  pending?: Action;
  retryWaiting: boolean;
  onSelect(): void;
  onAction(a: Action): void;
}) {
  const pct = progressPercent(job);
  const expired = retryExpired(job, now);
  const canRetry = job.phase === "finished" && job.outcome !== "ok" && !!job.retry;
  return (
    <li
      role="option"
      aria-selected={selected}
      data-job-id={job.id}
      data-phase={job.phase}
      data-stale={stale || undefined}
      className={`${styles.row} ${selected ? styles.selected : ""} ${stale ? styles.stale : ""}`}
      onClick={onSelect}
    >
      <span className={styles.phase} data-testid="job-phase">
        {job.phase === "finished" ? (job.outcome ?? "finished") : job.phase}
      </span>
      <span className={styles.label}>{job.label}</span>
      {job.service && <span className={styles.service}>{job.service}</span>}
      {job.stage && <span className={styles.muted}>{job.stage}</span>}
      <span className={styles.elapsed} data-testid="job-elapsed">
        {formatElapsed(elapsedOf(job, now))}
      </span>
      {job.phase === "active" &&
        (pct === null ? (
          <progress className={styles.progress} aria-label="In progress" />
        ) : (
          <progress className={styles.progress} aria-label={`${pct}%`} value={pct} max={100} />
        ))}
      <span className={styles.actions} onClick={(e) => e.stopPropagation()}>
        {job.phase !== "finished" && job.cancellable && (
          <button type="button" disabled={!!pending} onClick={() => onAction("cancel")}>
            {pending === "cancel" ? "Cancelling…" : "Cancel"}
          </button>
        )}
        {canRetry && (
          <button
            type="button"
            disabled={!!pending || retryWaiting || expired}
            title={expired ? "This retry has expired. Start the job again from its page." : undefined}
            onClick={() => onAction("retry")}
          >
            {pending === "retry" || (retryWaiting && !expired) ? "Retrying…" : expired ? "Retry expired" : "Retry"}
          </button>
        )}
      </span>
    </li>
  );
}

function FailureDetail({
  api,
  job,
  now,
  onOpenLink,
}: {
  api: ActivityApi;
  job: ActivityJob;
  now: () => number;
  onOpenLink?: (service: string, link: ChangeLink) => void;
}) {
  const [service, setService] = useState<string>("");
  const [windowId, setWindowId] = useState<(typeof TIME_WINDOWS)[number]["id"]>("all");
  const [timeline, setTimeline] = useState<TimelineReply>();
  const [error, setError] = useState<string>();

  useEffect(() => {
    const ac = new AbortController();
    const win = TIME_WINDOWS.find((w) => w.id === windowId)!;
    const filter: TimelineFilter = {};
    if (service) filter.service = service;
    if (win.ms) filter.since = now() - win.ms;
    setError(undefined);
    api.timeline(job.id, filter, ac.signal).then(
      (r) => setTimeline(r),
      (e) => {
        if (!isAbort(e)) setError(errorText(e));
      },
    );
    return () => ac.abort();
    // `now` is a clock, not an input.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [api, job.id, service, windowId]);

  const services = useMemo(() => {
    const s = new Set<string>();
    if (job.service) s.add(job.service);
    for (const e of timeline?.events ?? []) if (e.service) s.add(e.service);
    return [...s].sort();
  }, [job.service, timeline]);

  // Events and gaps in one time order, so a gap shows exactly where data is missing.
  const entries = useMemo(() => {
    if (!timeline) return [];
    const list: Array<{ at: number; gap?: { from: number; to: number }; event?: TimelineEvent }> = [
      ...timeline.events.map((event) => ({ at: event.at, event })),
      ...timeline.gaps.map((gap) => ({ at: gap.from, gap })),
    ];
    return list.sort((a, b) => a.at - b.at);
  }, [timeline]);

  const recovery = suggestRecovery(job);
  const failed = isFailure(job);
  return (
    <div className={styles.detail} data-testid="job-detail" data-job-id={job.id}>
      <h4 className={styles.detailTitle}>
        {job.label}
        {job.service && (
          <>
            {" · "}
            <span className={styles.service} data-testid="detail-service">
              {job.service}
            </span>
          </>
        )}
      </h4>
      {failed && (
        <dl className={styles.facts}>
          {job.stage && (
            <>
              <dt>Stage</dt>
              <dd data-testid="detail-stage">{job.stage}</dd>
            </>
          )}
          <dt>Reason</dt>
          <dd data-testid="detail-reason">
            {job.outcome === "oom"
              ? "Out of memory"
              : job.outcome === "unknown_exit"
                ? "Unknown exit"
                : job.outcome === "timeout"
                  ? "Timed out"
                  : "Failed"}
            {job.reasonCode && <code className={styles.code}> {job.reasonCode}</code>}
            {job.exitCode !== undefined && <span className={styles.muted}> exit {job.exitCode}</span>}
          </dd>
        </dl>
      )}
      {recovery && (
        <p className={styles.recovery} data-testid="detail-recovery">
          {recovery}
        </p>
      )}

      {failed && job.service && api.recovery && (
        <HealthyComparison recovery={api.recovery} service={job.service} onOpenLink={onOpenLink} />
      )}

      <div className={styles.filters}>
        <label>
          Service{" "}
          <select aria-label="Service" value={service} onChange={(e) => setService(e.target.value)}>
            <option value="">All services</option>
            {services.map((s) => (
              <option key={s} value={s}>
                {s}
              </option>
            ))}
          </select>
        </label>
        <label>
          Time{" "}
          <select aria-label="Time" value={windowId} onChange={(e) => setWindowId(e.target.value as typeof windowId)}>
            {TIME_WINDOWS.map((w) => (
              <option key={w.id} value={w.id}>
                {w.label}
              </option>
            ))}
          </select>
        </label>
      </div>

      {error && <p role="alert">{error}</p>}
      {timeline?.partial && <p className={styles.note}>Part of this timeline couldn't be read.</p>}
      {timeline && entries.length === 0 && <p className={styles.muted}>Nothing in this range.</p>}
      <ol className={styles.timeline} aria-label="Timeline">
        {entries.map((e, i) =>
          e.gap ? (
            <li key={`gap-${i}`} className={styles.gap} data-testid="timeline-gap">
              No data from {clock(e.gap.from)} to {clock(e.gap.to)}
            </li>
          ) : (
            <li
              key={`ev-${i}`}
              data-kind={e.event!.kind}
              className={`${styles.event} ${e.event!.stage && e.event!.stage === job.stage && failed ? styles.failedStage : ""}`}
            >
              <span className={styles.muted}>{clock(e.event!.at)}</span>{" "}
              {e.event!.service && <span className={styles.service}>{e.event!.service}</span>}{" "}
              {redact(e.event!.text).text}
            </li>
          ),
        )}
      </ol>
    </div>
  );
}

const VERDICT_TEXT = {
  recovered: "Recovered: the matched check passes now.",
  still_failing: "Still failing: the matched check fails as before.",
  inconclusive: "Inconclusive: the before and after runs can't be compared.",
} as const;

function HealthyComparison({
  recovery,
  service,
  onOpenLink,
}: {
  recovery: RecoveryApi;
  service: string;
  onOpenLink?: (service: string, link: ChangeLink) => void;
}) {
  const [cmp, setCmp] = useState<Comparison>();
  const [preview, setPreview] = useState<RecoveryPreview["preview"]>();
  const [result, setResult] = useState<{ field: RecoveryField; r: RecoveryResult }>();
  /** Set after an apply: the backend keeps the prior spec until undone. */
  const [canUndo, setCanUndo] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const acRef = useRef<AbortController | null>(null);

  const load = useCallback(() => {
    acRef.current?.abort();
    const ac = new AbortController();
    acRef.current = ac;
    recovery.compare(service, ac.signal).then(setCmp, (e) => {
      if (!isAbort(e)) setError(errorText(e));
    });
  }, [recovery, service]);

  useEffect(() => {
    load();
    return () => acRef.current?.abort();
  }, [load]);

  const step = async (fn: (s: AbortSignal) => Promise<void>) => {
    const ac = new AbortController();
    acRef.current = ac;
    setBusy(true);
    setError(undefined);
    try {
      await fn(ac.signal);
    } catch (e) {
      if (isAbort(e)) return;
      if (isStale(e)) setPreview(undefined);
      setError(errorText(e));
    } finally {
      if (!ac.signal.aborted) setBusy(false);
    }
  };

  if (!cmp) return error ? <p role="alert">{error}</p> : null;
  if (cmp.verdict === "insufficient_evidence")
    return (
      <p className={styles.note} data-testid="baseline-none">
        No healthy run of {service} was saved yet, so there is nothing to compare with.
      </p>
    );

  const confirmedByRetry = result?.r.verdict?.verdict === "recovered" ? previewFields(result.field) : new Set<string>();
  const fields = new Set(cmp.changes.map((c) => c.field));
  const offers: RecoveryField[] = [];
  if (fields.has("memory_mb") || fields.has("cpus")) offers.push("cap");
  if (fields.has("image")) offers.push("image");

  return (
    <div className={styles.compare} data-testid="baseline">
      <p className={styles.muted}>
        Last healthy run {shown(cmp.baseline.at)} · now {shown(cmp.current.at)}
      </p>
      {cmp.partial && <p className={styles.note}>Some diagnostics couldn't be read; the list may be incomplete.</p>}
      {cmp.verdict === "no_change" ? (
        <p data-testid="baseline-match">Nothing changed since the last healthy run.</p>
      ) : (
        <table className={styles.changes} aria-label="Changes since last healthy run">
          <thead>
            <tr>
              <th>Field</th>
              <th>Healthy</th>
              <th>Now</th>
              <th>Evidence</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {cmp.changes.map((c) => {
              const label = confirmedByRetry.has(c.field)
                ? "Confirmed by retry"
                : c.evidence === "confirmed"
                  ? "Confirmed cause"
                  : "Correlated";
              return (
                <tr key={c.field} data-field={c.field}>
                  <td>{c.field}</td>
                  <td>{shown(c.before)}</td>
                  <td>{shown(c.after)}</td>
                  <td data-testid="evidence" className={c.evidence === "confirmed" ? styles.confirmed : styles.muted}>
                    {label}
                  </td>
                  <td>
                    {onOpenLink && (
                      <button type="button" className={styles.link} onClick={() => onOpenLink(service, c.link)}>
                        {c.link.metric ? "Chart" : `Event #${c.link.event_seq ?? "?"}`}
                      </button>
                    )}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      )}

      {!preview && offers.length > 0 && (
        <div className={styles.header}>
          {offers.map((f) => (
            <button
              key={f}
              type="button"
              disabled={busy}
              onClick={() =>
                void step(async (s) => {
                  const p = await recovery.propose(service, f, s);
                  setPreview(p.preview);
                })
              }
            >
              Preview: return the {f === "cap" ? "limits" : "image"}
            </button>
          ))}
        </div>
      )}

      {preview && (
        <div className={styles.preview} data-testid="recovery-preview">
          <p>
            {specText(preview.from)} → <strong>{specText(preview.to)}</strong>
          </p>
          <p className={styles.muted}>Nothing changes until you apply. Ducky checks the budget and the service again first.</p>
          <div className={styles.header}>
            <button
              type="button"
              disabled={busy}
              onClick={() =>
                void step(async (s) => {
                  const r = await recovery.apply(service, preview.id, s);
                  setResult({ field: preview.field, r });
                  setPreview(undefined);
                  setCanUndo(true);
                })
              }
            >
              Apply
            </button>
            <button type="button" disabled={busy} onClick={() => setPreview(undefined)}>
              Discard
            </button>
          </div>
        </div>
      )}

      {result?.r.verdict && (
        <p data-testid="recovery-verdict" data-verdict={result.r.verdict.verdict}>
          {VERDICT_TEXT[result.r.verdict.verdict]}{" "}
          <span className={styles.muted}>
            Before: {result.r.verdict.before.ok ? "ok" : "failed"}, {result.r.verdict.before.latency_ms} ms,{" "}
            {result.r.verdict.before.memory_mb} MB · After: {result.r.verdict.after.ok ? "ok" : "failed"},{" "}
            {result.r.verdict.after.latency_ms} ms, {result.r.verdict.after.memory_mb} MB
          </span>
        </p>
      )}
      {result && !result.r.verdict && (
        <p data-testid="recovery-verdict" data-verdict="inconclusive">
          {VERDICT_TEXT.inconclusive}
        </p>
      )}

      {canUndo && (
        <button
          type="button"
          disabled={busy}
          onClick={() =>
            void step(async (s) => {
              await recovery.undo(service, s);
              setCanUndo(false);
              setResult(undefined);
              load();
            })
          }
        >
          Undo
        </button>
      )}
      {error && <p role="alert">{error}</p>}
    </div>
  );
}

function Diagnostics({ api, copy }: { api: ActivityApi; copy: (t: string) => Promise<void> }) {
  const [preview, setPreview] = useState<{ text: string; count: number; data: DiagnosticPreview }>();
  const [check, setCheck] = useState<PcCheck>();
  const [parts, setParts] = useState<{ list: DiagnosticPart[]; off: ReadonlySet<string> }>();
  const [busy, setBusy] = useState<"check" | "preview" | "copy" | "parts" | "save" | null>(null);
  const [status, setStatus] = useState<string>();
  const acRef = useRef<AbortController | null>(null);

  useEffect(() => () => acRef.current?.abort(), []);

  const run = async <T,>(kind: "check" | "preview" | "parts" | "save", fn: (s: AbortSignal) => Promise<T>, done: (v: T) => void) => {
    acRef.current?.abort();
    const ac = new AbortController();
    acRef.current = ac;
    setBusy(kind);
    setStatus(undefined);
    try {
      const v = await fn(ac.signal);
      if (!ac.signal.aborted) done(v);
    } catch (e) {
      if (!isAbort(e)) setStatus(errorText(e));
    } finally {
      if (!ac.signal.aborted) setBusy(null);
    }
  };

  const buildText = (d: DiagnosticPreview) => {
    const lines = [
      ...Object.entries(d.versions).map(([k, v]) => `${k}: ${v}`),
      `reasons: ${d.reasonCodes.join(", ") || "none"}`,
      "",
      d.text,
    ];
    return redact(lines.join("\n"));
  };

  return (
    <div className={styles.diagnostics}>
      <div className={styles.header}>
        <button type="button" disabled={busy !== null} onClick={() => void run("check", (s) => api.checkPc(s), setCheck)}>
          {busy === "check" ? "Checking…" : "Check this PC"}
        </button>
        <button
          type="button"
          disabled={busy !== null}
          onClick={() =>
            void run("preview", (s) => api.diagnosticPreview(s), (d) => {
              const r = buildText(d);
              setPreview({ text: r.text, count: r.count + d.redactions, data: d });
            })
          }
        >
          Copy diagnostics…
        </button>
        {api.diagnosticParts && api.saveDiagnostics && (
          <button type="button" disabled={busy !== null}
            onClick={() => void run("parts", (s) => api.diagnosticParts!(s), (list) => setParts({ list, off: new Set() }))}>
            {busy === "parts" ? "Reading…" : "Save diagnostics…"}
          </button>
        )}
      </div>
      {parts && (
        <div className={styles.preview} role="dialog" aria-label="Save diagnostics">
          <p className={styles.muted}>One file, saved where you pick. It is never sent, and holds no names, folders or keys.</p>
          <ul className={styles.checks} aria-label="Parts">
            {parts.list.map((p) => (
              <li key={p.id}>
                <label>
                  <input type="checkbox" checked={!parts.off.has(p.id)}
                    onChange={() => {
                      const off = new Set(parts.off);
                      if (!off.delete(p.id)) off.add(p.id);
                      setParts({ list: parts.list, off });
                    }} />{" "}
                  {p.label}
                </label>{" "}
                <span className={styles.muted}>{p.bytes < 1024 ? `${p.bytes} B` : `${Math.round(p.bytes / 1024)} KB`}</span>
              </li>
            ))}
          </ul>
          <div className={styles.header}>
            <button type="button" disabled={busy !== null || parts.list.every((p) => parts.off.has(p.id))}
              onClick={() =>
                void run("save", (s) => api.saveDiagnostics!(parts.list.filter((p) => !parts.off.has(p.id)).map((p) => p.id), s), (r) => {
                  if (!r.saved) return; // the dialog was closed: the choice stays
                  setParts(undefined);
                  setStatus(`Saved to ${r.path ?? "the file you picked"}.`);
                })
              }>
              {busy === "save" ? "Saving…" : "Save…"}
            </button>
            <button type="button" onClick={() => setParts(undefined)}>
              Not now
            </button>
          </div>
        </div>
      )}
      {status && <p role="alert">{status}</p>}
      {check && (
        <ul className={styles.checks} aria-label="PC check">
          {check.items.map((c) => (
            <li key={c.id} data-ok={c.ok}>
              {c.ok ? "✓" : "✗"} {c.text}
              {!c.ok && c.fix && <span className={styles.muted}> — {c.fix}</span>}
            </li>
          ))}
        </ul>
      )}
      {preview && (
        <div className={styles.preview} role="dialog" aria-label="Diagnostics preview">
          <p className={styles.muted}>
            Stays on this PC: nothing is uploaded. {preview.count} private item{preview.count === 1 ? "" : "s"} hidden.
          </p>
          <pre className={styles.pre} data-testid="diag-preview">
            {preview.text}
          </pre>
          <button
            type="button"
            disabled={busy !== null}
            onClick={async () => {
              setBusy("copy");
              try {
                await copy(preview.text);
                setStatus("Copied.");
                setPreview(undefined);
              } catch (e) {
                setStatus(errorText(e));
              } finally {
                setBusy(null);
              }
            }}
          >
            Copy
          </button>
          <button type="button" onClick={() => setPreview(undefined)}>
            Close
          </button>
        </div>
      )}
    </div>
  );
}

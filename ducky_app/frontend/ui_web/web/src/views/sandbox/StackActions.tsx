// What a running project can do beside its services: one job by hand, copies of a service, and
// the file's own jobs by a clock. A clock job starts by itself only after the person's yes, and
// a changed file asks again (stack_jobs.rs keeps what the yes was for).
import { useCallback, useEffect, useState } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import type { SandboxAnswer } from "../../types/panel";
import { setVisibleInterval } from "../../utils/visibleInterval";
import styles from "./ComposeProject.module.css";

export interface StackRun {
  id: string;
  service: string;
  command: string;
  state: "running" | "cancelling" | "done" | "failed" | "cancelled";
  /** The program's own; null when it never ran. */
  exit_code?: number | null;
  output?: string;
  lines?: number;
  seconds?: number;
  /** Why it never ran, or never ended by itself. */
  error?: string;
  note?: string;
}

export interface StackService {
  name: string;
  copies: number;
  /** One copy's cap; null: the usual limits. */
  memory_mb: number | null;
  /** A port of the PC the file fixes: only one copy can have it. */
  fixed_port: string | null;
}

export interface ClockJob {
  name: string;
  /** 'every day 03:00 UTC'; "" for a job without a time. */
  when: string;
  command: string;
  scheduled: boolean;
  /** false: the file says it is never run by hand. */
  manual: boolean;
  on: boolean;
  /** It was on for an older version of the file. */
  changed: boolean;
  running: boolean;
  /** Seconds since 1970. */
  next: number | null;
  last: { at: number; state: string; exit_code: number | null; seconds: number; error: string } | null;
}

export type StackJobsAnswer = SandboxAnswer<{ services?: StackService[]; jobs?: ClockJob[]; jobs_error?: string; run?: StackRun }>;

/** What `sandbox_compose_kube` wrote (compose_kube.rs). */
export interface KubeFiles {
  /** From the sandbox folder: `work/kubernetes-shop`. */
  folder: string;
  files: string[];
  /** Secrets whose value the person puts in. */
  placeholders?: string[];
  /** What has no match in Kubernetes. */
  left_out?: string[];
}

/** The calls this component makes; its adapter stands in sandboxApi.ts (`stacksApi`). */
export interface StackActionsApi {
  job(project: string, service: string, command: string, chatId?: string): Promise<StackJobsAnswer>;
  /** action: list, on, off, run, result, cancel (`job` is a run's id for the last two). */
  jobs(action: string, project: string, job?: string, chatId?: string): Promise<StackJobsAnswer>;
  scale(project: string, service: string, copies: number, chatId?: string): Promise<SandboxAnswer<{ copies?: number }>>;
  /** Writes the project as Kubernetes files into a new folder; absent = no button. */
  toKube?(project: string, chatId?: string): Promise<SandboxAnswer<KubeFiles>>;
}

const COPIES = [1, 2, 3, 4, 5];
const RUN_EVERY_MS = 1000;
const LIST_EVERY_MS = 15000;

const live = (run: StackRun | null) => run?.state === "running" || run?.state === "cancelling";
const said = (r: { error: string; fix?: string }) => (r.fix ? `${r.error} ${r.fix}` : r.error);
const text = (e: unknown) => (e instanceof Error ? e.message : String(e));
const at = (seconds: number) => new Date(seconds * 1000).toLocaleString(undefined, { weekday: "short", hour: "2-digit", minute: "2-digit" });

/** 'exit 0, 12 s', or why it has no exit code. */
export function ended(end: { state: string; exit_code?: number | null; seconds?: number; error?: string }): string {
  const how = end.state === "cancelled" ? "cancelled" : end.error ? end.error : end.exit_code == null ? end.state : `exit ${end.exit_code}`;
  return `${how}, ${end.seconds ?? 0} s`;
}

export default function StackActions({ api, project, chatId }: { api: StackActionsApi; project: string; chatId?: string }) {
  const { confirm } = useConfirmModal();
  const [services, setServices] = useState<StackService[]>([]);
  const [jobs, setJobs] = useState<ClockJob[]>([]);
  const [jobsError, setJobsError] = useState("");
  const [service, setService] = useState("");
  const [command, setCommand] = useState("");
  const [run, setRun] = useState<StackRun | null>(null);
  const [kube, setKube] = useState<KubeFiles | null>(null);
  const [hidden, setHidden] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const take = useCallback((r: StackJobsAnswer) => {
    if (!r.ok) {
      if (r.code === "unsupported") setHidden(true);
      else setError(said(r));
      return;
    }
    if (r.services) setServices(r.services);
    if (r.jobs) {
      setJobs(r.jobs);
      setJobsError(r.jobs_error ?? "");
    }
    if (r.run) setRun(r.run);
  }, []);

  const [turn, setTurn] = useState(0);
  useEffect(() => {
    let alive = true;
    const look = () =>
      api.jobs("list", project, "", chatId).then(
        (r) => alive && take(r),
        (e: unknown) => alive && setError(text(e)),
      );
    void look();
    const stop = setVisibleInterval(() => void look(), LIST_EVERY_MS);
    return () => {
      alive = false;
      stop();
    };
  }, [api, project, chatId, take, turn]);

  // A run is followed until it ends; its end may have changed what the list says.
  const following = live(run) ? run!.id : "";
  useEffect(() => {
    if (!following) return;
    let alive = true;
    const stop = setVisibleInterval(() => {
      api.jobs("result", project, following, chatId).then(
        (r) => {
          if (!alive) return;
          take(r);
          if (!r.ok) setRun(null);
          else if (r.run && !live(r.run)) setTurn((n) => n + 1);
        },
        (e: unknown) => alive && setError(text(e)),
      );
    }, RUN_EVERY_MS);
    return () => {
      alive = false;
      stop();
    };
  }, [api, project, chatId, following, take]);

  async function call(work: () => Promise<StackJobsAnswer>) {
    setBusy(true);
    setError("");
    try {
      take(await work());
    } catch (e) {
      setError(text(e));
    } finally {
      setBusy(false);
    }
  }

  async function scale(s: StackService, copies: number) {
    setBusy(true);
    setError("");
    try {
      const r = await api.scale(project, s.name, copies, chatId);
      if (r.ok) setServices((all) => all.map((one) => (one.name === s.name ? { ...one, copies } : one)));
      else setError(said(r));
    } catch (e) {
      setError(text(e));
    } finally {
      setBusy(false);
    }
  }

  async function writeKube() {
    if (!api.toKube) return;
    setBusy(true);
    setError("");
    setKube(null);
    try {
      const r = await api.toKube(project, chatId);
      if (r.ok) setKube(r);
      else setError(said(r));
    } catch (e) {
      setError(text(e));
    } finally {
      setBusy(false);
    }
  }

  async function flip(job: ClockJob) {
    if (!job.on) {
      const yes = await confirm({
        title: job.changed ? `${job.name} changed. Turn it on again?` : `Let ${job.name} start by itself?`,
        message: `${job.when}: ${job.command || "the image's own command"}. It runs while Ducky runs and the project is up. A change of the file asks again.`,
        confirmLabel: "Turn on",
      });
      if (yes !== true) return;
    }
    await call(() => api.jobs(job.on ? "off" : "on", project, job.name, chatId));
  }

  if (hidden) return null;
  const chosen = services.some((s) => s.name === service) ? service : services[0]?.name ?? "";
  return (
    <>
      <section aria-label="Run a job" className={styles.section}>
        <h3>Run a job</h3>
        <p className={styles.note}>One command with a service's image, network and data, for example a migration. Its container is removed afterwards.</p>
        <form
          className={styles.controls}
          onSubmit={(e) => {
            e.preventDefault();
            void call(() => api.job(project, chosen, command.trim(), chatId));
          }}
        >
          <label>
            Service{" "}
            <select value={chosen} onChange={(e) => setService(e.target.value)}>
              {services.map((s) => (
                <option key={s.name}>{s.name}</option>
              ))}
            </select>
          </label>
          <label>
            Command <input value={command} onChange={(e) => setCommand(e.target.value)} placeholder="npm run migrate" spellCheck={false} />
          </label>
          <button type="submit" disabled={busy || live(run) || !chosen || !command.trim()}>
            Run
          </button>
          {live(run) && (
            <button type="button" disabled={run!.state === "cancelling"} onClick={() => void call(() => api.jobs("cancel", project, run!.id, chatId))}>
              {run!.state === "cancelling" ? "Cancelling…" : "Cancel"}
            </button>
          )}
        </form>
        {run && (
          <div role="status" aria-label="Job result">
            <span className={live(run) ? styles.running : run.state === "done" ? styles.ready : styles.error}>
              {run.service}
              {run.command ? `: ${run.command}` : ""} → {live(run) ? "running…" : `${ended(run)}, ${run.lines ?? 0} lines`}
            </span>
            {run.note && <p className={styles.note}>{run.note}</p>}
            {run.output && <pre tabIndex={0} aria-label="Output">{run.output}</pre>}
          </div>
        )}
      </section>

      {services.length > 0 && (
        <section aria-label="Copies" className={styles.section}>
          <h3>Copies</h3>
          {services.map((s) => (
            <div key={s.name} className={styles.row}>
              <label>
                {s.name} ×{" "}
                <select aria-label={`Copies of ${s.name}`} value={s.copies} disabled={busy || !!s.fixed_port} onChange={(e) => void scale(s, Number(e.target.value))}>
                  {COPIES.map((n) => (
                    <option key={n} value={n}>
                      {n}
                    </option>
                  ))}
                </select>
              </label>
              <span className={styles.note}>
                {s.fixed_port
                  ? `Only one: the file gives it port ${s.fixed_port} of this PC.`
                  : s.memory_mb
                    ? `up to ${s.copies * s.memory_mb} MB${s.copies > 1 ? ` (${s.memory_mb} MB each)` : ""}`
                    : "no memory limit of its own"}
              </span>
            </div>
          ))}
        </section>
      )}

      {(jobs.length > 0 || jobsError) && (
        <section aria-label="Jobs of the file" className={styles.section}>
          <h3>Jobs of the file</h3>
          {jobsError && <p className={styles.note}>{jobsError}</p>}
          {jobs.map((job) => (
            <div key={job.name} className={styles.controls}>
              <span>
                {[job.name, job.when || "by hand", job.last && `last: ${ended(job.last)}`].filter(Boolean).join(" · ")}
              </span>
              {job.running && <span className={styles.running}>running</span>}
              {job.scheduled && (
                <label>
                  <input type="checkbox" role="switch" aria-label={`Start ${job.name} by itself`} checked={job.on} disabled={busy} onChange={() => void flip(job)} /> {job.on ? "on" : "off"}
                </label>
              )}
              {job.manual && (
                <button type="button" aria-label={`Run ${job.name} now`} disabled={busy || job.running || live(run)} onClick={() => void call(() => api.jobs("run", project, job.name, chatId))}>
                  Run now
                </button>
              )}
              {job.next != null && <span className={styles.note}>next: {at(job.next)}</span>}
              {job.changed && <span className={styles.warn}>The file changed, so it is off. Turn it on again to use the new version.</span>}
            </div>
          ))}
        </section>
      )}
      {api.toKube && (
        <section aria-label="Kubernetes files" className={styles.section}>
          <h3>Kubernetes files</h3>
          <p className={styles.note}>Writes this project as files for a cluster, into a new folder of the sandbox. Nothing is started.</p>
          <button type="button" disabled={busy} onClick={() => void writeKube()}>
            Make Kubernetes files
          </button>
          {kube && (
            <div role="status" aria-label="Kubernetes files made">
              <p>
                {kube.files.join(", ")} in <code>{kube.folder}</code>
              </p>
              {!!kube.placeholders?.length && <p className={styles.warn}>Put your own value in for: {kube.placeholders.join(", ")}.</p>}
              {!!kube.left_out?.length && (
                <>
                  <p className={styles.note}>Left out, Kubernetes has no match:</p>
                  <ul aria-label="Left out">
                    {kube.left_out.map((line) => (
                      <li key={line}>{line}</li>
                    ))}
                  </ul>
                </>
              )}
            </div>
          )}
        </section>
      )}
      {error && <p role="alert" className={styles.error}>{error}</p>}
    </>
  );
}

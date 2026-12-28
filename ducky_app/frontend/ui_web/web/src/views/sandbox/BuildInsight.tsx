// One build, explained: a bar per step (cached ones pale), why the cache was missed, the
// Dockerfile at the line that failed, the tag's last builds and the log, which grows while
// the build runs. Opened from a build's row on the Builds page.
import { useEffect, useMemo, useRef, useState } from "react";
import type { SandboxAnswer, SandboxRefusal } from "../../types/panel";
import { copyText } from "../../utils/copyText";
import styles from "./BuildInsight.module.css";

export interface InsightStep {
  stage: string;
  /** Its number in the stage; 0 = saving the image. */
  number: number;
  /** The Dockerfile line it starts at. */
  line: number | null;
  text: string;
  kind: "pull" | "copy" | "run" | "export" | "other";
  /** null = the build carried no times. */
  seconds: number | null;
  /** null = the builder didn't say. */
  cached: boolean | null;
  error: string | null;
}

export interface InsightLogLine {
  /** Seconds after the build's start. */
  at: number;
  /** Place of its step in `steps`. */
  step: number | null;
  text: string;
}

export interface Insight {
  build: number;
  tag: string;
  result: string;
  seconds: number;
  timed: boolean;
  parallel: boolean;
  steps: InsightStep[];
  all_cached: boolean;
  miss: { step: number; files: string[]; again: number; seconds: number | null; text: string } | null;
  compare: { build: number; seconds: number; difference: number; slower: { text: string; before: number; after: number }[] } | null;
  bases: { name: string; digest: string | null }[];
  downloads: string[];
  dockerfile: { path: string; lines: string[]; failed_line: number | null; error: string } | null;
  log: InsightLogLine[];
  log_truncated: boolean;
}

export interface RecentBuild {
  build: number;
  seconds: number;
  result: string;
  started: number;
}

export interface InsightReply {
  insight: Insight;
  /** How the image was built, in one sentence. */
  note_text: string | null;
  /** The tag's last builds, oldest first. */
  recent: RecentBuild[];
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface BuildInsightApi {
  /** sandbox_build_insight(job_id) */
  insight(jobId: string, signal: AbortSignal): Promise<SandboxAnswer<InsightReply>>;
}

export interface BuildInsightProps {
  api: BuildInsightApi;
  jobId: string;
  /** How often a running build is read again. */
  pollMs?: number;
  copy?: (text: string) => Promise<boolean>;
}

const KINDS: Record<InsightStep["kind"], string> = { pull: "base", copy: "copy", run: "run", export: "save", other: "set" };

export function timeText(seconds: number | null | undefined): string {
  if (seconds == null) return "no time";
  if (seconds < 9.95) return `${Math.round(seconds * 10) / 10} s`;
  const s = Math.round(seconds);
  return s < 120 ? `${s} s` : `${Math.floor(s / 60)} min ${String(s % 60).padStart(2, "0")} s`;
}

/** The x and y of each build in a `width` x `height` drawing; the slowest touches the top. */
export function linePoints(builds: readonly RecentBuild[], width: number, height: number): { x: number; y: number }[] {
  const most = Math.max(...builds.map((b) => b.seconds), 0.001);
  const pad = 4;
  return builds.map((b, i) => ({
    x: builds.length < 2 ? width / 2 : pad + (i * (width - 2 * pad)) / (builds.length - 1),
    y: height - pad - (b.seconds / most) * (height - 2 * pad),
  }));
}

function Recent({ builds, current }: { builds: RecentBuild[]; current: number }) {
  const points = linePoints(builds, 320, 48);
  return (
    <figure className={styles.recent}>
      <figcaption>Last {builds.length === 1 ? "build" : `${builds.length} builds`} of this tag</figcaption>
      <svg viewBox="0 0 320 48" role="img" aria-label={`Build times: ${builds.map((b) => timeText(b.seconds)).join(", ")}`}>
        <polyline className={styles.line} points={points.map((p) => `${p.x},${p.y}`).join(" ")} />
        {points.map((p, i) => (
          <circle key={builds[i].build} cx={p.x} cy={p.y} r={builds[i].build === current ? 4 : 2.5} data-result={builds[i].result}>
            <title>{`Build ${builds[i].build}: ${builds[i].result}, ${timeText(builds[i].seconds)}`}</title>
          </circle>
        ))}
      </svg>
    </figure>
  );
}

function FailedFile({ file }: { file: NonNullable<Insight["dockerfile"]> }) {
  const failed = useRef<HTMLLIElement>(null);
  useEffect(() => {
    failed.current?.scrollIntoView?.({ block: "center" });
  }, [file.path, file.failed_line]);
  return (
    <section className={styles.file} aria-label="Dockerfile">
      <h4>
        {file.path || "Dockerfile"}
        {file.failed_line != null && `, line ${file.failed_line}`}
      </h4>
      {file.failed_line == null && (
        <pre role="alert" className={styles.lineError}>
          {file.error}
        </pre>
      )}
      <ol>
        {file.lines.map((text, i) => {
          const bad = i + 1 === file.failed_line;
          return (
            <li key={i} ref={bad ? failed : undefined} aria-current={bad ? "true" : undefined} data-failed={bad || undefined}>
              <span className={styles.number}>{i + 1}</span>
              <code>{text || " "}</code>
              {bad && (
                <pre role="alert" className={styles.lineError}>
                  {file.error}
                </pre>
              )}
            </li>
          );
        })}
      </ol>
    </section>
  );
}

export default function BuildInsight({ api, jobId, pollMs = 1000, copy = copyText }: BuildInsightProps) {
  const [reply, setReply] = useState<(InsightReply & { job: string }) | null>(null);
  const [refusal, setRefusal] = useState<SandboxRefusal | null>(null);
  const [open, setOpen] = useState<ReadonlySet<number>>(new Set());
  const [copied, setCopied] = useState<"" | "copied" | "failed">("");
  const [attempt, setAttempt] = useState(0);
  const log = useRef<HTMLPreElement>(null);
  const atEnd = useRef(true);

  useEffect(() => {
    setOpen(new Set());
    setCopied("");
    atEnd.current = true;
  }, [jobId]);

  useEffect(() => {
    const ac = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const read = async () => {
      try {
        const got = await api.insight(jobId, ac.signal);
        if (ac.signal.aborted) return;
        if (!got.ok) {
          setRefusal(got);
          return;
        }
        setRefusal(null);
        setReply({ insight: got.insight, note_text: got.note_text, recent: got.recent, job: jobId });
        if (got.insight.result === "running") timer = setTimeout(() => void read(), pollMs);
      } catch (e) {
        if (ac.signal.aborted) return;
        setRefusal({ ok: false, code: "disconnected", error: (e as Error).message || "Ducky-Backend is not answering." });
      }
    };
    void read();
    return () => {
      ac.abort();
      clearTimeout(timer);
    };
  }, [api, jobId, pollMs, attempt]);

  // Another build was picked: the old one's bars never stand under its name.
  const shown = reply?.job === jobId ? reply : null;
  const insight = shown?.insight;
  const lines = insight?.log;

  // The log follows a running build, unless the reader scrolled up.
  useEffect(() => {
    if (log.current && atEnd.current) log.current.scrollTop = log.current.scrollHeight;
  }, [lines]);

  const byStep = useMemo(() => {
    const out = new Map<number, string[]>();
    for (const l of lines ?? []) if (l.step != null) out.set(l.step, [...(out.get(l.step) ?? []), l.text]);
    return out;
  }, [lines]);

  const problem = refusal && (
    <div role="alert" className={styles.error}>
      {refusal.error}
      {refusal.fix && ` ${refusal.fix}`}{" "}
      <button type="button" onClick={() => setAttempt((n) => n + 1)}>
        Try again
      </button>
    </div>
  );
  if (!insight || !shown) return problem || <p className={styles.muted}>Reading the build…</p>;

  const longest = Math.max(...insight.steps.map((s) => s.seconds ?? 0), 0.001);
  const running = insight.result === "running";
  const difference = insight.compare?.difference ?? 0;
  const toggle = (i: number) =>
    setOpen((was) => {
      const now = new Set(was);
      if (!now.delete(i)) now.add(i);
      return now;
    });

  return (
    <div className={styles.insight}>
      {problem}
      {insight.dockerfile && <FailedFile file={insight.dockerfile} />}

      <p className={styles.sentence} data-testid="why">
        {insight.miss ? insight.miss.text : insight.all_cached ? "Every step came from the cache." : running ? "The build is running." : "No step says whether it came from the cache."}
      </p>
      {insight.compare && !running && (
        <p className={styles.muted} data-testid="compare">
          {Math.abs(difference) < 1 ? "About as long as" : `${timeText(Math.abs(difference))} ${difference > 0 ? "longer" : "shorter"} than`} build {insight.compare.build} (
          {timeText(insight.compare.seconds)}).
          {insight.compare.slower.map((s) => ` ${s.text}: ${timeText(s.before)} before, ${timeText(s.after)} now.`)}
        </p>
      )}

      {insight.steps.length > 0 && (
        <ol className={styles.steps} aria-label="Steps">
          {insight.steps.map((s, i) => {
            const own = byStep.get(i) ?? [];
            const active = running && i === insight.steps.length - 1;
            const state = s.error ? "failed" : s.cached ? "cached" : active ? "running" : s.cached === false ? "built" : "";
            return (
              <li key={i} data-state={state || undefined}>
                <button type="button" aria-expanded={open.has(i)} onClick={() => toggle(i)}>
                  <span className={styles.kind}>{KINDS[s.kind] ?? s.kind}</span>
                  <span className={styles.text} title={s.text}>
                    {s.text}
                  </span>
                  {state && <span className={styles.chip}>{state}</span>}
                  <span className={styles.time}>{timeText(s.seconds)}</span>
                  {s.seconds != null && (
                    <span className={styles.track}>
                      <span className={s.cached ? `${styles.bar} ${styles.pale}` : styles.bar} data-testid="step-bar" style={{ width: `${Math.max((s.seconds / longest) * 100, 0.5)}%` }} />
                    </span>
                  )}
                </button>
                {open.has(i) && (
                  <div className={styles.more}>
                    <span className={styles.muted}>
                      {[s.stage && `Stage ${s.stage}`, s.line != null && `Dockerfile line ${s.line}`].filter(Boolean).join(", ")}
                    </span>
                    <pre>{own.length ? own.join("\n") : "This step printed nothing."}</pre>
                  </div>
                )}
              </li>
            );
          })}
        </ol>
      )}
      {!insight.timed && <p className={styles.muted}>This build was recorded without times.</p>}
      {insight.parallel && <p className={styles.muted}>Stages ran side by side, so the steps add up to more than the build&apos;s {timeText(insight.seconds)}.</p>}

      {shown.recent.length > 0 && <Recent builds={shown.recent} current={insight.build} />}

      {shown.note_text && <p className={styles.muted}>This image was {shown.note_text}.</p>}
      {(insight.bases.length > 0 || insight.downloads.length > 0) && (
        <dl className={styles.facts}>
          {insight.bases.length > 0 && <dt>Bases</dt>}
          {insight.bases.length > 0 && <dd>{insight.bases.map((b) => b.name).join(", ")}</dd>}
          {insight.downloads.length > 0 && <dt>Downloaded</dt>}
          {insight.downloads.length > 0 && <dd>{insight.downloads.join(", ")}</dd>}
        </dl>
      )}

      <div className={styles.logHead}>
        <h4>Log</h4>
        <button
          type="button"
          disabled={!insight.log.length}
          onClick={() => void copy(insight.log.map((l) => l.text).join("\n")).then((ok) => setCopied(ok ? "copied" : "failed"), () => setCopied("failed"))}
        >
          Copy log
        </button>
        <span role="status" className={styles.muted}>
          {copied === "copied" ? "Copied." : copied === "failed" ? "The log could not be copied." : ""}
        </span>
      </div>
      {insight.log_truncated && <p className={styles.muted}>Showing the last {insight.log.length} lines; older lines were dropped.</p>}
      <pre
        ref={log}
        className={styles.log}
        aria-label="Build log"
        tabIndex={0}
        onScroll={(e) => {
          const box = e.currentTarget;
          atEnd.current = box.scrollHeight - box.scrollTop - box.clientHeight < 24;
        }}
      >
        {insight.log.map((l, i) => (
          <div key={i}>{l.text}</div>
        ))}
      </pre>
    </div>
  );
}

// Known vulnerabilities of one image, grouped by the package to update: 'openssl
// 3.0.1 → 3.0.15 fixes 4'. The severity chips filter; the ids open per package.
// A scan can take minutes the first time (the scanner and its database download),
// so the backend answers `running` and the pane asks again until it is done.
import { useEffect, useMemo, useRef, useState } from "react";
import { errorText } from "./EngineBar";
import styles from "./ScanPane.module.css";

export const SEVERITIES = ["critical", "high", "medium", "low", "negligible", "unknown"] as const;
export type Severity = (typeof SEVERITIES)[number];

export interface ScanFinding {
  id: string;
  severity: Severity;
  package: string;
  version: string;
  /** Versions that fix it, one per release line; empty = no fix yet. */
  fix: string[];
  url?: string;
  /** The database marks it as already used in real attacks. */
  exploited?: boolean;
}

export interface ScanSummary {
  fixable: number;
  runs_as_root: boolean;
  /** Days since the image's base was made; null = no believable date. */
  base_age_days: number | null;
}

export interface ScanReport {
  /** When the vulnerability database was built (ISO). */
  database?: string | null;
  /** The database could not be updated: the last one answered. */
  update_error?: string;
  /** That in one sentence: 'Database from 3 days ago: this PC is offline'. */
  database_note?: string;
  summary?: ScanSummary;
  findings: ScanFinding[];
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface ScanPaneApi {
  /** The image shown; a new one starts the pane afresh. */
  image: string;
  /** sandbox_image_scan(image): starts the scan or waits on for the one that runs. Rejects on a refusal. */
  scan(): Promise<ScanReport | { running: true; step?: string | null }>;
}

export interface PackageGroup {
  key: string;
  package: string;
  version: string;
  worst: Severity;
  exploited: boolean;
  /** The version that fixes every finding here that has a fix; none = no fix yet. */
  to?: string;
  fixes: number;
  findings: ScanFinding[];
}

/** Groups drawn before 'Show all'. */
const FIRST = 100;
/** Pause between two asks; the backend itself waits before it answers `running`. */
const ASK_AGAIN_MS = 1000;

const rank = (s: Severity) => SEVERITIES.indexOf(s);

/** Version order good enough to pick the higher of two fixes: numbers as numbers, `~` before the end. */
export function compareVersions(a: string, b: string): number {
  const parts = (v: string) => v.match(/\d+|~|[^\d~]+/g) ?? [];
  const [x, y] = [parts(a), parts(b)];
  for (let i = 0; i < Math.max(x.length, y.length); i++) {
    const [p, q] = [x[i], y[i]];
    if (p === q) continue;
    if (p === "~" || q === undefined) return p === "~" ? -1 : 1;
    if (q === "~" || p === undefined) return q === "~" ? 1 : -1;
    const numbers = /^\d/.test(p) && /^\d/.test(q);
    const order = numbers ? Number(p) - Number(q) : p < q ? -1 : 1;
    if (order) return order;
  }
  return 0;
}

/** The nearest fix above the installed version (a fix may list one per release line). */
function nearestFix(f: ScanFinding): string | undefined {
  const sorted = [...f.fix].sort(compareVersions);
  return sorted.find((v) => compareVersions(v, f.version) > 0) ?? sorted[sorted.length - 1];
}

export function groupByPackage(findings: readonly ScanFinding[]): PackageGroup[] {
  const groups = new Map<string, PackageGroup>();
  for (const f of findings) {
    const key = `${f.package}\n${f.version}`;
    let g = groups.get(key);
    if (!g) groups.set(key, (g = { key, package: f.package, version: f.version, worst: f.severity, exploited: false, fixes: 0, findings: [] }));
    g.findings.push(f);
    if (f.exploited) g.exploited = true;
    if (rank(f.severity) < rank(g.worst)) g.worst = f.severity;
    const fix = nearestFix(f);
    if (fix) {
      g.fixes += 1;
      if (!g.to || compareVersions(fix, g.to) > 0) g.to = fix;
    }
  }
  return [...groups.values()].sort(
    (a, b) =>
      Number(b.exploited) - Number(a.exploited) ||
      rank(a.worst) - rank(b.worst) ||
      b.findings.length - a.findings.length || a.package.localeCompare(b.package),
  );
}

/** '9 can be fixed · runs as root · base made 120 days ago'. */
export function factsText(s: ScanSummary): string {
  const base = s.base_age_days;
  return [
    s.fixable ? `${s.fixable} can be fixed` : "",
    s.runs_as_root ? "runs as root" : "does not run as root",
    base == null ? "" : base === 0 ? "base made today" : `base made ${base} ${base === 1 ? "day" : "days"} ago`,
  ]
    .filter(Boolean)
    .join(" · ");
}

/** 'database from today', in the PC's own days. */
export function databaseText(built: string | null | undefined, now: Date = new Date()): string {
  const at = built ? new Date(built) : null;
  if (!at || Number.isNaN(at.getTime())) return "database date unknown";
  const day = (d: Date) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const days = Math.round((day(now) - day(at)) / 86_400_000);
  if (days <= 0) return "database from today";
  return days === 1 ? "database from yesterday" : `database from ${at.toLocaleDateString()}`;
}

function Group({ group }: { group: PackageGroup }) {
  const [open, setOpen] = useState(false);
  const without = group.findings.length - group.fixes;
  return (
    <li data-testid="scan-group">
      <div className={styles.line}>
        <span className={styles.badge} data-severity={group.worst}>
          {group.worst}
        </span>
        {group.exploited && (
          <span className={styles.badge} data-severity="critical">
            used in attacks
          </span>
        )}
        <span className={styles.name}>
          {group.package} {group.version}
          {group.to ? ` → ${group.to}` : ""}
        </span>
        <span className={group.to ? styles.fix : styles.muted}>{group.to ? `fixes ${group.fixes}` : "no fix yet"}</span>
        {group.to && without > 0 && <span className={styles.muted}>{without} with no fix yet</span>}
        <button type="button" className={styles.more} aria-expanded={open} onClick={() => setOpen(!open)}>
          {open ? "Hide" : `Show ${group.findings.length}`}
        </button>
      </div>
      {open && (
        <ul className={styles.ids}>
          {group.findings.map((f) => (
            <li key={f.id}>
              {f.url ? (
                <a href={f.url} target="_blank" rel="noreferrer">
                  {f.id}
                </a>
              ) : (
                f.id
              )}{" "}
              <span className={styles.muted}>
                {f.severity}
                {f.exploited ? " · used in attacks" : ""}
                {f.fix.length ? ` · fixed in ${f.fix.join(", ")}` : " · no fix yet"}
              </span>
            </li>
          ))}
        </ul>
      )}
    </li>
  );
}

function Report({ report }: { report: ScanReport }) {
  const [chosen, setChosen] = useState<ReadonlySet<Severity>>(new Set());
  const [all, setAll] = useState(false);
  const counts = useMemo(() => {
    const n = new Map<Severity, number>();
    for (const f of report.findings) n.set(f.severity, (n.get(f.severity) ?? 0) + 1);
    return n;
  }, [report]);
  const groups = useMemo(
    () => groupByPackage(chosen.size ? report.findings.filter((f) => chosen.has(f.severity)) : report.findings),
    [report, chosen],
  );
  const toggle = (s: Severity) => {
    const next = new Set(chosen);
    if (!next.delete(s)) next.add(s);
    setChosen(next);
  };
  const shown = all ? groups : groups.slice(0, FIRST);
  return (
    <>
      <div className={styles.chips} role="group" aria-label="Severity">
        {SEVERITIES.filter((s) => counts.has(s)).map((s) => (
          <button key={s} type="button" className={styles.chip} data-severity={s} aria-pressed={chosen.has(s)} onClick={() => toggle(s)}>
            {s} {counts.get(s)}
          </button>
        ))}
      </div>
      <ul className={styles.list}>
        {shown.map((g) => (
          <Group key={g.key} group={g} />
        ))}
      </ul>
      {shown.length < groups.length && (
        <button type="button" onClick={() => setAll(true)}>
          Show all {groups.length} packages
        </button>
      )}
    </>
  );
}

function Scan({ api }: { api: ScanPaneApi }) {
  const [report, setReport] = useState<ScanReport | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [step, setStep] = useState<string | null>(null);
  const [scans, setScans] = useState(0);
  const gone = useRef(false);
  useEffect(() => {
    gone.current = false;
    return () => {
      gone.current = true;
    };
  }, []);

  const scan = async () => {
    setBusy(true);
    setError(null);
    setStep(null);
    try {
      let reply = await api.scan();
      while ("running" in reply) {
        if (gone.current) return;
        setStep(reply.step ?? null);
        await new Promise((r) => setTimeout(r, ASK_AGAIN_MS));
        if (gone.current) return;
        reply = await api.scan();
      }
      if (gone.current) return;
      setReport(reply);
      setScans((n) => n + 1);
    } catch (e) {
      if (!gone.current) setError(errorText(e));
    } finally {
      if (!gone.current) setBusy(false);
    }
  };

  const from = report && databaseText(report.database);
  const clean = report && report.findings.length === 0;
  return (
    <section className={styles.pane} aria-label={`Vulnerabilities in ${api.image}`}>
      <div className={styles.head}>
        {!report && !busy && <span className={styles.muted}>Not scanned yet. The first scan downloads about 275 MB.</span>}
        {clean && <span className={styles.clean}>No known vulnerabilities · {from}</span>}
        {report && !clean && (
          <span>
            {report.findings.length} known {report.findings.length === 1 ? "vulnerability" : "vulnerabilities"} · {from}
          </span>
        )}
        <button type="button" className={styles.again} disabled={busy} onClick={() => void scan()}>
          {busy ? "Scanning…" : report ? "Scan again" : "Scan"}
        </button>
      </div>
      {busy && (
        <p className={styles.muted} role="status">
          {step ? `Now: ${step}.` : "Scanning in the sandbox VM."} The first scan can take minutes.
        </p>
      )}
      {error && (
        <p className={styles.error} role="alert">
          {error}
        </p>
      )}
      {report?.update_error && (
        <p className={styles.warn} role="status">
          {report.database_note ?? `The database could not be updated: ${report.update_error}`}. Newer vulnerabilities may be missing.
        </p>
      )}
      {report?.summary && <p className={styles.muted}>{factsText(report.summary)}</p>}
      {report && !clean && <Report key={scans} report={report} />}
    </section>
  );
}

/** One image's findings; another image starts afresh, so no result shows under the wrong name. */
export default function ScanPane({ api }: { api: ScanPaneApi }) {
  return <Scan key={api.image} api={api} />;
}

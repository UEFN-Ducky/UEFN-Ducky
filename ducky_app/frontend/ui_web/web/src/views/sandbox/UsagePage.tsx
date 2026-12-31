// Everything that runs, together: the total against the budgets, its charts, then each row by
// use with a Stop. No timer of its own: the shell's visible interval bumps `tick`.
import { useCallback, useEffect, useState } from "react";
import type { SandboxReply } from "../../types/panel";
import { formatMb } from "../../utils/format";
import { RangeSwitch, UseCharts, formatRate, markText, meterTone, type IoFigures, type MetricPoint, type StatsMark, type StatsRange } from "./StatsPane";
import { plainCluster, plainName } from "./plainName";
import styles from "./UsagePage.module.css";

export type UsageBudgetKind = "containers" | "clusters" | "apps";

export interface UsageRow extends IoFigures {
  /** The meter's name; an app's is `<chat>/<app>`. */
  name: string;
  kind: string;
  /** The chat whose sandbox it runs in. */
  sandbox: string;
  budget: UsageBudgetKind;
  cpu_percent: number;
  memory_mb: number;
  limit_mb?: number | null;
  peak_mb: number;
  pids: number;
  series: MetricPoint[];
  marks: StatsMark[];
  /** The name the Sandboxes list gives it, when it is listed. */
  title?: string;
  /** It has ended: there is nothing to stop. */
  ended?: boolean;
}

/** `sandbox_usage(range)`. */
export interface Usage {
  range: StatsRange;
  at_ms: number;
  /** False: the Linux VM is not running, so no container is in `rows`. */
  containers: boolean;
  total: IoFigures & { cpu_percent: number; memory_mb: number; pids: number };
  budgets: { kind: UsageBudgetKind; memory_mb: number; cpus: number; used_mb: number }[];
  rows: UsageRow[];
  series: MetricPoint[];
  history_note?: string;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface UsagePageApi {
  usage(range: StatsRange): Promise<SandboxReply<Usage>>;
  stop(row: UsageRow): Promise<{ ok: boolean; error?: string }>;
  /** Shows the row's details. */
  open(row: UsageRow): void;
}

export type UsageSort = "memory" | "cpu" | "network" | "disk";
const SORTS: Record<UsageSort, string> = { memory: "Memory", cpu: "CPU", network: "Network", disk: "Disk" };
const BUDGETS: Record<UsageBudgetKind, string> = { containers: "Containers", clusters: "Clusters", apps: "Apps" };

/** Both ways together; null when neither is known. */
const both = (a?: number | null, b?: number | null) => (a == null && b == null ? null : (a ?? 0) + (b ?? 0));

const USE: Record<UsageSort, (r: UsageRow) => number | null> = {
  memory: (r) => r.memory_mb,
  cpu: (r) => r.cpu_percent,
  network: (r) => both(r.net_in, r.net_out),
  disk: (r) => both(r.disk_read, r.disk_write),
};

/** Heaviest first; a row whose figure nobody knows goes last, ties by name. */
export function byUse(rows: readonly UsageRow[], sort: UsageSort): UsageRow[] {
  const use = USE[sort];
  return rows.slice().sort((a, b) => (use(b) ?? -1) - (use(a) ?? -1) || a.name.localeCompare(b.name));
}

export function rowName(r: UsageRow): string {
  if (r.title) return r.title;
  const own = r.name.startsWith(`${r.sandbox}/`) ? r.name.slice(r.sandbox.length + 1) : r.name;
  return r.kind === "cluster" ? plainCluster(own) : plainName(own, r.sandbox);
}

const NAMED = 3;

/** "3.4 of 8 GB: shop 2.1, blog 0.9, cluster 0.4": the rows' memory against all budgets. */
export function usageLine(u: Pick<Usage, "rows" | "budgets">): string {
  const used = u.rows.reduce((n, r) => n + r.memory_mb, 0);
  const budget = u.budgets.reduce((n, b) => n + b.memory_mb, 0);
  const inGb = Math.max(used, budget) >= 1024;
  // Under a tenth of a GB in MB: "17 MB of 20 GB", never "0 of 20 GB".
  const fig = (mb: number) => (!inGb ? String(Math.round(mb)) : mb < 102 ? `${Math.round(mb)} MB` : (mb / 1024).toFixed(1).replace(/\.0$/, ""));
  const rows = byUse(u.rows, "memory");
  const parts = rows.slice(0, NAMED).map((r) => `${rowName(r)} ${fig(r.memory_mb)}`);
  if (rows.length > NAMED) parts.push(`${rows.length - NAMED} more ${fig(rows.slice(NAMED).reduce((n, r) => n + r.memory_mb, 0))}`);
  return `${fig(used)}${budget ? ` of ${fig(budget)}` : ""} ${inGb ? "GB" : "MB"}${parts.length ? `: ${parts.join(", ")}` : ""}`;
}

const rowKey = (r: UsageRow) => `${r.sandbox}\n${r.name}`;

export default function UsagePage({ api, tick = 0, now = () => Date.now() / 1000 }: { api: UsagePageApi; tick?: number; now?: () => number }) {
  const [range, setRange] = useState<StatsRange>("10m");
  const [sort, setSort] = useState<UsageSort>("memory");
  const [usage, setUsage] = useState<Usage | null>(null);
  const [error, setError] = useState<string>();
  const [stopError, setStopError] = useState<string>();
  const [stopping, setStopping] = useState<ReadonlySet<string>>(new Set());
  const [again, setAgain] = useState(0);

  useEffect(() => {
    let live = true;
    api.usage(range).then(
      (r) => {
        if (!live) return;
        if (r.ok) {
          setUsage(r);
          setError(undefined);
        } else setError(r.error);
      },
      (e: Error) => live && setError(e.message),
    );
    return () => {
      live = false;
    };
  }, [api, range, tick, again]);

  const stop = useCallback(
    async (row: UsageRow) => {
      const key = rowKey(row);
      setStopping((s) => new Set(s).add(key));
      setStopError(undefined);
      try {
        const r = await api.stop(row);
        if (!r.ok) setStopError(`${rowName(row)}: ${r.error ?? "it could not be stopped."}`);
      } catch (e) {
        setStopError(`${rowName(row)}: ${(e as Error).message}`);
      } finally {
        setStopping((s) => new Set([...s].filter((k) => k !== key)));
        setAgain((n) => n + 1);
      }
    },
    [api],
  );

  const switcher = <RangeSwitch name="usage" range={range} onRange={setRange} />;
  // An answer for another range is not drawn under this one.
  if (!usage || usage.range !== range) {
    return (
      <div className={styles.page}>
        {switcher}
        {error ? <p role="alert">{error}</p> : <p role="status">Measuring…</p>}
      </div>
    );
  }

  const rows = byUse(usage.rows, sort);
  const { total } = usage;
  const to = Math.max(now(), usage.series[usage.series.length - 1]?.at ?? 0);
  const kills = usage.rows.flatMap((r) => r.marks.filter((m) => m.what === "killed")).sort((a, b) => a.at - b.at);
  return (
    <div className={styles.page}>
      {error ? <p role="alert">{error}</p> : null}
      <section aria-label="Total" className={styles.card}>
        <h3 data-testid="usage-line">{usageLine(usage)}</h3>
        <p className={styles.muted} data-testid="usage-total">
          {`CPU ${Math.round(total.cpu_percent)}% · network ${formatRate(total.net_in)} in, ${formatRate(total.net_out)} out · disk ${formatRate(total.disk_read)} read, ${formatRate(total.disk_write)} written · ${total.pids} processes`}
        </p>
        <div className={styles.budgets}>
          {usage.budgets.map((b) => (
            <div key={b.kind} className={styles.budget}>
              <span>
                {BUDGETS[b.kind]} <b>{b.memory_mb ? `${formatMb(b.used_mb)} of ${formatMb(b.memory_mb)}` : formatMb(b.used_mb)}</b>
              </span>
              {b.memory_mb ? (
                <span className={styles.bar} role="meter" aria-label={`${BUDGETS[b.kind]} memory`} aria-valuemin={0} aria-valuemax={b.memory_mb} aria-valuenow={b.used_mb}>
                  <i className={styles[meterTone(b.used_mb, b.memory_mb)]} style={{ width: `${Math.min(100, (b.used_mb / b.memory_mb) * 100)}%` }} />
                </span>
              ) : null}
            </div>
          ))}
        </div>
        {usage.containers ? null : <p className={styles.muted}>Containers are not measured: the Linux VM is not running.</p>}
      </section>

      <section aria-label="Rows" className={styles.card}>
        <div className={styles.head}>
          <h3>By use</h3>
          <label className={styles.muted}>
            Sort{" "}
            <select value={sort} onChange={(e) => setSort(e.target.value as UsageSort)}>
              {(Object.keys(SORTS) as UsageSort[]).map((s) => (
                <option key={s} value={s}>{SORTS[s]}</option>
              ))}
            </select>
          </label>
        </div>
        {stopError ? <p role="alert">{stopError}</p> : null}
        {rows.length ? (
          <div className={styles.scroll}>
            <table className={styles.table}>
              <thead>
                <tr>
                  <th>Name</th>
                  <th>CPU</th>
                  <th>Memory</th>
                  <th>Network in / out</th>
                  <th>Disk read / written</th>
                  <th>Processes</th>
                  <th aria-label="Actions" />
                </tr>
              </thead>
              <tbody>
                {rows.map((r) => {
                  const busy = stopping.has(rowKey(r));
                  return (
                    <tr key={rowKey(r)} data-testid="usage-row">
                      <td>
                        <button type="button" className={styles.name} onClick={() => api.open(r)}>{rowName(r)}</button>{" "}
                        <span className={styles.chip}>{r.kind}</span>
                      </td>
                      <td data-label="CPU">{`${Math.round(r.cpu_percent)}%`}</td>
                      <td data-label="Memory">{r.limit_mb ? `${formatMb(r.memory_mb)} of ${formatMb(r.limit_mb)}` : formatMb(r.memory_mb)}</td>
                      <td data-label="Network in / out">{`${formatRate(r.net_in)} / ${formatRate(r.net_out)}`}</td>
                      <td data-label="Disk read / written">{`${formatRate(r.disk_read)} / ${formatRate(r.disk_write)}`}</td>
                      <td data-label="Processes">{r.pids}</td>
                      <td>
                        {r.ended ? <span className={styles.muted}>ended</span> : (
                          <button type="button" disabled={busy} aria-label={`Stop ${rowName(r)}`} onClick={() => void stop(r)}>{busy ? "Stopping…" : "Stop"}</button>
                        )}
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        ) : (
          <p className={styles.muted}>Nothing is running.</p>
        )}
      </section>

      <section aria-label="Over time" className={styles.card}>
        <div className={styles.head}>
          <h3>Over time</h3>
          {switcher}
        </div>
        <UseCharts lines={[{ id: "total", name: "Total", points: usage.series }]} range={range} to={to} marks={kills} />
        {rows.some((r) => r.marks.length) ? (
          <ul className={styles.marks} aria-label="What happened">
            {rows.flatMap((r) => r.marks.map((m) => ({ m, name: m.name === r.name ? rowName(r) : plainName(m.name, r.sandbox), key: `${rowKey(r)}\n${m.at}\n${m.what}\n${m.name}` })))
              .sort((a, b) => b.m.at - a.m.at)
              .slice(0, 20)
              .map(({ m, name, key }) => <li key={key}>{markText({ ...m, name }, range)}</li>)}
          </ul>
        ) : null}
        {usage.history_note ? <p className={styles.muted}>{usage.history_note}</p> : null}
      </section>
    </div>
  );
}

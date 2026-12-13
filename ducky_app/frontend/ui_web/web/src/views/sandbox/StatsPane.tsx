// Sandbox tab memory and CPU (S8.27): a meter line per row, header sums, a sort,
// one totals line, and the detail pane's Stats page (10 min, 1 hour or 24 hours of
// history, S8.33c; a cluster also lists its pods).
// No timer of its own: the shell's 5 s setVisibleInterval bumps `tick`, so a
// hidden tab asks nothing. History is asked only while the Stats page is open.
import { useEffect, useMemo, useState } from "react";
import { RichChart } from "../../components/rich-content/RichChart";
import type { SandboxMetricPoint, SandboxReply, SandboxRow } from "../../types/panel";
import { sandboxMeterMissing } from "../../types/sandboxFixtures";
import styles from "./StatsPane.module.css";

export type StatsSort = "name" | "memory" | "cpu";
export type MeterTone = "ok" | "warn" | "high";
export type StatsRange = "10m" | "1h" | "24h";
export const RANGE_LABELS: Record<StatsRange, string> = { "10m": "10 min", "1h": "1 hour", "24h": "24 hours" };
export const RANGE_SECONDS: Record<StatsRange, number> = { "10m": 600, "1h": 3600, "24h": 86400 };
/** `range` is the backend's `range`; `history_note` says how long history is kept. */
export type MetricsFetch = (
  rowIds: string[],
  since?: number,
  range?: StatsRange,
) => Promise<SandboxReply<{ series: Record<string, SandboxMetricPoint[]>; history_note?: string }>>;

export const HISTORY_SECONDS = RANGE_SECONDS["10m"];
const DASH = "—";

export function formatMb(mb: number): string {
  return mb >= 1024 ? `${(mb / 1024).toFixed(1)} GB` : `${Math.round(mb)} MB`;
}

/** Amber from 80% of the cap, red from 95%. */
export function meterTone(usedMb: number, capMb: number): MeterTone {
  const f = usedMb / capMb;
  return f >= 0.95 ? "high" : f >= 0.8 ? "warn" : "ok";
}

interface Use {
  memory_mb: number;
  cpu_percent: number;
}

function liveMeter(row: SandboxRow): Use | null {
  return sandboxMeterMissing(row) ? null : row.meter!;
}

/** A row's use: its own meter, else the sum of its children's; null = nothing measured. */
export function rowUse(row: SandboxRow, children: readonly SandboxRow[]): Use | null {
  const own = liveMeter(row);
  if (own) return own;
  return sumUse(children.map(liveMeter));
}

function sumUse(uses: (Use | null)[]): Use | null {
  const live = uses.filter((u): u is Use => u !== null);
  if (!live.length) return null;
  return live.reduce((a, u) => ({ memory_mb: a.memory_mb + u.memory_mb, cpu_percent: a.cpu_percent + u.cpu_percent }), {
    memory_mb: 0,
    cpu_percent: 0,
  });
}

export function meterText(use: Use | null, capMb?: number): string {
  const cpu = use ? `CPU ${Math.round(use.cpu_percent)}%` : `CPU ${DASH}`;
  const mem = use ? formatMb(use.memory_mb) : DASH;
  return capMb ? `${cpu} · ${mem} of ${formatMb(capMb)}` : `${cpu} · ${mem}`;
}

export function sortRows<R extends SandboxRow>(rows: readonly R[], by: StatsSort, use: (r: R) => Use | null = liveMeter): R[] {
  const out = rows.slice();
  if (by === "name") return out.sort((a, b) => a.name.localeCompare(b.name));
  const key = by === "memory" ? "memory_mb" : "cpu_percent";
  // Unmeasured rows sink to the bottom; ties fall back to name.
  return out.sort((a, b) => (use(b)?.[key] ?? -1) - (use(a)?.[key] ?? -1) || a.name.localeCompare(b.name));
}

/** The row's second line: state, ports, then CPU and memory against its cap with a thin bar. */
export function RowMeter({ row, use = liveMeter(row) }: { row: SandboxRow; use?: Use | null }) {
  const cap = row.limits?.memory_mb;
  const tone = use && cap ? meterTone(use.memory_mb, cap) : "ok";
  const ports = row.ports?.length ? ` · ${row.ports.map((p) => `:${p}`).join(" ")}` : "";
  return (
    <div className={styles.meter} data-testid={`meter-${row.id}`} data-tone={tone}>
      <span className={styles.meterText}>{`${row.state}${ports} · ${meterText(use, cap)}`}</span>
      {use && cap ? (
        <span className={styles.bar} role="meter" aria-valuemin={0} aria-valuemax={cap} aria-valuenow={use.memory_mb} aria-label="Memory">
          <span className={`${styles.fill} ${styles[tone]}`} style={{ width: `${Math.min(100, (use.memory_mb / cap) * 100)}%` }} />
        </span>
      ) : null}
    </div>
  );
}

export interface TotalsProps {
  rows: readonly SandboxRow[];
  os?: "windows" | "macos" | "linux";
  vmMemoryMb?: number | null;
  pcFreeMb?: number | null;
}

function topLevel(rows: readonly SandboxRow[]) {
  const ids = new Set(rows.map((r) => r.id));
  const kids = new Map<string, SandboxRow[]>();
  const tops: SandboxRow[] = [];
  for (const r of rows) {
    if (r.parent_id && ids.has(r.parent_id)) kids.set(r.parent_id, [...(kids.get(r.parent_id) ?? []), r]);
    else tops.push(r);
  }
  return { tops, kids };
}

export function totalsText({ rows, os, vmMemoryMb, pcFreeMb }: TotalsProps): string {
  const { tops, kids } = topLevel(rows);
  const sum = sumUse(tops.map((r) => rowUse(r, kids.get(r.id) ?? [])));
  const parts = [`Sandboxes: ${sum ? `${formatMb(sum.memory_mb)}, ${Math.round(sum.cpu_percent)}% CPU` : DASH}`];
  if (vmMemoryMb != null) {
    parts.push(`${os === "windows" ? "Linux VM (shared with your own WSL)" : "Linux VM"} ${formatMb(vmMemoryMb)}`);
  }
  if (pcFreeMb != null) parts.push(`PC ${formatMb(pcFreeMb)} free`);
  return parts.join(" · ");
}

export interface PodFigure {
  name: string;
  cpu_percent?: number;
  memory_mb?: number;
}
export type PodsFetch = (rowId: string, signal: AbortSignal) => Promise<PodFigure[]>;

export interface StatsPageProps {
  row: SandboxRow;
  /** A stack's services: one line each. */
  services?: readonly SandboxRow[];
  metrics?: MetricsFetch;
  /** A cluster's pods, heaviest first as the backend sends them. */
  pods?: PodsFetch;
  /** Bumped by the shell's 5 s visible interval. */
  tick?: number;
  /** Unix seconds; tests pin it. */
  now?: () => number;
}

function peak(points: SandboxMetricPoint[][], key: keyof Use): number | null {
  const all = points.flat().map((p) => p[key]);
  return all.length ? Math.max(...all) : null;
}

const timeLabel = (at: number, range: StatsRange) => {
  const t = new Date(at * 1000).toTimeString();
  return range === "10m" ? t.slice(0, 8) : t.slice(0, 5);
};

/** A cluster's pods; a failed read offers Retry. Asked on open and on each tick. */
function PodTable({ rowId, pods, tick }: { rowId: string; pods: PodsFetch; tick: number }) {
  const [list, setList] = useState<{ rowId: string; pods: PodFigure[] } | null>(null);
  const [error, setError] = useState<string>();
  const [retry, setRetry] = useState(0);

  useEffect(() => {
    const ac = new AbortController();
    pods(rowId, ac.signal).then(
      (p) => {
        if (ac.signal.aborted) return;
        setList({ rowId, pods: p });
        setError(undefined);
      },
      (e: Error) => !ac.signal.aborted && setError(e.message),
    );
    return () => ac.abort();
  }, [pods, rowId, tick, retry]);

  if (error) {
    return (
      <div className={styles.note} role="status">
        {`Pods: ${error} `}
        <button type="button" onClick={() => setRetry((n) => n + 1)}>Retry</button>
      </div>
    );
  }
  if (!list || list.rowId !== rowId) return <div className={styles.note}>{DASH}</div>;
  return (
    <table className={styles.pods} data-testid="pods">
      <thead>
        <tr>
          <th>Pod</th>
          <th>CPU</th>
          <th>Memory</th>
        </tr>
      </thead>
      <tbody>
        {list.pods.map((p) => (
          <tr key={p.name}>
            <td>{p.name}</td>
            <td>{p.cpu_percent == null ? DASH : `${Math.round(p.cpu_percent)}%`}</td>
            <td>{p.memory_mb == null ? DASH : formatMb(p.memory_mb)}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

/** The detail pane's Stats page: CPU % and memory MB over 10 minutes, an hour or a day. */
export function StatsPage({ row, services, metrics, pods, tick = 0, now = () => Date.now() / 1000 }: StatsPageProps) {
  const ids = useMemo(
    () => (row.kind === "stack" && services?.length ? services.map((s) => s.id) : [row.id]),
    [row.id, row.kind, services],
  );
  const [range, setRange] = useState<StatsRange>("10m");
  // Each answer carries the rows and range it was for; any other is late and not drawn.
  const key = `${ids.join(",")}|${range}`;
  const [answer, setAnswer] = useState<{ key: string; series: Record<string, SandboxMetricPoint[]>; note?: string } | null>(null);
  const [error, setError] = useState<string>();

  useEffect(() => {
    if (!metrics) return;
    let live = true;
    metrics(ids, Math.floor(now()) - RANGE_SECONDS[range], range).then(
      (r) => {
        if (!live) return;
        if (r.ok) {
          setAnswer({ key, series: r.series, note: r.history_note });
          setError(undefined);
        } else setError(r.error);
      },
      (e: Error) => live && setError(e.message),
    );
    return () => {
      live = false;
    };
    // `now` is a clock, not an input; `key` follows ids and range.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [metrics, ids, range, tick]);

  const switcher = (
    <fieldset className={styles.range} role="radiogroup" aria-label="Range">
      {(Object.keys(RANGE_LABELS) as StatsRange[]).map((r) => (
        <label key={r}>
          <input type="radio" name={`stats-range-${row.id}`} value={r} checked={range === r} onChange={() => setRange(r)} />
          {RANGE_LABELS[r]}
        </label>
      ))}
    </fieldset>
  );
  const podTable = row.kind === "cluster" && pods ? <PodTable rowId={row.id} pods={pods} tick={tick} /> : null;

  if (error || !answer || answer.key !== key) {
    return (
      <div className={styles.stats} data-testid="stats-page">
        {switcher}
        {error ? <div className={styles.note} role="status">{error}</div> : <div className={styles.note}>{DASH}</div>}
        {podTable}
      </div>
    );
  }

  const series = answer.series;
  const names = new Map((services ?? []).map((s) => [s.id, s.name]));
  const lines = ids.map((id) => ({ id, name: names.get(id) ?? row.name, points: series[id] ?? [] }));
  const longest = lines.reduce((a, l) => (l.points.length > a.length ? l.points : a), [] as SandboxMetricPoint[]);
  const labels = longest.map((p) => timeLabel(p.at, range));
  const span = RANGE_LABELS[range].replace(/^10 min$/, "10 minutes");
  const chart = (key: keyof Use, title: string, unit: string) => (
    <RichChart
      spec={{
        type: "line",
        title,
        unit,
        labels,
        series: lines.map((l) => ({ name: lines.length > 1 ? l.name : undefined, data: l.points.map((p) => p[key]) })),
      }}
    />
  );
  const cap = row.limits;
  const pm = peak(lines.map((l) => l.points), "memory_mb");
  const pc = peak(lines.map((l) => l.points), "cpu_percent");
  return (
    <div className={styles.stats} data-testid="stats-page">
      {switcher}
      <div className={styles.note}>
        {`Peak ${pc == null ? DASH : `${Math.round(pc)}%`} CPU · ${pm == null ? DASH : formatMb(pm)}`}
        {cap ? ` · cap ${cap.cpus} CPU${cap.cpus === 1 ? "" : "s"}, ${formatMb(cap.memory_mb)}` : ""}
      </div>
      {chart("cpu_percent", `CPU (last ${span})`, "%")}
      {chart("memory_mb", `Memory (last ${span})`, "MB")}
      {answer.note ? <p className={styles.note} data-testid="history-note">{answer.note}</p> : null}
      {podTable}
    </div>
  );
}

export interface StatsPaneProps extends TotalsProps {
  selectedId?: string | null;
  onSelect?(id: string): void;
  /** The detail pane's open page; history is asked only on "stats". */
  detailPage?: string;
  metrics?: MetricsFetch;
  pods?: PodsFetch;
  tick?: number;
  now?: () => number;
}

/** Rows with their meters, grouped under their sandbox/stack header, plus the Stats page for the selection. */
export default function StatsPane({ rows, os, vmMemoryMb, pcFreeMb, selectedId, onSelect, detailPage, metrics, pods, tick, now }: StatsPaneProps) {
  const [sort, setSort] = useState<StatsSort>("name");
  const { tops, kids } = useMemo(() => topLevel(rows), [rows]);
  const useOf = (r: SandboxRow) => rowUse(r, kids.get(r.id) ?? []);
  const selected = rows.find((r) => r.id === selectedId);

  return (
    <div className={styles.pane}>
      <div className={styles.totals} data-testid="stats-totals">{totalsText({ rows, os, vmMemoryMb, pcFreeMb })}</div>
      <label className={styles.sort}>
        Sort
        <select value={sort} onChange={(e) => setSort(e.target.value as StatsSort)}>
          <option value="name">Name</option>
          <option value="memory">Memory</option>
          <option value="cpu">CPU</option>
        </select>
      </label>
      <ul className={styles.list}>
        {sortRows(tops, sort, useOf).map((top) => {
          const children = kids.get(top.id) ?? [];
          return (
            <li key={top.id} data-testid={`row-${top.id}`} aria-selected={top.id === selectedId}>
              <button type="button" className={styles.name} onClick={() => onSelect?.(top.id)}>{top.name}</button>
              <RowMeter row={top} use={useOf(top)} />
              {children.length ? (
                <ul className={styles.list}>
                  {sortRows(children, sort).map((c) => (
                    <li key={c.id} data-testid={`row-${c.id}`} aria-selected={c.id === selectedId}>
                      <button type="button" className={styles.name} onClick={() => onSelect?.(c.id)}>{`${top.name}/${c.name}`}</button>
                      <RowMeter row={c} />
                    </li>
                  ))}
                </ul>
              ) : null}
            </li>
          );
        })}
      </ul>
      {selected && detailPage === "stats" ? (
        <StatsPage row={selected} services={kids.get(selected.id)} metrics={metrics} pods={pods} tick={tick} now={now} />
      ) : null}
    </div>
  );
}

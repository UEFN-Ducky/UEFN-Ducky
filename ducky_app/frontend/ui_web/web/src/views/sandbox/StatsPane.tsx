// Sandbox tab memory and CPU (S8.27): a meter line per row, header sums, a sort,
// one totals line, and the detail pane's Stats page (memory, CPU, network and disk over
// 10 minutes to 7 days, S8.33c; a cluster also lists its pods).
// No timer of its own: the shell's 5 s setVisibleInterval bumps `tick`, so a
// hidden tab asks nothing. History is asked only while the Stats page is open.
import { useEffect, useMemo, useState } from "react";
import type { SandboxMetricPoint, SandboxReply, SandboxRow } from "../../types/panel";
import { sandboxMeterMissing } from "../../types/sandboxFixtures";
import { plainName } from "./plainName";
import styles from "./StatsPane.module.css";

export type StatsSort = "name" | "memory" | "cpu";
export type MeterTone = "ok" | "warn" | "high";
export type StatsRange = "10m" | "1h" | "24h" | "7d";
export const RANGE_LABELS: Record<StatsRange, string> = { "10m": "10 minutes", "1h": "1 hour", "24h": "24 hours", "7d": "7 days" };
export const RANGE_SECONDS: Record<StatsRange, number> = { "10m": 600, "1h": 3600, "24h": 86400, "7d": 604800 };

/** Network and disk, bytes a second; null or absent = not known (a walled program has none). */
export interface IoFigures {
  net_in?: number | null;
  net_out?: number | null;
  disk_read?: number | null;
  disk_write?: number | null;
}
export type MetricPoint = SandboxMetricPoint & IoFigures;
/** Something that happened to a row's container; `at` in seconds. */
export interface StatsMark {
  at: number;
  name: string;
  what: "start" | "restart" | "stop" | "killed";
}
/** `range` is the backend's `range`; `history_note` says how long history is kept. */
export type MetricsFetch = (
  rowIds: string[],
  since?: number,
  range?: StatsRange,
) => Promise<SandboxReply<{ series: Record<string, MetricPoint[]>; history_note?: string; marks?: Record<string, StatsMark[]> }>>;

export const HISTORY_SECONDS = RANGE_SECONDS["10m"];
const DASH = "—";

export function formatMb(mb: number): string {
  return mb >= 1024 ? `${(mb / 1024).toFixed(1).replace(/\.0$/, "")} GB` : `${Math.round(mb)} MB`;
}

/** "2.1 MB/s"; a dash for a figure nobody measured, never 0. */
export function formatRate(bytes: number | null | undefined): string {
  if (bytes == null) return DASH;
  if (bytes >= 0.1 * 1024 * 1024) return `${(bytes / 1024 / 1024).toFixed(1).replace(/\.0$/, "")} MB/s`;
  return bytes >= 1024 ? `${Math.round(bytes / 1024)} KB/s` : `${Math.round(bytes)} B/s`;
}

/** Amber from 80% of the cap, red from 90%. */
export function meterTone(usedMb: number, capMb: number): MeterTone {
  const f = usedMb / capMb;
  return f >= 0.9 ? "high" : f >= 0.8 ? "warn" : "ok";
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

/** The highest total of all lines together, and when. Lines are read at the same moments, so the
 *  last points line up. */
export function peakOf(lines: readonly SandboxMetricPoint[][], key: keyof Use): { value: number; at: number } | null {
  let top: { value: number; at: number } | null = null;
  const longest = Math.max(0, ...lines.map((l) => l.length));
  for (let back = 1; back <= longest; back++) {
    const here = lines.map((l) => l[l.length - back]).filter((p): p is SandboxMetricPoint => !!p);
    const value = here.reduce((n, p) => n + p[key], 0);
    if (!top || value > top.value) top = { value, at: here[0].at };
  }
  return top;
}

const clock = (at: number) => new Date(at * 1000).toTimeString().slice(0, 5);
const weekday = (at: number) => new Date(at * 1000).toLocaleDateString(undefined, { weekday: "short" });
/** A moment as its range needs it: over 7 days the time alone names no day. */
const moment = (at: number, range: StatsRange) => (range === "7d" ? `${weekday(at)} ${clock(at)}` : clock(at));

/** A round top for an axis, a little above `most`, and its lines. */
export function axis(most: number, least: number): number[] {
  const want = Math.max(most, least);
  const unit = 10 ** Math.floor(Math.log10(want));
  const step = [0.1, 0.2, 0.25, 0.5, 1, 2, 2.5].map((s) => s * unit).find((s) => want / s <= 4) ?? unit * 2.5;
  return Array.from({ length: Math.ceil(want / step) + 1 }, (_, i) => Math.round(i * step * 100) / 100);
}

export interface UseLine {
  id: string;
  name: string;
  points: MetricPoint[];
}
interface ChartLine {
  id: string;
  name: string;
  points: { at: number; value: number }[];
}

/** One figure of all lines together, oldest first. A moment nobody knows it at is left out. */
export function ioLine(lines: readonly MetricPoint[][], key: keyof IoFigures): { at: number; value: number }[] {
  const out: { at: number; value: number }[] = [];
  const longest = Math.max(0, ...lines.map((l) => l.length));
  for (let back = longest; back >= 1; back--) {
    const known = lines.map((l) => l[l.length - back]).filter((p) => p?.[key] != null);
    if (known.length) out.push({ at: known[0].at, value: known.reduce((n, p) => n + p[key]!, 0) });
  }
  return out;
}

const MARK_TEXT: Record<StatsMark["what"], string> = { start: "started", restart: "restarted", stop: "stopped", killed: "killed by its memory cap" };
export function markText(m: StatsMark, range: StatsRange): string {
  return `${m.name} ${MARK_TEXT[m.what]} at ${moment(m.at, range)}`;
}
const W = 620;
const LEFT = 34;
const RIGHT = 6;
const FOOT = 16;
const COLORS = 5;

/** One figure over a range: its lines, what happened, and the cap one of them is near. */
function UseChart({ title, lines, height, least, from, to, range, cap, marks = [] }: {
  title: string;
  lines: readonly ChartLine[];
  height: number;
  /** The axis reaches at least this far. */
  least: number;
  from: number;
  to: number;
  range: StatsRange;
  cap?: { label: string; value: number };
  marks?: readonly StatsMark[];
}) {
  const most = Math.max(cap?.value ?? 0, ...lines.flatMap((l) => l.points.map((p) => p.value)));
  const ticks = axis(most, least);
  const top = ticks[ticks.length - 1];
  const plot = height - FOOT - 4;
  const x = (at: number) => LEFT + ((Math.min(to, Math.max(from, at)) - from) / (to - from)) * (W - LEFT - RIGHT);
  const y = (v: number) => 4 + plot - (Math.min(v, top) / top) * plot;
  const times = [0, 1, 2, 3, 4, 5, 6].map((i) => from + ((to - from) * i) / 6);
  return (
    <figure className={styles.chart}>
      <figcaption>
        {title}
        {lines.length > 1 ? lines.map((l, i) => (
          <span key={l.id} className={styles.legend}><i className={styles[`c${i % COLORS}`]} />{l.name}</span>
        )) : null}
      </figcaption>
      <svg viewBox={`0 0 ${W} ${height}`} role="img" aria-label={title}>
        {ticks.map((t) => (
          <g key={t}>
            <line className={styles.grid} x1={LEFT} x2={W - RIGHT} y1={y(t)} y2={y(t)} />
            <text x={LEFT - 6} y={y(t) + 3} textAnchor="end">{t}</text>
          </g>
        ))}
        {times.map((at, i) => (
          <text key={i} x={x(at)} y={height - 3} textAnchor={i === 0 ? "start" : i === 6 ? "end" : "middle"}>{i === 6 ? "now" : range === "7d" ? weekday(at) : clock(at)}</text>
        ))}
        {marks.filter((m) => m.at >= from).map((m, i) => (
          <line key={`${m.at}-${m.name}-${i}`} data-mark={m.what} className={m.what === "killed" ? styles.capLine : styles.grid} x1={x(m.at)} x2={x(m.at)} y1={4} y2={4 + plot}>
            <title>{markText(m, range)}</title>
          </line>
        ))}
        {lines.map((l, i) => (
          <polyline key={l.id} className={`${styles.line} ${styles[`c${(lines.length > 1 ? i : 1) % COLORS}`]}`}
            points={l.points.filter((p) => p.at >= from).map((p) => `${x(p.at).toFixed(1)},${y(p.value).toFixed(1)}`).join(" ")} />
        ))}
        {cap ? (<>
          <line className={styles.capLine} x1={LEFT} x2={W - RIGHT} y1={y(cap.value)} y2={y(cap.value)} />
          <text className={styles.capText} x={LEFT + 6} y={y(cap.value) - 4}>{cap.label}</text>
        </>) : null}
      </svg>
    </figure>
  );
}

/** The line closest to its memory cap, once it has been at half of it. */
function nearCap(lines: readonly UseLine[], capOf: (id: string) => number | undefined) {
  let near: { label: string; value: number; share: number } | undefined;
  for (const l of lines) {
    const value = capOf(l.id);
    if (!value) continue;
    const share = Math.max(0, ...l.points.map((p) => p.memory_mb)) / value;
    if (share >= 0.5 && share > (near?.share ?? 0)) near = { label: `${lines.length > 1 ? `${l.name} ` : ""}cap ${formatMb(value)}`, value, share };
  }
  return near;
}

/** Bytes a second in the unit its highest needs. */
function rateUnit(lines: readonly ChartLine[]): { unit: string; lines: ChartLine[] } {
  const most = Math.max(0, ...lines.flatMap((l) => l.points.map((p) => p.value)));
  const [unit, by] = most >= 1024 * 1024 ? (["MB/s", 1024 * 1024] as const) : (["KB/s", 1024] as const);
  return { unit, lines: lines.map((l) => ({ ...l, points: l.points.map((p) => ({ at: p.at, value: p.value / by })) })) };
}

const IO_CHARTS = [
  { title: "Network", parts: [["net_in", "in"], ["net_out", "out"]] },
  { title: "Disk", parts: [["disk_read", "read"], ["disk_write", "written"]] },
] as const;

/** Memory, CPU, network and disk under each other. Network and disk are all lines together;
 *  where nobody measures them a sentence stands instead of a line at 0. */
export function UseCharts({ lines, range, to, cap, marks = [] }: {
  lines: readonly UseLine[];
  range: StatsRange;
  to: number;
  cap?: { label: string; value: number };
  marks?: readonly StatsMark[];
}) {
  const at = { range, to, from: to - RANGE_SECONDS[range] };
  const of = (field: keyof Use): ChartLine[] => lines.map((l) => ({ id: l.id, name: l.name, points: l.points.map((p) => ({ at: p.at, value: p[field] })) }));
  const all = lines.map((l) => l.points);
  const io = IO_CHARTS.map(({ title, parts }) => ({ title, lines: parts.map(([key, name]) => ({ id: key, name, points: ioLine(all, key) })) }));
  const unknown = io.filter((c) => c.lines.every((l) => !l.points.length)).map((c) => c.title);
  const shown = marks.filter((m) => m.at >= at.from).map((m) => ({ ...m, name: plainName(m.name) }));
  return (
    <>
      <UseChart {...at} lines={of("memory_mb")} title="Memory (MB)" height={150} least={100} cap={cap} marks={shown} />
      <UseChart {...at} lines={of("cpu_percent")} title="CPU (%)" height={110} least={100} marks={shown} />
      {io.filter((c) => !unknown.includes(c.title)).map((c) => {
        const r = rateUnit(c.lines);
        return <UseChart key={c.title} {...at} lines={r.lines} title={`${c.title} (${r.unit})`} height={110} least={1} marks={shown} />;
      })}
      {unknown.length ? <p className={styles.note} data-testid="io-unknown">{`${unknown.join(" and ")}: not known here.`}</p> : null}
      {shown.length ? (
        <p className={styles.note} data-testid="marks">{shown.slice(-5).map((m) => markText(m, range)).join(" · ")}</p>
      ) : null}
    </>
  );
}

/** 10 minutes to 7 days. `name` keeps two switches on one page apart. */
export function RangeSwitch({ name, range, onRange }: { name: string; range: StatsRange; onRange(r: StatsRange): void }) {
  return (
    <fieldset className={styles.range} role="radiogroup" aria-label="Range">
      {(Object.keys(RANGE_LABELS) as StatsRange[]).map((r) => (
        <label key={r} className={range === r ? styles.on : undefined}>
          <input type="radio" name={`stats-range-${name}`} value={r} checked={range === r} onChange={() => onRange(r)} />
          {RANGE_LABELS[r]}
        </label>
      ))}
    </fieldset>
  );
}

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

/** The detail pane's Stats page: memory, CPU, network and disk over 10 minutes to 7 days. */
export function StatsPage({ row, services, metrics, pods, tick = 0, now = () => Date.now() / 1000 }: StatsPageProps) {
  const ids = useMemo(
    () => (row.kind === "stack" && services?.length ? services.map((s) => s.id) : [row.id]),
    [row.id, row.kind, services],
  );
  const [range, setRange] = useState<StatsRange>("10m");
  // Each answer carries the rows and range it was for; any other is late and not drawn.
  const key = `${ids.join(",")}|${range}`;
  const [answer, setAnswer] = useState<{ key: string; series: Record<string, MetricPoint[]>; marks?: Record<string, StatsMark[]>; note?: string } | null>(null);
  const [error, setError] = useState<string>();

  useEffect(() => {
    if (!metrics) return;
    let live = true;
    metrics(ids, Math.floor(now()) - RANGE_SECONDS[range], range).then(
      (r) => {
        if (!live) return;
        if (r.ok) {
          setAnswer({ key, series: r.series, marks: r.marks, note: r.history_note });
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

  const switcher = <RangeSwitch name={row.id} range={range} onRange={setRange} />;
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
  const to = Math.max(now(), ...lines.map((l) => l.points[l.points.length - 1]?.at ?? 0));
  const marks = ids.flatMap((id) => answer.marks?.[id] ?? []).sort((a, b) => a.at - b.at);
  const limitsOf = new Map([row, ...(services ?? [])].map((r) => [r.id, r.limits]));
  const caps = lines.map((l) => ({ name: l.name, cap: limitsOf.get(l.id) })).filter((c) => c.cap);
  const pm = peakOf(lines.map((l) => l.points), "memory_mb");
  const pc = peakOf(lines.map((l) => l.points), "cpu_percent");
  return (
    <div className={styles.stats} data-testid="stats-page">
      <div className={styles.head}>
        {switcher}
        <span className={styles.note}>
          {pm ? <>peak <b>{formatMb(pm.value)}</b> at {moment(pm.at, range)}</> : "nothing measured yet"}
          {pc ? ` · ${Math.round(pc.value)}% CPU` : ""}
          {caps.length ? ` · ${lines.length > 1 ? `caps: ${caps.map((c) => `${c.name} ${formatMb(c.cap!.memory_mb)}`).join(", ")}`
            : `cap ${formatMb(caps[0].cap!.memory_mb)}, ${caps[0].cap!.cpus} core${caps[0].cap!.cpus === 1 ? "" : "s"}`}` : ""}
        </span>
      </div>
      <UseCharts lines={lines} range={range} to={to} marks={marks} cap={nearCap(lines, (id) => limitsOf.get(id)?.memory_mb)} />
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
      {tops.length ? null : <p className={styles.note} role="status">Nothing to measure now. An app, a container or a project shows its memory and CPU here.</p>}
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

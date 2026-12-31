// The small live graphs of the Sandboxes list: ten minutes of a row's CPU or memory, seeded once
// from the backend's own history and carried on by the figures each poll brings anyway.
import { useEffect, useRef, useState } from "react";
import type { SandboxRow } from "../../types/panel";
import { isRunning } from "./sandboxApi";
import { HISTORY_SECONDS, type MetricsFetch } from "./StatsPane";

export interface TrailPoint {
  at: number;
  cpu_percent: number;
  memory_mb: number;
}
export type Trails = ReadonlyMap<string, readonly TrailPoint[]>;
/** Drawn in a few dozen pixels: more points than this can't be told apart. */
const MOST = 120;

/** `points` with `next` after them: in order, each moment once, the last ten minutes. */
export function joinTrail(points: readonly TrailPoint[], next: readonly TrailPoint[]): TrailPoint[] {
  const all = [...new Map([...points, ...next].map((p) => [p.at, p])).values()].sort((a, b) => a.at - b.at);
  const from = (all[all.length - 1]?.at ?? 0) - HISTORY_SECONDS;
  return all.filter((p) => p.at >= from).slice(-MOST);
}

/** Several trails as one: every row is measured at the same moments. */
export function sumTrails(trails: readonly (readonly TrailPoint[] | undefined)[]): TrailPoint[] {
  const at = new Map<number, TrailPoint>();
  for (const p of trails.flatMap((t) => t ?? [])) {
    const sum = at.get(p.at);
    at.set(p.at, { at: p.at, cpu_percent: p.cpu_percent + (sum?.cpu_percent ?? 0), memory_mb: p.memory_mb + (sum?.memory_mb ?? 0) });
  }
  return joinTrail([], [...at.values()]);
}

/** The trails of the measured rows, by their id. A stack has none of its own: it is its services'. */
export function useTrails(all: readonly SandboxRow[], at: number | undefined, fetch: MetricsFetch): Trails {
  const [trails, setTrails] = useState<Trails>(new Map());
  const asked = useRef(new Set<string>());
  const rows = all.filter((r) => r.kind !== "stack" && isRunning(r) && r.meter);

  useEffect(() => {
    if (!at) return;
    setTrails((old) => {
      // What ended stays until it is ten minutes old: it is part of what everything together used.
      const next = new Map([...old].filter(([, t]) => (t[t.length - 1]?.at ?? 0) > at - HISTORY_SECONDS));
      for (const r of rows) next.set(r.id, joinTrail(old.get(r.id) ?? [], [{ at, cpu_percent: r.meter!.cpu_percent, memory_mb: r.meter!.memory_mb }]));
      return next;
    });
    // One step per measurement: `at` is its moment, the rows come with it.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [at]);

  const fresh = rows.filter((r) => !asked.current.has(r.id)).map((r) => r.id).join("\n");
  useEffect(() => {
    if (!fresh) return;
    const ids = fresh.split("\n");
    for (const id of ids) asked.current.add(id);
    let live = true;
    void fetch(ids, Math.floor(Date.now() / 1000) - HISTORY_SECONDS, "10m").then(
      (r) => {
        if (!live || !r.ok) return;
        setTrails((old) => {
          const next = new Map(old);
          for (const id of ids) if (r.series[id]?.length) next.set(id, joinTrail(r.series[id], old.get(id) ?? []));
          return next;
        });
      },
      () => undefined, // The graph then starts now.
    );
    return () => void (live = false);
  }, [fresh, fetch]);

  return trails;
}

const W = 64;
const H = 18;

/** One figure as a filled line. `floor`: what the height stands for at least, so 1% never looks like 100%. */
export function Trail({ points, of, floor, className = "" }: { points: readonly TrailPoint[] | undefined; of: "cpu_percent" | "memory_mb"; floor: number; className?: string }) {
  const line = points ?? [];
  const last = line[line.length - 1];
  const from = last ? Math.min(line[0].at, last.at - 60) : 0;
  const top = Math.max(floor, ...line.map((p) => p[of])) * 1.1;
  const xy = line.map((p) => `${(((p.at - from) / (last.at - from)) * W).toFixed(1)},${(H - 1 - (p[of] / top) * (H - 2)).toFixed(1)}`);
  return (
    <svg className={`sandbox-tab__trail ${className}`} viewBox={`0 0 ${W} ${H}`} preserveAspectRatio="none" aria-hidden="true">
      {xy.length > 1 ? (
        <>
          <polygon points={`${xy[0].split(",")[0]},${H} ${xy.join(" ")} ${W},${H}`} />
          <polyline points={xy.join(" ")} />
        </>
      ) : <line x1="0" x2={W} y1={H - 1} y2={H - 1} />}
    </svg>
  );
}

// What the Sandboxes list says about a row, in a person's words: what it is, how it is doing and
// since when; and which sandboxes stand open and which are stacked away. No React in here.
import type { SandboxRow } from "../../types/panel";
import { isRunning, type NetMemberRow } from "./sandboxApi";

/** With more sandboxes than this the idle ones are one line each, and the empty ones one line together. */
export const CROWD = 6;

/** What a wire row carries as JSON text in `detail`; every field is checked where it is read. */
export function rowDetail(r: SandboxRow): Record<string, unknown> {
  const raw = (r as { detail?: unknown }).detail;
  try {
    return typeof raw === "string" ? ((JSON.parse(raw) as Record<string, unknown> | null) ?? {}) : {};
  } catch {
    return {};
  }
}

const words = (v: unknown): string => (typeof v === "string" ? v.trim() : "");
const seconds = (v: unknown): number => (typeof v === "number" && Number.isFinite(v) && v > 0 ? v : 0);

/** A command run once in an image (`ducky-<chat>-run-5`): it ends by itself and is never started again. */
export const isRun = (r: SandboxRow): boolean => /^ducky-.+-run-\d+$/.test((r as NetMemberRow).container ?? "");

/** An image as a person says it: "node:24", never its registry's address or its digest. */
export function plainImage(image: string | undefined): string {
  const name = (image ?? "").replace(/@sha256:[0-9a-f]+$/i, "").replace(/^(docker\.io\/(library\/)?|localhost\/(ducky-[0-9a-f]+\/)?)/, "");
  return /^(sha256:)?[0-9a-f]{12,}$/i.test(name) ? "" : name;
}

/** A row's name in the list. A run is what it runs: "run-5" says nothing. */
export function rowTitle(r: SandboxRow): string {
  if (!isRun(r)) return r.name;
  const image = plainImage(r.image);
  return words(rowDetail(r).runs) || (image ? `Command in ${image}` : r.name);
}

/** What a row is, beside its name. */
export function rowWhat(r: SandboxRow, services: readonly SandboxRow[] = []): string {
  if (isRun(r)) return ["one-off", words(rowDetail(r).runs) ? plainImage(r.image) : ""].filter(Boolean).join(" · ");
  if (r.kind === "stack") {
    const names = [...new Set(services.map((s) => s.name))];
    return names.length > 3 ? `${names.slice(0, 3).join(", ")} +${names.length - 3}` : names.join(", ");
  }
  if (r.kind === "app") return "app on this PC";
  if (r.kind === "cluster") return "Kubernetes";
  return plainImage(r.image);
}

/** "5 min", "3 h", "2 d": how long ago, or for how long. */
export function span(from: number, now: number): string {
  const s = Math.max(0, now - from);
  if (s < 60) return "under a minute";
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 86400) return `${Math.floor(s / 3600)} h`;
  return `${Math.floor(s / 86400)} d`;
}

export type Tone = "ok" | "wait" | "bad" | "off";
export interface RowState {
  text: string;
  tone: Tone;
  /** Said when it is pointed at. */
  why?: string;
}

/** Ends that somebody asked for: Ctrl+C, a kill, a plain stop. */
const ASKED = new Set([0, 130, 137, 143]);

/** How a row is doing. `now` in Unix seconds. */
export function rowState(r: SandboxRow, stopping = false, now = Date.now() / 1000): RowState {
  if (stopping) return { text: "stopping…", tone: "wait" };
  const d = rowDetail(r);
  if (isRunning(r)) {
    const health = (r as NetMemberRow).health;
    const since = seconds(d.started);
    if (r.state === "starting" || health === "starting") return { text: "starting", tone: "wait" };
    if (health === "unhealthy") return { text: "running, unhealthy", tone: "bad", why: "It runs, but its own health check fails." };
    return { text: since ? `running for ${span(since, now)}` : "running", tone: "ok" };
  }
  // Not live: what the engine said last. It ran then, so it went off with the machine.
  const saved = (r.state as string) === "saved";
  const word = saved ? words((r as { engine_state?: unknown }).engine_state) || "stopped" : (r.state as string);
  if (word === "running") return { text: "off with the Linux VM", tone: "off" };
  if (word === "paused" || word === "restarting" || word === "stopping") return { text: word, tone: "wait" };
  if (word === "created") return { text: "not started yet", tone: "off" };
  const ended = seconds(d.ended);
  const ago = ended ? `, ${span(ended, now)} ago` : "";
  const why = words(d.stopped_why);
  if (why) return { text: `stopped by Ducky${ago}`, tone: "bad", why };
  const code = typeof d.exit_code === "number" ? d.exit_code : 0;
  if (word === "failed" || !ASKED.has(code)) return { text: `failed${code ? ` with exit ${code}` : ""}${ago}`, tone: "bad" };
  return { text: `${isRun(r) && code === 0 ? "finished" : "stopped"}${ago}`, tone: "off" };
}

/** The latest moment something happened to one of these rows, in Unix seconds; 0 = not known. */
export function lastUsed(rows: readonly SandboxRow[]): number {
  return Math.max(0, ...rows.map((r) => {
    const d = rowDetail(r);
    return Math.max(seconds(d.ended), seconds(d.started), seconds(d.created));
  }));
}

/** Runs that ended, apart from everything else: together they are one line. */
export function splitRuns<R extends SandboxRow>(rows: readonly R[]): { rest: R[]; ended: R[] } {
  const ended = rows.filter((r) => isRun(r) && !isRunning(r));
  // One alone is as short as its line.
  return ended.length > 1 ? { rest: rows.filter((r) => !ended.includes(r)), ended } : { rest: [...rows], ended: [] };
}

export interface Stacked<G> {
  /** Something runs in them. */
  active: G[];
  /** Nothing runs, but something is kept. */
  idle: G[];
  /** Nothing in them at all. */
  empty: G[];
}

/** Sandboxes in the order a person looks for them: what runs, then the last used, then the empty ones. */
export function stackGroups<G>(groups: readonly G[], of: (g: G) => { running: boolean; empty: boolean; last: number; weight: number }): Stacked<G> {
  const out: Stacked<G> = { active: [], idle: [], empty: [] };
  const facts = new Map(groups.map((g) => [g, of(g)]));
  for (const g of groups) {
    const f = facts.get(g)!;
    out[f.running ? "active" : f.empty ? "empty" : "idle"].push(g);
  }
  const by = (a: G, b: G) => facts.get(b)!.weight - facts.get(a)!.weight || facts.get(b)!.last - facts.get(a)!.last;
  out.active.sort(by);
  out.idle.sort(by);
  return out;
}

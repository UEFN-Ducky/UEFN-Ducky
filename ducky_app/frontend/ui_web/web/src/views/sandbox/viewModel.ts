// The Sandbox tab's rows as the list shows them: grouped per sandbox, sorted, and with what they
// use now. Plain data, no React.
import type { SandboxLimits, SandboxOverview, SandboxRow, SandboxRowKind } from "../../types/panel";
import { formatMb } from "../../utils/format";
import { stopKey } from "../../utils/sandboxStopping";
import { lastUsed, rowState, span } from "./listModel";
import { STACK_ID, isRunning, type NetMemberRow } from "./sandboxApi";

export const POLL_MS = 5000;

export const DETAIL_TABS = [
  { id: "logs", label: "Logs" },
  { id: "terminal", label: "Terminal" },
  { id: "stats", label: "Stats" },
  { id: "details", label: "Details" },
] as const;
export type SandboxDetailTab = (typeof DETAIL_TABS)[number]["id"];

/** Kinds with a page of their own (Images, Volumes, Networks): the Sandboxes list leaves them out. */
export const OWN_PAGE = new Set<SandboxRowKind>(["image", "volume", "network"]);
/** A stack leads its sandbox, then what runs beside it. */
const KIND_ORDER: readonly SandboxRowKind[] = ["stack", "cluster", "container", "service", "app", "terminal"];
export const SORTS = ["name", "memory", "cpu"] as const;
export type Sort = (typeof SORTS)[number];
/** What each kind can do; a button a kind doesn't have is left out. A service is a container. */
export const LIFECYCLE = new Set<SandboxRowKind>(["app", "container", "service", "stack", "cluster"]);
export const REMOVABLE = new Set<SandboxRowKind>(["container", "service", "stack", "cluster", "volume", "image"]);
export const HAS_LOGS = new Set<SandboxRowKind>(["app", "container", "service", "stack", "cluster"]);
export const HAS_TERMINAL = new Set<SandboxRowKind>(["app", "container", "service", "terminal"]);

export interface SandboxGroup {
  key: string;
  convId: string;
  title: string;
  sandbox?: SandboxRow;
  rows: SandboxRow[];
  /** Stack id -> its services. */
  services: Map<string, SandboxRow[]>;
  shared: string[];
}

export type SandboxTarget = { kind: "row"; row: SandboxRow } | { kind: "group"; group: SandboxGroup };

/** Use against a cap, each with its unit: "471 MB of 512 MB", "96 MB of 4 GB". */
export const fmtOf = (mb: number, cap: number) => `${formatMb(mb)} of ${formatMb(cap)}`;
export const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;

/** The engine bar's VM. Until the containers are first listed (`counts.service` is null) its
 *  running list is empty, not zero: the bar says it is counting instead of "0 containers". */
export function containersCounted(ov: SandboxOverview): SandboxOverview["vm"] {
  const counts = (ov as { counts?: Record<string, number | null> }).counts;
  return ov.vm && counts?.service === null ? { ...ov.vm, running: undefined } : ov.vm;
}

/** The title of a row's chat. A sandbox with no title yet is named by the chat's id, which says
 *  nothing to a person: none then. */
export const chatTitle = (r: SandboxRow): string | undefined =>
  r.chat_title || (r.kind === "sandbox" && r.name !== r.conv_id ? r.name : undefined);

/** A group per sandbox (also one with no rows); networks become 'shared' tags, stack services nest. */
export function groupSandboxRows(rows: readonly SandboxRow[]): SandboxGroup[] {
  const groups = new Map<string, SandboxGroup>();
  const byId = new Map(rows.map((r) => [r.id, r]));
  const get = (convId: string) => {
    let g = groups.get(convId);
    if (!g) {
      g = { key: `g:${convId}`, convId, title: convId ? "Chat sandbox" : "Outside a sandbox", rows: [], services: new Map(), shared: [] };
      groups.set(convId, g);
    }
    return g;
  };
  for (const r of rows) {
    const g = get(r.conv_id ?? "");
    if (r.conv_id) g.title = chatTitle(r) ?? g.title;
    if (r.kind === "sandbox") g.sandbox = r; else if (r.kind === "network") {
      const members = (r as NetMemberRow).members;
      // A network several sandboxes share is a tag on each of them.
      if (members && !r.conv_id) for (const c of new Set(members.map((m) => m.conv_id))) get(c).shared.push(r.name);
      // A stack's own network is nobody else's: no tag.
      else if (!members) g.shared.push(r.name);
    }
    else {
      const parent = r.parent_id ? byId.get(r.parent_id) : undefined;
      if (parent && parent.kind !== "sandbox") g.services.set(parent.id, [...(g.services.get(parent.id) ?? []), r]);
      else g.rows.push(r);
    }
  }
  return [...groups.values()];
}

/** The rows without the ones a Clear took (`gone`: ids as the backend lists them). A project or
 *  network row the tab made itself goes with its last container. */
export function withoutRows(rows: readonly SandboxRow[], gone: readonly string[]): SandboxRow[] {
  const ids = new Set(gone);
  const left = rows.filter((r) => !ids.has(r.id)).flatMap((r): SandboxRow[] => {
    const members = (r as NetMemberRow).members;
    if (!members?.some((m) => ids.has(m.id))) return [r];
    const stay = members.filter((m) => !ids.has(m.id));
    return stay.length ? [{ ...r, members: stay } as NetMemberRow] : [];
  });
  const emptied = new Set(rows.filter((r) => ids.has(r.id) && r.parent_id && !left.some((c) => c.parent_id === r.parent_id)).map((r) => r.parent_id));
  return left.filter((r) => !(r.id.startsWith(STACK_ID) && emptied.has(r.id)));
}

/** What a row's Stop is known by: one service of a stack by its own id, as `web` is in many stacks. */
export const rowStopKey = (r: SandboxRow): string => (r.parent_id && r.project ? r.id : stopKey(r.conv_id ?? "", r.name));

export interface Use {
  memory_mb: number;
  cpu_percent: number;
}
/** What a row uses now: its own meter, else its services' together; null = not measured. */
export function useOf(r: SandboxRow, services: readonly SandboxRow[] = []): Use | null {
  if (r.meter && !r.stale) return r.meter;
  const live = services.filter((s) => s.meter && !s.stale).map((s) => s.meter!);
  if (!live.length) return null;
  return { memory_mb: live.reduce((n, m) => n + m.memory_mb, 0), cpu_percent: live.reduce((n, m) => n + m.cpu_percent, 0) };
}
export const sumOf = (uses: (Use | null)[]): Use =>
  uses.reduce<Use>((a, u) => ({ memory_mb: a.memory_mb + (u?.memory_mb ?? 0), cpu_percent: a.cpu_percent + (u?.cpu_percent ?? 0) }), { memory_mb: 0, cpu_percent: 0 });

export function sortRows(rows: readonly SandboxRow[], by: Sort, use: (r: SandboxRow) => Use | null): SandboxRow[] {
  const rank = (r: SandboxRow) => (KIND_ORDER.indexOf(r.kind) + KIND_ORDER.length + 1) % (KIND_ORDER.length + 1);
  return rows.slice().sort((a, b) => {
    if (by === "name") return rank(a) - rank(b) || Number(isRunning(b)) - Number(isRunning(a));
    const key = by === "memory" ? "memory_mb" : "cpu_percent";
    return (use(b)?.[key] ?? -1) - (use(a)?.[key] ?? -1);
  });
}

/** The budgets with what their rows use now: `sandbox_overview` sends the caps alone. Nothing
 *  measured yet (`groups` null): as sent. */
export function budgetsInUse(budgets: SandboxOverview["budgets"], groups: readonly SandboxGroup[] | null): SandboxOverview["budgets"] {
  if (!groups) return budgets;
  const of: Record<string, number> = { containers: 0, clusters: 0, apps: 0 };
  for (const g of groups) {
    for (const r of g.rows.filter(isRunning)) {
      const kind = r.kind === "cluster" ? "clusters" : r.kind === "app" ? "apps" : "containers";
      of[kind] += useOf(r, g.services.get(r.id))?.memory_mb ?? 0;
    }
  }
  return budgets?.map((b) => ({ ...b, used_memory_mb: b.used_memory_mb ?? Math.round(of[b.kind] ?? 0) }));
}

/** What a stack of ended commands says: how many failed, and when the last one ended. */
export function endedFacts(ended: readonly SandboxRow[]): string {
  const failed = ended.filter((r) => rowState(r).tone === "bad").length;
  const last = lastUsed(ended);
  return [failed ? `${failed} failed` : "", last ? `last ${span(last, Date.now() / 1000)} ago` : ""].filter(Boolean).join(" · ");
}

/** The rows the Sandboxes list shows of a sandbox. */
export const listed = (g: SandboxGroup) => g.rows.filter((r) => !OWN_PAGE.has(r.kind));

/** `sandbox_metrics`' figures now: one per measured row (by meter name and chat), the VM and the PC. */
export interface MetricsNow {
  rows?: { name: string; sandbox: string; cpu_percent: number; memory_mb: number }[];
  /** Every row's cap now, by the same names. */
  limits?: ({ sandbox: string; name: string } & SandboxLimits)[];
  vm?: { memory_mb: number } | null;
  pc?: { free_mb: number } | null;
  at_ms?: number;
}

/** The engine's own name of a row, which its meter goes by: the row shows its service's, or a shorter one. */
export const meterName = (r: SandboxRow): string => (r as NetMemberRow).container ?? (r.kind === "stack" && r.project ? r.project : r.name);

/** The rows with their meters from `sandbox_metrics`: wire rows carry none, so every row read
 *  "CPU — · —" and the totals "Sandboxes: —". A row the meter didn't measure keeps none. */
export function withMeters(rows: readonly SandboxRow[], now: MetricsNow | null): SandboxRow[] {
  // An app's meter is named `<chat>/<app>`.
  const key = (chat: string, name: string) => `${chat}\n${name.startsWith(`${chat}/`) ? name.slice(chat.length + 1) : name}`;
  const meters = new Map((now?.rows ?? []).map((m) => [key(m.sandbox, m.name), m]));
  const caps = new Map((now?.limits ?? []).map((c) => [key(c.sandbox, c.name), c]));
  const at = Math.floor((now?.at_ms ?? Date.now()) / 1000);
  return rows.map((r) => {
    const k = key(r.conv_id ?? "", meterName(r));
    const found = meters.get(k);
    // A running cluster never uses nothing: 0 is a meter that couldn't read it.
    const m = r.kind === "cluster" && !found?.memory_mb ? undefined : found;
    const cap = r.kind === "sandbox" ? undefined : caps.get(k);
    if (!m && !cap) return r;
    return {
      ...r,
      ...(m ? { stale: false, meter: { ...r.meter, memory_mb: m.memory_mb, cpu_percent: m.cpu_percent, at } } : {}),
      ...(cap ? { limits: { memory_mb: cap.memory_mb, cpus: cap.cpus, enforced_by: cap.enforced_by } } : {}),
    };
  });
}

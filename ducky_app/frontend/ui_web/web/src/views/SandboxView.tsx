// The Sandbox tab's main screen (S8.13): a group per sandbox with what runs and what is kept in
// it, the buttons to act on each row, and a detail pane (Logs, Terminal, Details) for the
// selected row or sandbox. The pane's tabs are filled by their owners through `detail`.
// Keyboard and small screens (S8.49): arrows move between rows, closing the pane puts focus
// back where it was opened, and under NARROW_WIDTH_PX (a narrow tab or 200% zoom) the list and
// the pane take turns, with Back, and secondary row actions move into a "More actions" menu.
// Pages (view-link): a tab strip mounts each dashboard page lazily through `definePage`, with its
// own API object built here from the panel API, and the pane shows the owners' Logs, Terminal,
// Stats and Details for the selected row.
import {
  Component,
  Suspense,
  lazy,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ComponentType,
  type ErrorInfo,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { confirmFromHost } from "../contexts/ConfirmModalContext";
import { getApi } from "../hooks/usePanelApi";
import { Icons } from "../icons/Icons";
import { requestOpenChatTab } from "../navigation/openChatReference";
import { sandboxLimitsInfo } from "../navigation/openSandboxTab";
import { setVisibleInterval } from "../utils/visibleInterval";
import type {
  SandboxApp,
  SandboxCheck,
  SandboxInspection,
  SandboxJob,
  SandboxLogLine,
  SandboxLimits,
  SandboxOverview,
  SandboxPage,
  SandboxRefusal,
  SandboxReply,
  SandboxRoute,
  SandboxRow,
  SandboxRowKind,
  SandboxWall,
} from "../types/panel";
import {
  EMPTY_ROW_STATE,
  NARROW_WIDTH_PX,
  SANDBOX_ROOT_CLASS,
  captureFocusReturn,
  definePage,
  pageClass,
  reconcileRowState,
  rovingIndex,
  withPending,
  type LoadState,
  type RowState,
  type SandboxCommand,
  type SandboxPageContext,
  type SandboxPageId,
  type SandboxPageMount,
  type SandboxPageProps,
  type SandboxRow as SandboxContractRow,
  type SandboxTransport,
} from "./sandbox/pageContract";
// ponytail: these four page modules load with the view for their command ids and error class;
// every other page and pane is imported only when its tab opens.
import { ActivityApiError, type ActivityApi, type ActivityJob, type RecoveryApi } from "./sandbox/ActivityPane";
import type { BuildRecord, BuildsApi, BuildsPageProps } from "./sandbox/BuildsPage";
import type { CheckApi } from "./sandbox/CheckDialog";
import type { SandboxTotals } from "./sandbox/EngineBar";
import type { ActionResult, ApplyResult, ApplyStage, ComposeApi, ComposePreview, ComposeProjectProps, ServiceState } from "./sandbox/ComposeProject";
import type { SandboxRules } from "./sandbox/DetailsPane";
import { IMAGE_REMOVE_COMMAND, VM_START_COMMAND, type SandboxImageRow } from "./sandbox/ImagesPage";
import type { InspectApi } from "./sandbox/InspectPane";
import type { SetBudget, SetLimits } from "./sandbox/LimitsPopover";
import type { LogsReply, LogsRequest, LogsRowKind } from "./sandbox/LogsPane";
import { NETWORK_COMMANDS, type NetworkRow } from "./sandbox/NetworksPage";
import { plainName } from "./sandbox/plainName";
import { NO_PROJECT_CHAT, PROJECT_COMMANDS, type ProjectListProps, type ProjectRow, type ProjectSetup, type ProjectState } from "./sandbox/ProjectList";
import type { CreateRefusal, RunImageApi, RunImageProps } from "./sandbox/RunImage";
import type { MetricsFetch, PodFigure, PodsFetch } from "./sandbox/StatsPane";
import type { StorageApi } from "./sandbox/StoragePage";
import type { VolumesApi } from "./sandbox/VolumesPage";

const POLL_MS = 5000;
// ponytail: stops after 50 pages of 100 rows; page in the list itself if a PC ever holds more.
const MAX_PAGES = 50;
/** Rows drawn per sandbox before "Show more": 500 rows never render at once. */
export const SANDBOX_ROWS_PAGE = 100;
/** From this width the pane sits beside the list; below it, under it. */
export const SPLIT_WIDTH_PX = 900;

const FILTERS = [
  { id: "all", label: "All" },
  { id: "running", label: "Running" },
  { id: "stopped", label: "Stopped" },
] as const;
type Filter = (typeof FILTERS)[number]["id"];

const DETAIL_TABS = [
  { id: "logs", label: "Logs" },
  { id: "terminal", label: "Terminal" },
  { id: "stats", label: "Stats" },
  { id: "details", label: "Details" },
] as const;
export type SandboxDetailTab = (typeof DETAIL_TABS)[number]["id"];

const KIND_ICON: Record<SandboxRowKind, keyof typeof Icons> = {
  sandbox: "Shield",
  container: "Box",
  stack: "Layers",
  network: "Share",
  volume: "Archive",
  image: "Layers",
  cluster: "Helm",
  app: "Box",
  terminal: "Terminal",
  service: "Box",
};
/** Kinds with a page of their own (Images, Volumes, Networks): the Sandboxes list leaves them out. */
const OWN_PAGE = new Set<SandboxRowKind>(["image", "volume", "network"]);
/** A stack leads its sandbox, then what runs beside it. */
const KIND_ORDER: readonly SandboxRowKind[] = ["stack", "cluster", "container", "service", "app", "terminal"];
/** Pages that stand in the header's switch; the rest are under its More. */
const PAGES_IN_SWITCH = 2;
const SORTS = ["name", "memory", "cpu"] as const;
type Sort = (typeof SORTS)[number];
/** What each kind can do; a button a kind doesn't have is left out. A service is a container. */
const LIFECYCLE = new Set<SandboxRowKind>(["app", "container", "service", "stack", "cluster"]);
const REMOVABLE = new Set<SandboxRowKind>(["container", "service", "stack", "cluster", "volume", "image"]);
const HAS_LOGS = new Set<SandboxRowKind>(["app", "container", "service", "stack", "cluster"]);
const HAS_TERMINAL = new Set<SandboxRowKind>(["app", "container", "service", "terminal"]);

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

export interface SandboxViewProps {
  /** S8.11's route: its `row_id` selects that row and opens its pane. */
  route?: SandboxRoute | null;
  /** The pane's tab content (S8.15 Logs, S8.17 Terminal, S8.20 Details); a built-in summary until then.
   * `signal` aborts when the target or tab changes, so an obsolete request never lands. */
  detail?: (target: SandboxTarget, tab: SandboxDetailTab, signal: AbortSignal) => ReactNode;
  /** The tab's width when the shell knows it; else the view measures itself. */
  widthPx?: number;
}

interface Failure {
  error: string;
  fix?: string;
  retry: () => void;
}

type Selection = { kind: "row"; id: string } | { kind: "group"; key: string } | null;

// Reopening the tab in the same session comes back to the same row (stable ids only).
type PageTabId = SandboxPageId;
let remembered: { selection: Selection; tab: SandboxDetailTab; page: PageTabId; paneHome: PageTabId } = { selection: null, tab: "details", page: "overview", paneHome: "overview" };
/** Forget the remembered selection and page, and close the tab's shells (the shell calls it when the tab closes for good). */
export function forgetSandboxSelection(): void {
  remembered = { selection: null, tab: "details", page: "overview", paneHome: "overview" };
  void import("./sandbox/TerminalTab").then((m) => m.forgetSandboxShells(), () => undefined);
}

class CallError extends Error {
  fix?: string;
  constructor(refusal: Pick<SandboxRefusal, "error" | "fix">) {
    super(refusal.error);
    this.fix = refusal.fix;
  }
}

const isRunning = (r: SandboxRow) => r.state === "running" || r.state === "starting";
const fmtMb = (mb: number) => (mb >= 1024 ? `${(mb / 1024).toFixed(1).replace(/\.0$/, "")} GB` : `${Math.round(mb)} MB`);
/** Use against a cap, in few words: "471 MB of 512", "96 MB of 4 GB", "1.3 GB of 4 GB". */
const fmtOf = (mb: number, cap: number) =>
  `${fmtMb(mb)} of ${cap >= 2048 || mb >= 1024 ? fmtMb(cap) : Math.round(cap).toLocaleString("en-US")}`;
const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;
const selectionKey = (s: Selection) => (s ? (s.kind === "row" ? `row:${s.id}` : s.key) : "");

// ── Wire rows: `sandbox_rows` lists each container as a `service` row; what it belongs to is in `detail` ──

/** Id prefix of a project row the tab makes from its containers; `sandbox_action` takes it as one compose job. */
export const STACK_ID = "stack:";

export type Health = "healthy" | "unhealthy" | "starting";

/** A container on a network, as the network's row lists it. */
export interface NetMember {
  id: string;
  conv_id: string;
  container: string;
  /** Its compose project; '' for a lone container. */
  project: string;
  /** Its compose service; the container's name for a lone one. */
  name: string;
  running: boolean;
  ports: number[];
  /** Names other containers on this network reach it by. */
  aliases: string[];
  /** Ports it listens on inside, published or not. */
  containerPorts: number[];
  /** Compose services it starts after. */
  dependsOn: string[];
}
/** A row as the tab keeps it: a container's or project's health, a network's members. */
export type NetMemberRow = SandboxRow & { members?: NetMember[]; health?: Health; container?: string };

interface WireDetail {
  project?: string;
  service?: string;
  /** The name its chat gave a lone container. */
  given?: string;
  pod?: string;
  cluster?: string;
  box?: boolean;
  infra?: boolean;
  image?: string;
  ports?: number[];
  networks?: string[];
  health?: Health | null;
  network_details?: { name: string; aliases?: string[] }[];
  container_ports?: number[];
  depends_on?: string[];
}

/** A project's health from its containers': any unhealthy is unhealthy, then starting, then healthy. */
export function rollUpHealth(health: readonly (Health | undefined)[]): Health | undefined {
  return (["unhealthy", "starting", "healthy"] as const).find((h) => health.includes(h));
}

/** Podman's default bridge: every lone container is on it, so it says nothing about who talks to whom. */
const DEFAULT_NET = "podman";

/** A wire row as the tab keeps it. `sandbox_rows` sends `last_seen_ms`, never `updated` (a page that
 *  dated it threw "Invalid time value"), and `stale` is its list's age: a row the engine says runs
 *  is live, whatever that age. */
export function wireRow(r: SandboxRow): SandboxRow {
  const ms = (r as { last_seen_ms?: unknown }).last_seen_ms;
  const updated = Number.isFinite(r.updated) ? r.updated : typeof ms === "number" && Number.isFinite(ms) ? ms / 1000 : 0;
  return { ...r, updated, stale: !!r.stale && !isRunning(r) };
}

/** The engine bar's VM. Until the containers are first listed (`counts.service` is null) its
 *  running list is empty, not zero: the bar says it is counting instead of "0 containers". */
export function containersCounted(ov: SandboxOverview): SandboxOverview["vm"] {
  const counts = (ov as { counts?: Record<string, number | null> }).counts;
  return ov.vm && counts?.service === null ? { ...ov.vm, running: undefined } : ov.vm;
}


/** The rows as the tab shows them: a compose project is one `stack` row over its `container` rows
 *  (named by service, with image and ports), and each network is a row listing its members.
 *  Ducky's own box, a pod's or a cluster's containers stay as sent. */
export function fromWire(wire: readonly SandboxRow[]): SandboxRow[] {
  const items = wire.map(wireRow);
  const out: SandboxRow[] = [];
  const stacks = new Map<string, SandboxRow>();
  const nets = new Map<string, NetMember[]>();
  for (const r of items) {
    const raw = (r as { detail?: unknown }).detail;
    if (r.kind !== "service" || typeof raw !== "string") {
      out.push(r);
      continue;
    }
    let d: WireDetail = {};
    try {
      d = (JSON.parse(raw) as WireDetail | null) ?? {};
    } catch {
      // ponytail: unreadable detail; the row shows as a lone container.
    }
    if (d.box || d.infra || d.pod || d.cluster) {
      out.push(r);
      continue;
    }
    const ports = d.ports ?? [];
    const row: NetMemberRow = {
      ...r, kind: "container", name: d.given || plainName(r.name, r.conv_id), container: r.name, image: d.image || undefined, ports, health: d.health ?? undefined,
    };
    if (d.project) {
      const id = `${STACK_ID}${r.conv_id ?? ""}/${d.project}`;
      const stack = stacks.get(id) ?? { ...r, id, kind: "stack", name: plainName(d.project, r.conv_id), project: d.project, image: undefined, ports: [], meter: undefined, limits: undefined };
      stack.ports = [...new Set([...(stack.ports ?? []), ...ports])].sort((a, b) => a - b);
      if (r.state === "running") stack.state = "running";
      stacks.set(id, stack);
      Object.assign(row, { parent_id: id, project: d.project, name: d.service || row.name });
    }
    out.push(row);
    for (const net of d.networks ?? []) {
      if (net === DEFAULT_NET) continue;
      const aliases = d.network_details?.find((n) => n.name === net)?.aliases ?? [];
      nets.set(net, [...(nets.get(net) ?? []), {
        id: r.id, conv_id: r.conv_id ?? "", container: r.name, project: d.project ?? "", name: row.name, running: r.state === "running", ports,
        aliases: aliases.filter((a) => a !== row.name), containerPorts: d.container_ports ?? [], dependsOn: d.depends_on ?? [],
      }]);
    }
  }
  for (const stack of stacks.values()) {
    const health = rollUpHealth(out.filter((c) => c.parent_id === stack.id).map((c) => (c as NetMemberRow).health));
    out.push(health ? ({ ...stack, health } as NetMemberRow) : stack);
  }
  for (const [name, members] of nets) {
    const convs = [...new Set(members.map((m) => m.conv_id))];
    const first = items.find((r) => r.id === members[0].id)!;
    const net: NetMemberRow = {
      id: name, kind: "network", name: plainName(name), state: "running", budget: first.budget, updated: first.updated, stale: first.stale,
      conv_id: convs.length === 1 ? convs[0] : undefined, members,
    };
    out.push(net);
  }
  return out;
}

/** The title of a row's chat. A sandbox with no title yet is named by the chat's id, which says
 *  nothing to a person: none then. */
const chatTitle = (r: SandboxRow): string | undefined =>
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

/** The row's second line: "stack · 3 services · running · :8080". */
function rowLine(r: SandboxRow, app?: SandboxApp, services = 0): string {
  const parts: string[] = r.kind === "container" || r.kind === "service" ? [] : [r.kind];
  if (services) parts.push(plural(services, "service"));
  parts.push(r.state);
  const port = r.ports?.[0] ?? app?.ports[0];
  if (isRunning(r) && port) parts.push(`:${port}`);
  if (r.stale) parts.push("not live");
  return parts.join(" · ");
}

interface Use {
  memory_mb: number;
  cpu_percent: number;
}
/** What a row uses now: its own meter, else its services' together; null = not measured. */
function useOf(r: SandboxRow, services: readonly SandboxRow[] = []): Use | null {
  if (r.meter && !r.stale) return r.meter;
  const live = services.filter((s) => s.meter && !s.stale).map((s) => s.meter!);
  if (!live.length) return null;
  return { memory_mb: live.reduce((n, m) => n + m.memory_mb, 0), cpu_percent: live.reduce((n, m) => n + m.cpu_percent, 0) };
}
const sumOf = (uses: (Use | null)[]): Use =>
  uses.reduce<Use>((a, u) => ({ memory_mb: a.memory_mb + (u?.memory_mb ?? 0), cpu_percent: a.cpu_percent + (u?.cpu_percent ?? 0) }), { memory_mb: 0, cpu_percent: 0 });

function sortRows(rows: readonly SandboxRow[], by: Sort, use: (r: SandboxRow) => Use | null): SandboxRow[] {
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

/** The rows the Sandboxes list shows of a sandbox. */
const listed = (g: SandboxGroup) => g.rows.filter((r) => !OWN_PAGE.has(r.kind));

/** A row's use against its cap with a thin bar: "CPU 6% · 471 MB of 512". A stack has no cap of
 *  its own: its bar is against its services' caps together. */
function RowUse({ row, use, services }: { row: SandboxRow; use: Use | null; services: readonly SandboxRow[] }) {
  if (!use) return <span className="sandbox-tab__use">—</span>;
  const own = row.limits?.memory_mb;
  const cap = own ?? services.reduce((n, s) => n + (s.limits?.memory_mb ?? 0), 0);
  const full = cap ? Math.min(1, use.memory_mb / cap) : 0;
  return (
    <span className="sandbox-tab__use">
      <span>{`CPU ${Math.round(use.cpu_percent)}% · ${own ? fmtOf(use.memory_mb, own) : fmtMb(use.memory_mb)}`}</span>
      <meter className={`sandbox-tab__meter${full >= 0.9 ? " is-high" : full >= 0.8 ? " is-warn" : ""}`} min={0} max={1} value={full}
        aria-label={`Memory of ${row.name}`} />
    </span>
  );
}

const WALL_LABEL: Record<SandboxWall, string> = { native: "Walled", linux_vm: "Walled · Linux VM", none: "Not walled" };

/** A sandbox's own walls, as its row names them (`walls_tag`). */
const wallOf = (r?: SandboxRow): SandboxWall | undefined =>
  r?.walls === "native" ? "native" : r?.walls === "vm" ? "linux_vm" : r?.walls === "off" || r?.walls === "none" ? "none" : undefined;

/** The walls chip; pressing it opens the sandbox's details (what its walls allow). */
function WallsBadge({ wall, title, onOpen }: { wall?: SandboxWall; title: string; onOpen: () => void }) {
  return (
    <button type="button" className={`sandbox-tab__walls is-${wall ?? "none"}`} title="Details" aria-label={`Details for ${title}`} onClick={onOpen}>
      <Icons.Shield /> {wall ? WALL_LABEL[wall] ?? "Not walled" : "Details"}
    </button>
  );
}

function KindIcon({ kind }: { kind: SandboxRowKind }) {
  // A kind this build doesn't know (a newer backend) gets a box, never an undefined element (React #130).
  const Icon = Icons[KIND_ICON[kind] ?? "Box"];
  return (
    <span className="sandbox-tab__kind" title={kind}>
      <Icon />
    </span>
  );
}

const TAB_ICON: Record<SandboxDetailTab, keyof typeof Icons> = { logs: "List", terminal: "Terminal", stats: "Chart", details: "Shield" };
function TabIcon({ id }: { id: SandboxDetailTab }) {
  const Icon = Icons[TAB_ICON[id]];
  return <Icon />;
}

function DefaultDetail({ target, tab }: { target: SandboxTarget; tab: SandboxDetailTab }) {
  const name = target.kind === "row" ? target.row.name : target.group.title;
  if (tab === "logs") return <p className="sandbox-tab__muted">Logs for {name} show here.</p>;
  if (tab === "terminal") return <p className="sandbox-tab__muted">A terminal for {name} opens here.</p>;
  const r = target.kind === "row" ? target.row : target.group.sandbox;
  if (!r) return <p className="sandbox-tab__muted">{plural(target.kind === "group" ? target.group.rows.length : 0, "row")}.</p>;
  const facts: [string, string | undefined][] = [
    ["Kind", r.kind],
    ["State", r.state],
    ["Image", r.image],
    ["Ports", r.ports?.length ? r.ports.join(", ") : undefined],
    ["Limit", r.limits ? `${fmtMb(r.limits.memory_mb)} · ${plural(r.limits.cpus, "core")} · held by ${r.limits.enforced_by === "os" ? "the OS" : "Ducky's watchdog"}` : undefined],
  ];
  return (
    <dl className="sandbox-tab__facts">
      {facts.filter(([, v]) => v).map(([k, v]) => (
        <div key={k}>
          <dt>{k}</dt>
          <dd>{v}</dd>
        </div>
      ))}
    </dl>
  );
}

// ── Page APIs (view-link): each page's own API object, built once from the panel API ──
// A method this Ducky doesn't serve yet answers `unsupported` with a fix, never a crash.

type Refused = { ok: false; code?: string; error?: string; fix?: string };
const refused = (r: unknown): r is Refused => !!r && typeof r === "object" && (r as { ok?: unknown }).ok === false;
/** A sandbox refusal (has a `code`), as opposed to a page result that is itself `ok: false`. */
const isRefusal = (r: unknown): r is SandboxRefusal => refused(r) && typeof r.code === "string";

/** A Start / Stop / Restart answers its tab job at once (a restart can take 45 s, past the
 *  call's 30 s); this follows it with `sandbox_job` and answers how it ended. Any other
 *  answer is returned as it is. */
export async function followTabJob(
  answer: unknown,
  read: (id: string) => Promise<unknown>,
  waitMs = 1000,
  maxPolls = 600,
  signal?: AbortSignal,
): Promise<unknown> {
  const job = (answer as { job?: { id?: unknown; state?: string } } | null)?.job;
  if (!job || typeof job.id !== "string" || !job.id.startsWith("tab-") || job.state !== "running") return answer;
  for (let i = 0; i < maxPolls; i++) {
    await new Promise((done) => setTimeout(done, waitMs));
    // The tab closed: stop asking (it went on for up to 10 minutes); the job itself runs on.
    if (signal?.aborted) return { ok: true };
    const now = ((await read(job.id).catch(() => null)) as { job?: { state?: string; error?: string; result?: unknown } } | null)?.job;
    if (now && now.state !== "running") return now.result ?? { ok: now.state === "done", error: now.error };
  }
  return { ok: false, error: "It is still running; the rows show it when it ends." };
}

/** Calls a panel method by name; one this build doesn't serve answers `unsupported`. */
export function panelCall<T>(name: string, ...args: unknown[]): Promise<T> {
  const fn = (getApi() as unknown as Record<string, unknown> | null)?.[name];
  if (typeof fn === "function") return Promise.resolve((fn as (...a: unknown[]) => unknown)(...args)) as Promise<T>;
  const what = name.replace(/^(sandbox|walls|wsl)_/, "").replace(/_/g, " ");
  return Promise.resolve({ ok: false, code: "unsupported", error: `This Ducky can't do "${what}" yet.`, fix: "Update Ducky." } as T);
}

async function unwrap<T>(p: Promise<unknown>): Promise<T> {
  const r = await p;
  if (refused(r)) throw new CallError({ error: r.error ?? "The sandbox refused.", fix: r.fix });
  return r as T;
}

const sleep = (ms: number, signal: AbortSignal) =>
  new Promise<void>((resolve) => {
    const t = setTimeout(resolve, ms);
    signal.addEventListener("abort", () => (clearTimeout(t), resolve()), { once: true });
  });

/** Lines asked per `sandbox_logs` call. */
export const LOGS_LIMIT = 500;

/** LogsPane's asks on `sandbox_logs(row_id, cursor, limit)`, which has no offset or since: the
 * first ask (`offset: -1`) is the tail (an empty cursor), `next` is the cursor, and `since`
 * drops lines already shown. */
export async function panelFetchLogs(req: LogsRequest, _signal?: AbortSignal): Promise<LogsReply> {
  const reply = await panelCall<SandboxReply<SandboxPage<SandboxLogLine>>>("sandbox_logs", req.rowId, req.next ?? "", LOGS_LIMIT);
  if (!reply.ok) return { ok: false, error: reply.error };
  const since = req.since;
  return { ok: true, lines: since === undefined ? reply.items : reply.items.filter((l) => l.at > since), next: reply.next_cursor };
}

const buildsApi: BuildsApi = {
  history: () => panelCall("sandbox_build_history", "", 100),
  start: (request) => panelCall("sandbox_build_start", request),
  cancel: (jobId) => panelCall("sandbox_build_cancel", jobId),
  // ponytail: polls sandbox_build_watch every second; a push stream can replace it later.
  async watch(jobId, onUpdate, signal) {
    while (!signal.aborted) {
      const r = await panelCall<SandboxReply<{ build: BuildRecord }>>("sandbox_build_watch", jobId);
      if (!r.ok) throw new CallError(r);
      onUpdate(r.build);
      if (r.build.status !== "queued" && r.build.status !== "running") return;
      await sleep(1000, signal);
    }
  },
};

export const NO_CHAT_FOR_COMPOSE = "Pick a project, or open the Sandbox tab from a chat, to preview a Compose file.";

/** The Compose page's API. Preview and apply carry the asking chat: the backend reads files only in
 * that chat's sandbox and refuses a preview without it. `chat_id` goes as the call's second argument
 * (the handler reads a top-level `chat_id`; it binds once the method table lists `chat_id=''`) and
 * inside `inputs` too. With no chat nothing is sent. */
export function makeComposeApi(chat: () => string, waitMs = 3000): ComposeApi {
  const noChat = () => new CallError({ error: NO_CHAT_FOR_COMPOSE });
  return {
    async preview(inputs, signal) {
      const chatId = chat();
      if (!chatId) throw noChat();
      // The first preview sets compose up in the machine and answers `setting_up` until it worked: ask again.
      for (let i = 0; ; i++) {
        const r = await panelCall<ComposePreview | SandboxRefusal>("sandbox_compose_preview", { ...inputs, chat_id: chatId }, chatId);
        if (!(isRefusal(r) && (r.code as string) === "setting_up") || i >= SETUP_ASKS || signal?.aborted) return unwrap(Promise.resolve(r));
        await sleep(waitMs, signal ?? new AbortController().signal);
      }
    },
    async apply(token, onStage) {
      const chatId = chat();
      if (!chatId) throw noChat();
      const r = await panelCall<ApplyResult | SandboxRefusal | ApplyJobs>("sandbox_compose_apply", token, chatId);
      // A stale preview is `stale_generation` with `stale: true`: the page previews again.
      if (isRefusal(r) && !(r as { stale?: boolean }).stale) throw new CallError(r);
      return r.ok && "jobs" in r ? followApplyJobs(r.jobs, onStage, waitMs) : (r as ApplyResult);
    },
    services: async () => (await unwrap<{ services: ServiceState[] }>(panelCall("sandbox_compose_services"))).services,
    // `sandbox_compose_files(chat_id)`: the chat's compose files under its sandbox, chat last (and only).
    async files() {
      const chatId = chat();
      if (!chatId) throw noChat();
      const r = await unwrap<{ files?: { path: string }[]; truncated?: boolean }>(panelCall("sandbox_compose_files", chatId));
      return { files: (r.files ?? []).map((f) => f.path).filter(Boolean), truncated: !!r.truncated };
    },
    // The project's chat goes last (`service`, `action`, `chat_id=''`): the backend refuses a change with no chat.
    async serviceAction(service, action) {
      const chatId = chat();
      if (!chatId) throw noChat();
      const r = await panelCall<ActionResult | SandboxRefusal>("sandbox_service_action", service, action, chatId);
      if (isRefusal(r)) throw new CallError(r);
      return r;
    },
  };
}

/** Asks of a preview that answers `setting_up` (3 s apart: about 10 minutes, a first compose download). */
const SETUP_ASKS = 200;

/** `sandbox_compose_apply`'s answer: one journaled job per changed service (`project_services::answer`). */
type ApplyJobs = { ok: true; jobs: { job: { id: number | string; resource: string; state: string } }[] };

/** Follows each service's job with `sandbox_job` to its end, telling the page as each starts and ends.
 *  The first that fails is the apply's failure. */
async function followApplyJobs(jobs: ApplyJobs["jobs"], onStage: (s: ApplyStage) => void, waitMs: number): Promise<ApplyResult> {
  for (const { job } of jobs) {
    let state = job.state;
    let error: string | undefined;
    onStage({ service: job.resource, step: "start", status: "running" });
    for (let i = 0; (state === "queued" || state === "running") && i < 600; i++) {
      await new Promise((done) => setTimeout(done, waitMs));
      const now = ((await panelCall<{ job?: { state?: string; error?: string } }>("sandbox_job", String(job.id)).catch(() => null))?.job);
      if (now?.state) ({ state, error } = { state: now.state, error: now.error ?? undefined });
    }
    const ok = state === "done" || state === "succeeded";
    onStage({ service: job.resource, step: "start", status: ok ? "done" : "failed" });
    if (!ok) {
      const message = state === "queued" || state === "running" ? "It is still running; the rows show it when it ends." : error || state;
      return { ok: false, failure: { service: job.resource, message, irreversible: [] } };
    }
  }
  return { ok: true };
}

/** Where the Projects page's create runs, from `sandbox_overview` (what the engine bar reads). */
export function projectSetup(ov: SandboxOverview | null): ProjectSetup | undefined {
  if (!ov) return undefined;
  const vm = ov.vm;
  if (!vm && ov.os === "linux") {
    return (ov.supports ?? []).includes("start")
      ? { target: "This PC (native walls)", sizeMb: 0, available: true }
      : { target: "This PC (native walls)", sizeMb: 0, available: false, reason: "Containers aren't available on this PC in this version of Ducky." };
  }
  // ponytail: the overview has no download size; the first start shows its own progress.
  if (!vm) return { target: "Ducky's Linux VM · not set up yet (set up on first use)", available: true };
  if (vm.state === "unavailable") return { target: "Ducky's Linux VM", available: false, reason: [vm.reason, vm.fix].filter(Boolean).join(" ") || undefined };
  const state = vm.state === "running" ? "ready" : vm.state === "setting_up" ? `setting up: ${vm.setup_step || "preparing"}` : vm.state;
  return { target: `Ducky's Linux VM · ${state}`, sizeMb: vm.state === "setting_up" ? undefined : 0, available: true };
}

/** Why a row's processes aren't read: its chat isn't known. */
export const NO_ROW_CHAT = "This row's chat isn't known, so Ducky can't read inside it from here.";

/** Details' Inspect API for one row: `sandbox_processes` carries the row's chat last (`row_id`, `cursor=''`, `chat_id=''`). */
export function makeInspectApi(chatId: string): InspectApi {
  return {
    ...inspectApi,
    processes: (rowId, cursor) =>
      chatId ? unwrap(panelCall("sandbox_processes", rowId, cursor ?? "", chatId)) : Promise.reject(new CallError({ error: NO_ROW_CHAT })),
  };
}

/** Chats with a cluster or Kubernetes rows: a cluster row, or a container of a pod or a cluster. */
export function kubeChats(rows: readonly SandboxRow[]): string[] {
  const kube = (r: SandboxRow) => {
    if (r.kind === "cluster") return true;
    const raw = (r as { detail?: unknown }).detail;
    if (typeof raw !== "string") return false;
    try {
      const d = JSON.parse(raw) as WireDetail | null;
      return !!(d?.pod || d?.cluster);
    } catch {
      return false;
    }
  };
  return [...new Set(rows.filter(kube).map((r) => r.conv_id ?? "").filter(Boolean))];
}

const inspectApi: InspectApi = {
  async summary(rowId) {
    const { inspection } = await unwrap<{ inspection: SandboxInspection }>(panelCall("sandbox_inspect", rowId));
    const image = typeof inspection.config.image === "string" ? inspection.config.image : inspection.row.image ?? "";
    return { image, digest: "", health: "none", has_shell: true, mounts: inspection.mounts ?? [] };
  },
  processes: (rowId, cursor) => unwrap(panelCall("sandbox_processes", rowId, cursor)),
  listDir: (rowId, path) => unwrap(panelCall("sandbox_files", rowId, path)),
  readFile: (rowId, path) => unwrap(panelCall("sandbox_files", rowId, path)),
  copyPreview: (rowId, path) => unwrap(panelCall("sandbox_copy_out", rowId, path, true)),
  copyOut: (rowId, path) => unwrap(panelCall("sandbox_copy_out", rowId, path, false)),
};

const volumesApi: VolumesApi = {
  inventory: () => panelCall("sandbox_volumes"),
  backup: (volumeId) => panelCall("sandbox_backup", volumeId),
  restore_copy: (backupId, project, gen) => panelCall("sandbox_restore_copy", backupId, project, gen),
  job: (jobId) => panelCall("sandbox_job", jobId),
  cancel: (jobId) => panelCall("sandbox_job_cancel", jobId),
  cutover: (volumeId, copyId, gen) => panelCall("sandbox_volume_cutover", volumeId, copyId, gen),
  remove: (volumeId, identity, gen) => panelCall("sandbox_volume_remove", volumeId, identity, gen),
  attach: (volumeId, target, mode, chatId, path) => panelCall("sandbox_volume_attach", volumeId, target, mode, chatId, path),
  detach: (volumeId, target, chatId) => panelCall("sandbox_volume_detach", volumeId, target, chatId),
};

const storageApi: StorageApi = {
  ...volumesApi,
  storage_usage: () => panelCall("sandbox_storage_usage"),
  storage_preview: () => panelCall("sandbox_storage_preview"),
  storage_apply: (previewId, ids) => panelCall("sandbox_storage_apply", previewId, ids),
};

const RUN_IMAGE_METHODS = [
  "sandbox_image_preview", "sandbox_image_transfer", "sandbox_registry_connect", "sandbox_registry_revoke",
  "sandbox_container_create", "sandbox_job", "sandbox_job_cancel", "sandbox_preview",
] as const;
export const NO_CHAT_FOR_CREATE = "Open the Sandbox tab from a chat to run an image.";

/** RunImage's API. Create carries the owning chat (the backend refuses one without it) and maps the
 * backend's `{name, state}` to the row `sandbox_rows` lists for it; the rest pass straight through. */
export function makeRunImageApi(env: Pick<ShellEnv, "chatId" | "generation" | "reload">): RunImageApi {
  const api = Object.fromEntries(
    RUN_IMAGE_METHODS.map((name) => [name, (...args: unknown[]) => panelCall(name, ...args)]),
  ) as unknown as RunImageApi;
  api.sandbox_container_create = async (spec, generation) => {
    const chat = env.chatId();
    if (!chat) return { ok: false, code: "invalid", error: NO_CHAT_FOR_CREATE };
    const r = await panelCall<{ name?: string; state?: string } | CreateRefusal>("sandbox_container_create", { ...spec, chat_id: chat }, generation);
    if (refused(r)) return r as CreateRefusal;
    const name = (r as { name?: string }).name ?? spec.name;
    const { all } = await fetchAllRows().catch(() => ({ all: [] as SandboxRow[] }));
    const containers = all.filter((x) => x.kind === "container" && (x.name === name || (x as NetMemberRow).container === name));
    const row = containers.find((x) => x.conv_id === chat) ?? containers[0];
    const rowId = row?.id ?? "";
    env.reload(); // list again so the new row shows
    const now = Date.now() / 1000;
    // RunImage tracks a job after create (it reads job.state); the backend's create is already settled.
    const job: SandboxJob = { id: `create:${rowId || name}`, row_id: rowId, action: "start", state: "done", started: now, ended: now };
    return { ok: true, generation: env.generation(), row_id: rowId, job };
  };
  return api;
}

const checkApi: CheckApi = {
  start: (mode) => panelCall("sandbox_check", mode),
  result: (id) => panelCall("sandbox_check_result", id),
};

const panelMetrics: MetricsFetch = (rowIds, since, range) => panelCall("sandbox_metrics", rowIds, since, range);

/** `sandbox_metrics`' figures now: one per measured row (by meter name and chat), the VM and the PC. */
export interface MetricsNow {
  rows?: { name: string; sandbox: string; cpu_percent: number; memory_mb: number }[];
  /** Every row's cap now, by the same names. */
  limits?: ({ sandbox: string; name: string } & SandboxLimits)[];
  vm?: { memory_mb: number } | null;
  pc?: { free_mb: number } | null;
  at_ms?: number;
}

/** The rows with their meters from `sandbox_metrics`: wire rows carry none, so every row read
 *  "CPU — · —" and the totals "Sandboxes: —". A row the meter didn't measure keeps none. */
export function withMeters(rows: readonly SandboxRow[], now: MetricsNow | null): SandboxRow[] {
  // An app's meter is named `<chat>/<app>`.
  const key = (chat: string, name: string) => `${chat}\n${name.startsWith(`${chat}/`) ? name.slice(chat.length + 1) : name}`;
  const meters = new Map((now?.rows ?? []).map((m) => [key(m.sandbox, m.name), m]));
  const caps = new Map((now?.limits ?? []).map((c) => [key(c.sandbox, c.name), c]));
  const at = Math.floor((now?.at_ms ?? Date.now()) / 1000);
  return rows.map((r) => {
    // Read under the engine's own name: the row shows its service's, or a shorter one.
    const k = key(r.conv_id ?? "", (r as NetMemberRow).container ?? (r.kind === "stack" && r.project ? r.project : r.name));
    const m = meters.get(k);
    const cap = r.kind === "sandbox" ? undefined : caps.get(k);
    if (!m && !cap) return r;
    return {
      ...r,
      ...(m ? { stale: false, meter: { ...r.meter, memory_mb: m.memory_mb, cpu_percent: m.cpu_percent, at } } : {}),
      ...(cap ? { limits: { memory_mb: cap.memory_mb, cpus: cap.cpus, enforced_by: cap.enforced_by } } : {}),
    };
  });
}
const panelPods: PodsFetch = async (rowId) => (await unwrap<{ pods: PodFigure[] }>(panelCall("sandbox_pods", rowId))).pods;
const panelRules = (convId: string) => unwrap<SandboxRules>(panelCall("sandbox_rules", convId));
const panelSetBudget: SetBudget = (patch) => panelCall("sandbox_set_budget", patch);
const panelSetLimits: SetLimits = (rowId, limits, force = false) => panelCall("sandbox_set_limits", rowId, limits, force);

const activityError = (r: Refused) => new ActivityApiError(r.code === "disconnected" ? "offline" : r.code === "not_found" ? "not_found" : "failed", r.error ?? "Failed");
async function activityUnwrap<T>(p: Promise<unknown>): Promise<T> {
  const r = await p;
  if (refused(r)) throw activityError(r);
  return r as T;
}
export function toActivityJob(j: SandboxJob): ActivityJob {
  const phase = j.state === "queued" ? "queued" : j.state === "running" ? "active" : "finished";
  return {
    id: j.id,
    kind: j.action,
    label: j.error ? `${j.action}: ${j.error}` : j.action,
    phase,
    queuedAt: j.started * 1000,
    startedAt: j.state === "queued" ? undefined : j.started * 1000,
    endedAt: j.ended ? j.ended * 1000 : undefined,
    progress: j.progress === undefined ? undefined : { done: Math.round(j.progress * 100), total: 100 },
    outcome: j.state === "done" ? "ok" : j.state === "failed" ? "failed" : j.state === "cancelled" ? "cancelled" : undefined,
    cancellable: phase !== "finished",
    retry: j.state === "failed" && j.row_id ? {} : undefined,
  };
}
/** Recovery (last healthy comparison): sandbox_change_* take the project too, so two chats with a
 * same-named service stay apart; the pane names only the service, the selected row gives the project. */
export function makeRecoveryApi(project: () => string): RecoveryApi {
  return {
    compare: (service) => activityUnwrap(panelCall("sandbox_change_compare", project(), service)),
    propose: (service, field) => activityUnwrap(panelCall("sandbox_change_propose", project(), service, field)),
    apply: (service, previewId) => activityUnwrap(panelCall("sandbox_change_apply", project(), service, previewId)),
    undo: (service) => activityUnwrap(panelCall("sandbox_change_undo", project(), service)),
  };
}
function makeActivityApi(generation: () => number, project: () => string): ActivityApi {
  let jobs: SandboxJob[] = [];
  return {
    async jobs() {
      const page = await activityUnwrap<SandboxPage<SandboxJob>>(panelCall("sandbox_jobs", "", 100));
      jobs = page.items;
      return { jobs: jobs.map(toActivityJob), partial: page.next_cursor !== null };
    },
    async cancel(jobId) {
      await activityUnwrap(panelCall("sandbox_job_cancel", jobId));
    },
    // Runs the failed job's action again on its row; the backend refuses a second launch.
    async retry(jobId) {
      const job = jobs.find((j) => j.id === jobId);
      if (!job?.row_id || job.action === "recover") throw new ActivityApiError("not_found", "That job can't be retried here.");
      const r = await activityUnwrap<{ job: SandboxJob }>(panelCall("sandbox_action", job.row_id, job.action, generation()));
      return { jobId: r.job.id };
    },
    timeline: (jobId, filter) => activityUnwrap(panelCall("sandbox_timeline", jobId, filter)),
    diagnosticPreview: () => activityUnwrap(panelCall("sandbox_diagnostic_preview")),
    async checkPc() {
      const { checks } = await activityUnwrap<{ checks: SandboxCheck[] }>(panelCall("sandbox_checks"));
      return { items: checks.map((c) => ({ id: c.id, ok: c.status === "pass" || c.status === "skipped", text: c.detail ? `${c.label}: ${c.detail}` : c.label, fix: c.fix })) };
    },
    recovery: makeRecoveryApi(project),
  };
}

// ── The panel transport: rows and commands for the pages that use the shell contract ──

/** What the transport asks the shell for: the generation it holds and where commands lead. */
interface ShellEnv {
  generation(): number;
  overview(): SandboxOverview | null;
  rows(): readonly SandboxRow[];
  open(rowId: string, tab: SandboxDetailTab): void;
  openByName(name: string, tab: SandboxDetailTab): void;
  goTo(page: PageTabId): void;
  reload(): void;
  /** The chat of the selected row or sandbox ('' when none): Run image creates for it. */
  chatId(): string;
  /** The selected row's project ('' when none): recovery compares within it. */
  project(): string;
}

async function fetchAllRows(): Promise<{ all: SandboxRow[]; gen: number }> {
  const all: SandboxRow[] = [];
  let cursor = "";
  let gen = 0;
  for (let page = 0; page < MAX_PAGES; page++) {
    const reply = await panelCall<SandboxReply<SandboxPage<SandboxRow>>>("sandbox_rows", cursor, 100, "");
    if (!reply.ok) throw new CallError(reply);
    all.push(...reply.items);
    gen = reply.generation;
    if (!reply.next_cursor) break;
    cursor = reply.next_cursor;
  }
  return { all: fromWire(all), gen };
}

function imageDetail(r: SandboxRow): { size_mb?: unknown; created?: unknown } {
  const raw = (r as { detail?: unknown }).detail;
  try {
    return typeof raw === "string" ? ((JSON.parse(raw) as object | null) ?? {}) : {};
  } catch {
    return {};
  }
}

const projectState = (r: SandboxRow): ProjectState =>
  r.state === "running" || r.state === "starting" || r.state === "failed" ? r.state : "stopped";

/** The saved rows in each page's own row shape. */
export function rowsForPage(page: SandboxPageId, all: readonly SandboxRow[]): SandboxContractRow[] {
  const byId = new Map(all.map((r) => [r.id, r]));
  // A chat is shown by its name, never its id.
  const chats = new Map(all.flatMap((r) => (r.conv_id && chatTitle(r) ? [[r.conv_id, chatTitle(r)!] as const] : [])));
  switch (page) {
    case "images":
      // `sandbox_rows` sends an image's size and build time in its `detail` (podman's own answer), never a meter.
      return all.filter((r) => r.kind === "image").map((r): SandboxImageRow => {
        const d = imageDetail(r);
        return {
          id: r.id, name: r.name, size_mb: typeof d.size_mb === "number" && d.size_mb > 0 ? d.size_mb : null,
          created: typeof d.created === "number" && d.created > 0 ? d.created : 0, conv_id: r.conv_id, stale: r.stale, updated: r.updated,
          chat_title: chats.get(r.conv_id ?? ""),
          in_use_by: all.filter((c) => c.kind === "container" && c.image === r.name).map((c) => (c.project ? `${plainName(c.project, c.conv_id)} › ${c.name}` : c.name)),
        };
      });
    case "stacks":
      return all
        .filter((r) => r.kind === "stack" || (r.kind === "container" && (!r.parent_id || byId.get(r.parent_id)?.kind === "sandbox")))
        .map((r): ProjectRow => ({
          id: r.id,
          name: r.name,
          kind: r.kind === "stack" ? "compose" : "image",
          ownerChatId: r.conv_id,
          ownerChat: chats.get(r.conv_id ?? ""),
          state: projectState(r),
          health: (r as NetMemberRow).health,
          image: r.kind === "stack" ? undefined : r.image,
          endpoints: r.ports?.map((p) => `localhost:${p}`),
          cpuPct: r.meter?.cpu_percent,
          memMb: r.meter?.memory_mb,
          services: all.filter((s) => s.parent_id === r.id).map((s) => ({
            id: s.id, name: s.name, state: projectState(s), health: (s as NetMemberRow).health, image: s.image, endpoints: s.ports?.map((p) => `localhost:${p}`),
          })),
          lastSeen: r.updated > 0 ? new Date(r.updated * 1000).toISOString() : undefined,
          stale: r.stale,
        }));
    case "networks": {
      // depends_on names a service of the same project, on whichever network it shares.
      const every = all.flatMap((r) => (r as NetMemberRow).members ?? []);
      const idOf = (project: string, name: string) => every.find((m) => m.project === project && m.name === name)?.id;
      return all.filter((r) => r.kind === "network").map((r): NetworkRow => {
        const members = (r as NetMemberRow).members ?? [];
        const projects = [...new Set(members.map((m) => m.project || m.container))];
        return {
          id: r.id,
          name: r.name,
          kind: r.conv_id && !r.name.startsWith("ducky-net-") ? "project" : "shared",
          participants: members.length ? projects.map((project) => ({ project, joined: true })) : r.project ? [{ project: r.project, joined: true }] : [],
          sandboxes: [...new Set(members.map((m) => m.conv_id).filter(Boolean))].map((id) => chats.get(id) ?? id),
          services: members.map((m) => ({
            id: m.id, project: m.project || m.container, name: m.name, aliases: m.aliases, containerPort: m.containerPorts[0] ?? null, hostPort: m.ports[0] ?? null,
            owner: m.running ? m.container : null, state: m.running ? "reachable" : "last_known",
            dependsOn: m.project ? m.dependsOn.map((d) => idOf(m.project, d)).filter((id): id is string => !!id) : [],
          })),
        };
      });
    }
    case "clusters":
      return all.filter((r) => r.kind === "cluster");
    default:
      return all.filter((r) => r.kind !== "sandbox");
  }
}

/** The backend's word for a running engine is "ready" (`inventory::engine_word`): asking for "running"
 *  alone offered Start on an engine that runs. */
const engineUp = (engine: SandboxOverview["engine"]) => engine === "ready" || engine === "running";

/** The commands each page offers; the transport maps them to the backend. */
function commandsFor(page: SandboxPageId, overview: SandboxOverview | null): SandboxCommand[] {
  switch (page) {
    case "images":
      return [
        { id: IMAGE_REMOVE_COMMAND, label: "Delete", destructive: true, needsSelection: true },
        ...(overview && !engineUp(overview.engine) ? [{ id: VM_START_COMMAND, label: "Start the engine" }] : []),
      ];
    case "networks":
      // No publish: a running container's ports can't change, and no backend recreates one for it yet.
      return [NETWORK_COMMANDS.join, NETWORK_COMMANDS.leave, NETWORK_COMMANDS.logs].map((id) => ({ id, label: id.replace(/_/g, " ") }));
    case "stacks":
      return Object.values(PROJECT_COMMANDS).map((id) => ({ id, label: id.replace(/-/g, " ") }));
    default:
      return [];
  }
}

export function panelTransport(env: ShellEnv): SandboxTransport {
  return {
    async list(page) {
      const got = await fetchAllRows();
      return rowsForPage(page, got.all);
    },
    async run(_page, commandId, rowIds) {
      const gen = env.generation();
      // A Start / Stop / Restart answers its tab job at once: follow it to its end, then list
      // again, so the row shows its new state then and not at the next poll (over 20 s).
      const each = async (call: (id: string) => Promise<unknown>) => {
        if (rowIds.some((id) => id.startsWith(`${STACK_ID}/`))) throw new CallError({ error: NO_PROJECT_CHAT });
        const ended = await Promise.all(rowIds.map(async (id) => followTabJob(await call(id), (job) => panelCall("sandbox_job", job))));
        env.reload();
        for (const r of ended) if (refused(r)) throw new CallError({ error: r.error ?? "Refused", fix: r.fix });
      };
      switch (commandId) {
        case "refresh":
          return env.reload();
        case "start":
        case "resume":
          return each((id) => panelCall("sandbox_action", id, "start", gen));
        case "stop":
        case "restart":
          return each((id) => panelCall("sandbox_action", id, commandId, gen));
        case "remove":
          return each((id) => panelCall("sandbox_action", id, "delete", gen));
        case IMAGE_REMOVE_COMMAND:
          return each((id) => panelCall("sandbox_image_remove", id));
        case "logs":
        case NETWORK_COMMANDS.logs:
          return env.open(rowIds[0], "logs");
        case "terminal":
        case "details":
        case "stats":
          return env.open(rowIds[0], commandId);
        case "run-image":
          return env.goTo("containers");
        case "build-dockerfile":
          return env.goTo("builds");
        case "open-compose":
          return env.goTo("stacks");
        default: {
          // clear, delete-volumes, vm_start, network_join/leave: the backend's own method.
          const r = await panelCall(`sandbox_${commandId.replace(/-/g, "_")}`, rowIds, gen);
          if (refused(r)) throw new CallError({ error: r.error ?? "Refused", fix: r.fix });
        }
      }
    },
  };
}

// ── Page host: one lazy page with its rows, load state, cancellation and focus return ──

class PageBoundary extends Component<{ name: string; children: ReactNode }, { error: string }> {
  state = { error: "" };
  static getDerivedStateFromError(e: Error) {
    return { error: e.message || "It stopped." };
  }
  componentDidCatch(_e: Error, _info: ErrorInfo) {}
  render() {
    if (!this.state.error) return this.props.children;
    return (
      <div role="alert" className="sandbox-tab__error">
        <span>{this.props.name} stopped: {this.state.error}</span>
        <button type="button" onClick={() => this.setState({ error: "" })}>Retry</button>
      </div>
    );
  }
}

interface PageHostProps {
  mount: SandboxPageMount;
  transport: SandboxTransport;
  overview: SandboxOverview | null;
  narrow: boolean;
  /** Rises when the shell's saved rows change or it reconnects: the page lists again. */
  revision: number;
  /** The header's search: only rows whose name has it. */
  query: string;
}

function PageHost({ mount, transport, overview, narrow, revision, query }: PageHostProps) {
  const [Page, setPage] = useState<ComponentType<SandboxPageContext> | null>(null);
  const [loadError, setLoadError] = useState("");
  const [rows, setRows] = useState<readonly SandboxContractRow[]>([]);
  const [load, setLoad] = useState<LoadState>("loading");
  const [error, setError] = useState<string>();
  const [rowState, setRowState] = useState<RowState>(EMPTY_ROW_STATE);
  const [gen, setGen] = useState(0);
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    let live = true;
    setPage(null);
    setLoadError("");
    mount.load().then(
      (C) => live && setPage(() => C),
      (e: Error) => live && setLoadError(e.message || "The page didn't load."),
    );
    return () => void (live = false);
  }, [mount, attempt]);

  useEffect(() => {
    const ac = new AbortController();
    transport.list(mount.id, ac.signal).then(
      (next) => {
        if (ac.signal.aborted) return;
        setRows(next);
        setRowState((s) => reconcileRowState(s, next));
        setLoad("ready");
        setError(undefined);
      },
      (e: CallError) => {
        if (ac.signal.aborted) return;
        setLoad(/answering|offline|disconnected/i.test(e.message) ? "offline" : "error");
        setError(e.fix ? `${e.message} ${e.fix}` : e.message);
      },
    );
    return () => ac.abort();
  }, [transport, mount, gen, revision]);

  const runCommand = useCallback(
    async (commandId: string, rowIds: readonly string[]) => {
      setRowState((s) => withPending(s, rowIds, commandId));
      try {
        await transport.run(mount.id, commandId, rowIds, new AbortController().signal);
      } finally {
        setRowState((s) => withPending(s, rowIds, null));
        setGen((g) => g + 1);
      }
    },
    [transport, mount],
  );
  const onSelect = useCallback((ids: readonly string[]) => setRowState((s) => ({ selected: new Set(ids), pending: s.pending })), []);

  if (loadError) {
    return (
      <div role="alert" className="sandbox-tab__error">
        <span>{mount.title} didn't load: {loadError}</span>
        <button type="button" onClick={() => setAttempt((a) => a + 1)}>Retry</button>
      </div>
    );
  }
  if (!Page) return <p className="sandbox-tab__muted" role="status">Loading {mount.title}…</p>;
  const found = query ? rows.filter((r) => String((r as { name?: string }).name ?? "").toLowerCase().includes(query)) : rows;
  return (
    <div className={pageClass(mount.id)}>
      <PageBoundary name={mount.title}>
        <Page id={mount.id} rows={found} load={load} error={error} rowState={rowState} onSelect={onSelect}
          commands={commandsFor(mount.id, overview)} runCommand={runCommand} narrow={narrow}
          captureFocus={captureFocusReturn} transport={transport} />
      </PageBoundary>
    </div>
  );
}

// ── Detail panes: the owners' Logs, Terminal, Stats and Details for the selected row ──

const LogsPane = lazy(() => import("./sandbox/LogsPane"));
const TerminalTab = lazy(() => import("./sandbox/TerminalTab").then((m) => ({ default: m.TerminalTab })));
const DetailsPane = lazy(() => import("./sandbox/DetailsPane"));
const StatsPage = lazy(() => import("./sandbox/StatsPane").then((m) => ({ default: m.StatsPage })));
const StatsPane = lazy(() => import("./sandbox/StatsPane"));
const EngineBar = lazy(() => import("./sandbox/EngineBar"));
const ActivityPane = lazy(() => import("./sandbox/ActivityPane"));
const LimitsPopover = lazy(() => import("./sandbox/LimitsPopover").then((m) => ({ default: m.LimitsPopover })));
const RowLimitsButton = lazy(() => import("./sandbox/LimitsPopover").then((m) => ({ default: m.RowLimitsButton })));

// Ducky's own containers are `service` rows: without it the menu offered Logs the pane refused.
const LOG_KINDS = new Set<SandboxRowKind>(["app", "container", "service", "stack"]);

// ── OS picker (OS14): run a sandbox as a Linux distribution instead of this PC's own OS ──

interface SandboxOsInfo {
  /** "" = this PC. */
  os: string;
  choices: { id: string; label: string }[];
  pc: string;
  vm_ready: boolean;
  /** Set while this Ducky leaves a Linux OS out: its one sentence (with the way back when one is saved). */
  note?: string;
  not_in_this_version?: Later;
}

// ── Not in this version: what this Ducky's backend says it leaves out, each with its one sentence ──

/** Feature → the backend's sentence; a feature it offers has no key. */
export type Later = Partial<Record<"os" | "stacks" | "kube" | "cluster", string>>;

/** What this Ducky leaves out (`sandbox_os_get` says; it needs no chat and no engine). `null` while it is asked. */
function useLater(): Later | null {
  const [later, setLater] = useState<Later | null>(null);
  useEffect(() => {
    let live = true;
    void panelCall<({ ok: true } & SandboxOsInfo) | Refused>("sandbox_os_get", "").then(
      (r) => live && setLater(refused(r) ? {} : r.not_in_this_version ?? {}),
      () => live && setLater({}),
    );
    return () => void (live = false);
  }, []);
  return later;
}

/** The sentences for the features in `keys` this Ducky leaves out, shown in place of their controls. */
function LaterNotice({ said }: { said: string[] }) {
  return (
    <div className="sandbox-tab__muted" role="status">
      {said.map((s) => <p key={s}>{s}</p>)}
    </div>
  );
}

/** `Page`, or the sentence of each feature in `keys` that is left out: no control that leads to a refusal. */
export function laterOr<P extends object>(keys: (keyof Later)[], Page: ComponentType<P>): ComponentType<P> {
  return function LaterPage(props: P) {
    const later = useLater();
    if (!later) return null;
    const said = keys.map((k) => later[k]).filter((s): s is string => !!s);
    return said.length ? <LaterNotice said={said} /> : <Page {...props} />;
  };
}

const PC_NAMES: Record<string, string> = { windows: "Windows", macos: "macOS", linux: "Linux" };
export const OS_HELP = "Linux runs in Ducky's Linux VM. Files in work stay; programs installed in the old one are gone. It applies to the next command.";
export const VM_NOT_READY = "Ducky's Linux VM isn't set up on this PC yet.";

/** The selected sandbox's OS. Calls go positionally (`sandbox_os_get(chat_id)`, `sandbox_os_set(os, chat_id)`):
 * the panel binds them by name, so the backend reads `{chat_id}` and `{os, chat_id}`. Never called without a chat. */
function OsPicker({ chatId, setUpVm }: { chatId: string; setUpVm?: () => Promise<unknown> }) {
  const [info, setInfo] = useState<SandboxOsInfo | null>(null);
  const [value, setValue] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [reloads, setReloads] = useState(0);
  const selectId = `sandbox-os-${chatId}`;

  useEffect(() => {
    let live = true;
    void panelCall<({ ok: true } & SandboxOsInfo) | Refused>("sandbox_os_get", chatId).then(
      (r) => {
        if (!live) return;
        // A Ducky without the picker (unsupported) shows nothing rather than an error.
        if (refused(r)) return setError(r.code === "unsupported" ? "" : r.error ?? "Couldn't read the sandbox's OS.");
        setInfo(r);
        setValue(r.os);
      },
      () => live && setError("Couldn't read the sandbox's OS."),
    );
    return () => void (live = false);
  }, [chatId, reloads]);

  const change = async (next: string) => {
    setValue(next);
    setError("");
    setBusy(true);
    let r: { ok: true; os: string } | Refused;
    try {
      r = await panelCall<{ ok: true; os: string } | Refused>("sandbox_os_set", next, chatId);
    } catch (e) {
      r = { ok: false, error: (e as Error).message || "The OS wasn't changed." } as Refused;
    } finally {
      // A call that threw used to leave the picker greyed out for good.
      setBusy(false);
    }
    if (refused(r)) {
      setError(r.error ?? "The OS wasn't changed.");
      setValue(info?.os ?? ""); // back to the saved value
      return;
    }
    setReloads((n) => n + 1);
  };

  if (!info) return error ? <p className="sandbox-tab__os-error" role="alert">{error}</p> : null;
  // A Linux OS is not in this version: no picker. A sandbox an earlier version set to Linux
  // shows the sentence and its one way on, back to this PC.
  if (info.note) {
    if (!info.os) return null;
    return (
      <div className="sandbox-tab__os">
        <p className="sandbox-tab__muted" role="status">{info.note}</p>
        <button type="button" className="sandbox-tab__back" disabled={busy} onClick={() => void change("")}>Switch back to this PC</button>
        {error ? <span className="sandbox-tab__os-error" role="alert">{error}</span> : null}
      </div>
    );
  }
  return (
    <div className="sandbox-tab__os">
      <label htmlFor={selectId}>Operating system</label>
      <select id={selectId} value={value} disabled={busy} onChange={(e) => void change(e.target.value)}
        aria-describedby={`${selectId}-help`}>
        <option value="">This PC ({PC_NAMES[info.pc] ?? info.pc})</option>
        {info.choices.map((c) => <option key={c.id} value={c.id}>{c.label}</option>)}
      </select>
      {error ? <span className="sandbox-tab__os-error" role="alert">{error}</span> : null}
      <p id={`${selectId}-help`} className="sandbox-tab__muted">{OS_HELP}</p>
      {info.vm_ready ? null : (
        <p className="sandbox-tab__muted">
          {VM_NOT_READY}{" "}
          {setUpVm ? (
            <button type="button" className="sandbox-tab__back"
              onClick={() => void setUpVm().then(() => setReloads((n) => n + 1), (e: Error) => setError(e.message))}>
              Set up the Linux VM
            </button>
          ) : null}
        </p>
      )}
    </div>
  );
}

/** Every dashboard page but the Sandboxes list, in tab order, each with its own API props. */
function buildPageMounts(env: ShellEnv): SandboxPageMount[] {
  const runImageApi = makeRunImageApi(env); // one object for the tab's life: RunImage keys effects on it
  // The chat Compose previews for: the selected project row's owner, else the tab's chat.
  let composeChat = "";
  const composeApi = makeComposeApi(() => composeChat); // one object: ComposeProject keys effects on it
  function StacksPageWith(ProjectList: ComponentType<ProjectListProps>, ComposeProject: ComponentType<ComposeProjectProps>) {
    return function StacksPage(ctx: SandboxPageProps) {
      const projectId = [...ctx.rowState.selected][0];
      const projectChat = projectId ? env.rows().find((r) => r.id === projectId)?.conv_id : undefined;
      composeChat = projectChat || env.chatId();
      const later = useLater();
      return (
        <>
          <ProjectList {...ctx} setup={projectSetup(env.overview())} />
          {!later ? null : later.stacks ? (
            <LaterNotice said={[later.stacks]} />
          ) : composeChat ? (
            <ComposeProject key={composeChat} api={composeApi} availableFiles={[]} availableProfiles={[]} onOpenSource={() => undefined}
              onOpenView={(view, service) => env.openByName(service, view === "limits" ? "details" : view)} />
          ) : (
            <p className="sandbox-tab__muted" role="status">{NO_CHAT_FOR_COMPOSE}</p>
          )}
        </>
      );
    };
  }
  function BudgetsPage() {
    const [now, setNow] = useState<MetricsNow | null>(null);
    const ov = env.overview();
    useEffect(() => {
      let live = true;
      const ask = () =>
        void panelCall<MetricsNow & { ok?: boolean }>("sandbox_metrics", [], 0, "").then((r) => live && r?.ok !== false && setNow(r), () => undefined);
      ask();
      const stop = setVisibleInterval(ask, POLL_MS);
      return () => {
        live = false;
        stop();
      };
    }, []);
    return (
      <Suspense fallback={<p className="sandbox-tab__muted" role="status">Loading…</p>}>
        <StatsPane rows={withMeters(env.rows().filter((r) => LIFECYCLE.has(r.kind)), now)} os={ov?.os} metrics={panelMetrics} pods={panelPods}
          vmMemoryMb={now?.vm?.memory_mb ?? null} pcFreeMb={now?.pc?.free_mb ?? null} onSelect={(id) => env.open(id, "stats")} />
      </Suspense>
    );
  }
  return [
    definePage<RunImageProps>({
      id: "containers",
      title: "Run image",
      load: () => import("./sandbox/RunImage"),
      props: () => {
        const ov = env.overview();
        return {
          api: runImageApi, project: env.project(), permissions: ov?.permissions ?? [], supports: ov?.supports ?? [],
          generation: env.generation(), onFocusRow: (id) => env.open(id, "details"), onStale: env.reload,
        };
      },
    }),
    definePage<SandboxPageProps>({ id: "images", title: "Images", load: () => import("./sandbox/ImagesPage"), props: (ctx) => ctx }),
    definePage<SandboxPageProps>({
      id: "stacks",
      title: "Projects",
      load: async () => {
        const [list, compose] = await Promise.all([import("./sandbox/ProjectList"), import("./sandbox/ComposeProject")]);
        return { default: StacksPageWith(list.default, compose.default) };
      },
      props: (ctx) => ctx,
    }),
    definePage<SandboxPageProps>({ id: "networks", title: "Networks", load: () => import("./sandbox/NetworksPage"), props: (ctx) => ctx }),
    definePage<SandboxPageProps & { chatId?: string; chatIds?: readonly string[] }>({
      id: "clusters",
      title: "Clusters",
      load: async () => ({ default: laterOr(["cluster", "kube"], (await import("./sandbox/KubernetesPane")).default) }),
      props: (ctx) => ({ ...ctx, chatId: env.chatId(), chatIds: kubeChats(env.rows()) }),
    }),
    definePage<SandboxPageProps>({ id: "budgets", title: "Use and limits", load: async () => ({ default: BudgetsPage }), props: (ctx) => ctx }),
    definePage<BuildsPageProps>({
      id: "builds",
      title: "Builds",
      load: () => import("./sandbox/BuildsPage"),
      props: (ctx) => ({ api: buildsApi, onOpenImage: () => env.goTo("images"), narrow: ctx.narrow }),
    }),
    definePage<{ api: VolumesApi }>({
      id: "volumes",
      title: "Volumes",
      load: () => import("./sandbox/VolumesPage").then((m) => ({ default: m.VolumesPage })),
      props: () => ({ api: volumesApi }),
    }),
    definePage<{ api: StorageApi }>({
      id: "storage",
      title: "Storage",
      load: () => import("./sandbox/StoragePage").then((m) => ({ default: m.StoragePage })),
      props: () => ({ api: storageApi }),
    }),
  ];
}

function PaneDetail({ target, tab, wall, tick, services }: {
  target: SandboxTarget;
  tab: SandboxDetailTab;
  wall?: SandboxWall;
  tick: number;
  services: readonly SandboxRow[];
}) {
  const row = target.kind === "row" ? target.row : target.group.sandbox;
  const rowChat = row?.conv_id ?? "";
  const inspect = useMemo(() => makeInspectApi(rowChat), [rowChat]);
  if (!row) return <DefaultDetail target={target} tab={tab} />;
  const name = row.name;
  let body: ReactNode;
  if (tab === "logs") {
    body = LOG_KINDS.has(row.kind) ? (
      <LogsPane rowId={row.id} kind={row.kind as LogsRowKind} running={isRunning(row)} services={services.map((s) => s.name)}
        fetchLogs={panelFetchLogs} />
    ) : <p className="sandbox-tab__muted">A {row.kind} has no logs.</p>;
  } else if (tab === "terminal") {
    body = <TerminalTab row={row} visible wall={wall} />;
  } else if (tab === "stats") {
    body = <StatsPage row={row} services={services} metrics={panelMetrics} pods={panelPods} tick={tick} />;
  } else {
    body = <DetailsPane row={row} fetchRules={panelRules} inspect={row.kind === "container" ? inspect : undefined} />;
  }
  return (
    <PageBoundary name={`${name}'s ${tab}`}>
      <Suspense fallback={<p className="sandbox-tab__muted" role="status">Loading…</p>}>{body}</Suspense>
    </PageBoundary>
  );
}

interface RowAction {
  label: string;
  title: string;
  icon: ReactNode;
  run: () => void;
  danger?: boolean;
  disabled?: boolean;
}

/** Secondary row actions behind one button (narrow widths); arrows move, Escape returns to the button. */
function MoreActions({ name, items }: { name: string; items: readonly RowAction[] }) {
  const [open, setOpen] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (open) menu.current?.querySelector<HTMLElement>("[role=menuitem]")?.focus();
  }, [open]);
  if (!items.length) return null;
  const onKey = (e: KeyboardEvent) => {
    if (e.key === "Escape" || e.key === "Tab") {
      if (e.key === "Escape") e.preventDefault();
      setOpen(false);
      trigger.current?.focus();
      return;
    }
    const all = [...(menu.current?.querySelectorAll<HTMLElement>("[role=menuitem]") ?? [])];
    const next = rovingIndex(e.key, all.indexOf(document.activeElement as HTMLElement), all.length);
    if (next === null) return;
    e.preventDefault();
    all[next]?.focus();
  };
  return (
    <span className="sandbox-tab__more">
      <button ref={trigger} type="button" className="icon-btn" title="More actions" aria-label={`More actions for ${name}`}
        aria-haspopup="menu" aria-expanded={open} onClick={() => setOpen((o) => !o)}>
        <Icons.MoreHorizontal />
      </button>
      {open ? (
        <div ref={menu} role="menu" aria-label={`Actions for ${name}`} className="sandbox-tab__menu" onKeyDown={onKey}>
          {items.map((a) => (
            <button key={a.label} type="button" role="menuitem" tabIndex={-1} disabled={a.disabled}
              className={a.danger ? "is-danger" : undefined}
              onClick={() => {
                setOpen(false);
                a.run();
              }}>
              {a.icon} {a.label}
            </button>
          ))}
        </div>
      ) : null}
    </span>
  );
}

export function SandboxView({ route, detail, widthPx }: SandboxViewProps) {
  const [overview, setOverview] = useState<SandboxOverview | null>(null);
  const [rows, setRows] = useState<SandboxRow[] | null>(null);
  const [apps, setApps] = useState<SandboxApp[]>([]);
  const [loadFailure, setLoadFailure] = useState<Failure | null>(null);
  const [actionFailure, setActionFailure] = useState<Failure | null>(null);
  const [busy, setBusy] = useState("");
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState<Filter>("all");
  const [ticked, setTicked] = useState<ReadonlySet<string>>(new Set());
  /** Stacks whose services are folded away; a stack shows them until then. */
  const [folded, setFolded] = useState<ReadonlySet<string>>(new Set());
  const [sort, setSort] = useState<Sort>("name");
  /** What runs uses now (`sandbox_metrics`), asked with each poll. */
  const [now, setNow] = useState<MetricsNow | null>(null);
  const [morePages, setMorePages] = useState(false);
  const [limits, setLimits] = useState<ReturnType<typeof sandboxLimitsInfo> | null>(null);
  const [shownCount, setShownCount] = useState<Readonly<Record<string, number>>>({});
  const [selection, setSelection] = useState<Selection>(remembered.selection);
  const [tab, setTab] = useState<SandboxDetailTab>(remembered.tab);
  const [page, setPage] = useState<PageTabId>(remembered.page);
  /** The page the details pane was opened on: it shows there only, so another page's tab shows that page
   *  (the Clusters page for the selected row's chat, never the row's details in its place). */
  const [paneHome, setPaneHome] = useState<PageTabId>(remembered.paneHome);
  const [showActivity, setShowActivity] = useState(false);
  /** Bumped by each poll (StatsPage asks history with it). */
  const [tick, setTick] = useState(0);
  /** Rises when the saved rows change or the backend answers again: pages list again. */
  const [revision, setRevision] = useState(0);
  const failedBefore = useRef(false);
  const pageTabRefs = useRef<(HTMLButtonElement | null)[]>([]);
  const [measured, setMeasured] = useState(() => (typeof window === "undefined" ? SPLIT_WIDTH_PX : window.innerWidth));
  const generation = useRef(0);
  const seq = useRef(0);
  const mounted = useRef(true);
  const rootRef = useRef<HTMLDivElement>(null);
  /** The list's own scroller: the header and the engine bar stay put. */
  const listRef = useRef<HTMLDivElement>(null);
  const tabRefs = useRef<(HTMLButtonElement | null)[]>([]);
  /** Where to go back to when the pane closes: the opener, its row, and the list's scroll. */
  const returnTo = useRef<{ el: Element | null; rowId?: string; scroll: number } | null>(null);
  const restorePending = useRef(false);

  // Aborted when the tab closes: a Start / Stop job's follow-up stops polling.
  const unmounted = useRef(new AbortController());
  useEffect(() => {
    // Made here, not only at first render: a remount (StrictMode) gets a live one again.
    mounted.current = true;
    unmounted.current = new AbortController();
    return () => {
      mounted.current = false;
      unmounted.current.abort();
    };
  }, []);
  useEffect(() => {
    remembered = { selection, tab, page, paneHome };
  }, [selection, tab, page, paneHome]);

  useLayoutEffect(() => {
    const el = rootRef.current;
    if (widthPx !== undefined || !el || typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(([entry]) => setMeasured(entry.contentRect.width));
    ro.observe(el);
    return () => ro.disconnect();
  }, [widthPx]);
  const width = widthPx ?? measured;
  const narrow = width < NARROW_WIDTH_PX;
  const layout = narrow ? "single" : width < SPLIT_WIDTH_PX ? "stacked" : "split";

  const load = useCallback(async () => {
    const n = ++seq.current;
    const api = getApi();
    // Beside the rows, never before them: a slow meter doesn't hold up the list.
    void panelCall<MetricsNow & { ok?: boolean }>("sandbox_metrics", [], 0, "").then(
      (m) => void (mounted.current && m && m.ok !== false && setNow(m)),
      () => undefined,
    );
    try {
      if (!api?.sandbox_rows) throw new CallError({ error: "This Ducky can't list sandboxes yet.", fix: "Update Ducky." });
      const [ov, got, appList] = await Promise.all([
        api.sandbox_overview?.() ?? Promise.resolve(null),
        (async () => {
          const all: SandboxRow[] = [];
          let cursor = "";
          let gen = 0;
          for (let page = 0; page < MAX_PAGES; page++) {
            const reply = await api.sandbox_rows!(cursor, 100, "");
            if (!reply.ok) throw new CallError(reply);
            all.push(...reply.items);
            gen = reply.generation;
            if (!reply.next_cursor) break;
            cursor = reply.next_cursor;
          }
          return { all, gen };
        })(),
        api.sandbox_apps?.().catch(() => null) ?? Promise.resolve(null),
      ]);
      if (ov && !ov.ok) throw new CallError(ov);
      if (!mounted.current || n !== seq.current) return;
      if (got.gen !== generation.current || failedBefore.current) setRevision((r) => r + 1);
      failedBefore.current = false;
      generation.current = got.gen;
      setTick((t) => t + 1);
      setOverview(ov);
      setRows(fromWire(got.all));
      setApps(appList?.ok ? appList.apps ?? [] : []);
      setLoadFailure(null);
    } catch (e) {
      if (!mounted.current || n !== seq.current) return;
      failedBefore.current = true;
      const error = (e as Error).message || "Couldn't list sandboxes.";
      const fix = (e as CallError).fix;
      // The same failure on every poll keeps its alert: a screen reader hears it once.
      setLoadFailure((prev) => (prev && prev.error === error && prev.fix === fix ? prev : { error, fix, retry: () => void load() }));
    }
  }, []);

  useEffect(() => {
    void load();
    return setVisibleInterval(() => void load(), POLL_MS);
  }, [load]);

  /** Runs one action (or several, settled together), then asks again. A failure shows with Retry. */
  const act = useCallback(
    async (key: string, label: string, work: () => Promise<unknown> | undefined) => {
      setBusy(key);
      setActionFailure(null);
      const results: unknown[] = [];
      try {
        const r = await work();
        const follow = (x: unknown) =>
          followTabJob(x, (id) => panelCall("sandbox_job", id), 1000, 600, unmounted.current.signal);
        if (Array.isArray(r)) {
          for (const s of r as PromiseSettledResult<unknown>[]) results.push(s.status === "fulfilled" ? await follow(s.value) : { ok: false, error: String(s.reason) });
        } else results.push(await follow(r));
      } catch (e) {
        results.push({ ok: false, error: (e as Error).message });
      }
      const failed = results.filter((x): x is { ok: false; error?: string; fix?: string } =>
        !!x && typeof x === "object" && (x as { ok?: boolean }).ok === false);
      if (mounted.current) {
        setBusy("");
        if (failed.length) {
          const count = results.length > 1 ? ` (${failed.length} of ${results.length})` : "";
          setActionFailure({
            error: `${label} failed${count}: ${failed[0].error ?? "no reason given"}`,
            fix: failed[0].fix,
            retry: () => void act(key, label, work),
          });
        }
      }
      void load();
    },
    [load],
  );

  const groups = useMemo(() => groupSandboxRows(withMeters(rows ?? [], now)), [rows, now]);
  const allRows = useMemo(() => groups.flatMap((g) => [...g.rows, ...[...g.services.values()].flat()]), [groups]);
  const appOf = (r: SandboxRow) => apps.find((a) => a.conv_id === r.conv_id && a.name === r.name);
  // An older backend's overview had no `supports`: no list means no action, never a crash.
  const supports = (action: "start" | "stop" | "delete") => !overview || (overview.supports ?? []).includes(action);

  // S8.11's target: select its row (opening the stack it sits in) or its sandbox. A target that
  // isn't listed is still selected, so the pane says it is missing instead of showing another row.
  const targetId = route?.row_id;
  const targetPane = DETAIL_TABS.find((t) => t.id === route?.pane)?.id;
  useEffect(() => {
    if (!targetId || !rows) return;
    returnTo.current = null; // nothing on screen opened it: Back goes to its row
    const hit = rows.find((r) => r.id === targetId);
    setPaneHome(page);
    if (hit?.kind === "sandbox") setSelection({ kind: "group", key: `g:${hit.conv_id ?? ""}` });
    else {
      setSelection({ kind: "row", id: targetId });
      if (hit?.parent_id) setFolded((s) => new Set([...s].filter((id) => id !== hit.parent_id)));
    }
    if (targetPane) setTab(targetPane);
    // Only when the target changes or first loads, never on every poll.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [targetId, targetPane, rows === null]);

  const target: SandboxTarget | null = useMemo(() => {
    if (selection?.kind === "row") {
      const row = allRows.find((r) => r.id === selection.id);
      return row ? { kind: "row", row } : null;
    }
    if (selection?.kind === "group") {
      const group = groups.find((g) => g.key === selection.key);
      return group ? { kind: "group", group } : null;
    }
    return null;
  }, [selection, allRows, groups]);

  // A new controller per target and tab: the old one aborts, so its request is dropped.
  const selKey = selectionKey(selection);
  const detailSignal = useMemo(() => new AbortController(), [selKey, tab]);
  useEffect(() => () => detailSignal.abort(), [detailSignal]);

  const pick = (s: Selection, t: SandboxDetailTab) => {
    returnTo.current = {
      el: document.activeElement,
      rowId: s?.kind === "row" ? s.id : undefined,
      scroll: listRef.current?.scrollTop ?? 0,
    };
    setSelection(s);
    setTab(t);
    setPaneHome(page);
  };
  // Pages reach the shell through one stable env that reads the latest state.
  const live = useRef({ rows, overview, pick, load, target: null as SandboxTarget | null });
  live.current = { rows, overview, pick, load, target };
  const env = useMemo<ShellEnv>(() => ({
    generation: () => generation.current,
    overview: () => live.current.overview,
    rows: () => live.current.rows ?? [],
    open: (rowId, t) => live.current.pick({ kind: "row", id: rowId }, t),
    openByName: (name, t) => {
      const hit = (live.current.rows ?? []).find((r) => (r.name === name || (r as NetMemberRow).container === name) && r.kind !== "sandbox");
      if (hit) live.current.pick({ kind: "row", id: hit.id }, t);
    },
    goTo: (id) => setPage(id),
    reload: () => void live.current.load(),
    chatId: () => {
      const t = live.current.target;
      return (t?.kind === "row" ? t.row.conv_id : t?.group.convId) ?? "";
    },
    project: () => {
      const t = live.current.target;
      return (t?.kind === "row" ? t.row.project : t?.group.sandbox?.project) ?? "";
    },
  }), []);
  const mounts = useMemo(() => buildPageMounts(env), [env]);
  const transport = useMemo(() => panelTransport(env), [env]);
  const activityApi = useMemo(() => makeActivityApi(() => generation.current, env.project), [env]);

  /** The budgets dialog; the idle minutes come from the app's settings. */
  const openLimits = async () => {
    if (!overview) return;
    const settings = await Promise.resolve(getApi()?.get_settings?.()).catch(() => null);
    if (mounted.current) setLimits(sandboxLimitsInfo({ ...overview, budgets: budgetsInUse(overview.budgets, now ? groups : null) }, settings));
  };

  const closePane = () => {
    if (!returnTo.current && selection?.kind === "row") returnTo.current = { el: null, rowId: selection.id, scroll: 0 };
    restorePending.current = true;
    setSelection(null);
  };
  // Back in the list: same scroll, focus on what opened the pane (or its row when that is gone).
  useLayoutEffect(() => {
    if (selection || !restorePending.current) return;
    restorePending.current = false;
    const back = returnTo.current;
    const root = rootRef.current;
    if (!back || !root) return;
    if (listRef.current) listRef.current.scrollTop = back.scroll;
    const el = back.el as HTMLElement | null;
    if (el?.isConnected && root.contains(el)) return el.focus();
    const row = [...root.querySelectorAll<HTMLElement>("[data-row-id]")].find((x) => x.dataset.rowId === back.rowId);
    row?.focus();
  }, [selection]);

  /** `sandbox_action` on a row; a project row (`stack:<chat>/<project>`) is one compose job. */
  const rowAction = (r: SandboxRow, action: "start" | "stop" | "delete") => getApi()?.sandbox_action?.(r.id, action, generation.current);
  const stopRow = (r: SandboxRow) =>
    act(r.id, `Stop ${r.name}`, () =>
      r.kind === "app"
        ? getApi()?.sandbox_stop_program?.(r.conv_id ?? "", appOf(r)?.pid)
        : rowAction(r, "stop"));
  const startRow = (r: SandboxRow) =>
    act(r.id, `${r.kind === "app" ? "Run" : "Start"} ${r.name}`, () =>
      r.kind === "app"
        ? getApi()?.sandbox_relaunch?.(r.conv_id ?? "", r.name)
        : rowAction(r, "start"));
  // The row is captured when the dialog opens: a refresh while it is open never changes its target.
  const removeRow = async (r: SandboxRow) => {
    const ok = await confirmFromHost({
      title: `Remove ${r.name}?`,
      message: r.kind === "volume" ? `Deletes the data kept in ${r.name}. This can't be undone.` : `Stops and removes ${r.name}.`,
      confirmLabel: "Remove",
      danger: true,
    }).catch(() => false);
    if (ok) await act(r.id, `Remove ${r.name}`, () => rowAction(r, "delete"));
  };
  const openRow = (port: number) =>
    void getApi()?.plugin_call?.("browser", "open_page", { url: `localhost:${port}`, front: true });

  /** Clear deletes each sandbox's files, apps and containers; its named volumes are kept. */
  const clear = async (picked: SandboxGroup[]) => {
    const kept = picked.flatMap((g) => g.rows.filter((r) => r.kind === "volume").map((r) => r.name));
    const mb = picked.reduce((n, g) => n + (g.sandbox?.disk_mb ?? 0), 0);
    const convs = picked.map((g) => g.convId).filter(Boolean);
    const ok = await confirmFromHost({
      title: picked.length === 1 ? `Clear ${picked[0].title}?` : `Clear ${picked.length} sandboxes?`,
      message: [
        picked.length > 1 ? `Clears ${picked.map((g) => g.title).join(", ")}.` : "",
        `Stops what runs and deletes ${mb ? `${fmtMb(mb)} of ` : ""}files, apps and containers.`,
        kept.length ? `Keeps ${plural(kept.length, "named volume")}: ${kept.join(", ")}.` : "No named volumes to keep.",
        "Your projects don't change.",
      ].filter(Boolean).join(" "),
      confirmLabel: "Clear",
      danger: true,
    }).catch(() => false);
    if (!ok) return;
    // Together: a slow clear never holds up the rest, and one that fails never stops them.
    await act("bulk", "Clear", () => Promise.allSettled(convs.map((c) => getApi()?.sandbox_delete?.(c))));
    setTicked(new Set());
  };
  const stopGroups = (picked: SandboxGroup[]) =>
    act("bulk", "Stop", () =>
      Promise.allSettled(picked.flatMap((g) => g.rows.filter((r) => isRunning(r) && LIFECYCLE.has(r.kind))).map((r) =>
        r.kind === "app"
          ? getApi()?.sandbox_stop_program?.(r.conv_id ?? "", appOf(r)?.pid)
          : getApi()?.sandbox_action?.(r.id, "stop", generation.current))));

  const q = query.trim().toLowerCase();
  const stateOk = (r: SandboxRow) => filter === "all" || isRunning(r) === (filter === "running");
  const textHit = (r: SandboxRow) => r.name.toLowerCase().includes(q) || (r.image ?? "").toLowerCase().includes(q);
  const narrowing = !!q || filter !== "all";
  const shown = groups
    .map((g) => {
      const titleHit = !!q && g.title.toLowerCase().includes(q);
      const services = new Map<string, SandboxRow[]>();
      const visible = sortRows(listed(g), sort, (r) => useOf(r, g.services.get(r.id))).filter((r) => {
        const own = stateOk(r) && (!q || titleHit || textHit(r));
        // A stack stays when one of its services matches; it then opens to show it.
        const svc = (g.services.get(r.id) ?? []).filter((s) => !narrowing || (stateOk(s) && (!q || titleHit || textHit(s) || textHit(r))));
        services.set(r.id, svc);
        return own || (narrowing && svc.length > 0);
      });
      return { g, visible, services, keep: visible.length > 0 || (filter === "all" && !!(g.convId || g.sandbox) && (!q || titleHit)) };
    })
    .filter((x) => x.keep);
  const topRows = groups.flatMap(listed);
  const runningCount = topRows.filter(isRunning).length;
  const counts: Record<Filter, number> = { all: topRows.length, running: runningCount, stopped: topRows.length - runningCount };
  // Only what is on screen: a filter never hides a sandbox a bulk clear would take.
  const picked = shown.map((x) => x.g).filter((g) => ticked.has(g.key));

  const toggleTick = (key: string) =>
    setTicked((s) => {
      const next = new Set(s);
      if (next.has(key)) next.delete(key);
      else next.add(key);
      return next;
    });
  const toggleFolded = (id: string) =>
    setFolded((s) => {
      const next = new Set(s);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });

  const onTabKey = (e: KeyboardEvent, index: number) => {
    const next = rovingIndex(e.key, index, DETAIL_TABS.length);
    if (next === null) return;
    e.preventDefault();
    setTab(DETAIL_TABS[next].id);
    tabRefs.current[next]?.focus();
  };
  /** Up/Down/Home/End move between rows; Tab moves through a row's buttons. */
  const onListKey = (e: KeyboardEvent<HTMLDivElement>) => {
    if (e.key === "ArrowLeft" || e.key === "ArrowRight") return;
    const el = e.target as HTMLElement;
    if (!el.dataset.rowId) return;
    const all = [...e.currentTarget.querySelectorAll<HTMLElement>("[data-row-id]")];
    const next = rovingIndex(e.key, all.indexOf(el), all.length);
    if (next === null) return;
    e.preventDefault();
    all[next].focus();
  };

  const renderRow = (r: SandboxRow, services: readonly SandboxRow[], nested = false): ReactNode => {
    const app = r.kind === "app" ? appOf(r) : undefined;
    const port = isRunning(r) ? r.ports?.[0] ?? app?.ports[0] : undefined;
    const expanded = !folded.has(r.id) || (narrowing && services.length > 0);
    const selected = selection?.kind === "row" && selection.id === r.id;
    const off = busy === r.id || busy === "bulk";
    const use = isRunning(r) ? useOf(r, services) : null;
    const secondary: RowAction[] = [];
    if (port) secondary.push({ label: `Open ${r.name}`, title: `Open localhost:${port}`, icon: <Icons.Globe />, run: () => openRow(port) });
    if (HAS_LOGS.has(r.kind)) secondary.push({ label: `Logs for ${r.name}`, title: "Logs", icon: <Icons.List />, run: () => pick({ kind: "row", id: r.id }, "logs") });
    if (HAS_TERMINAL.has(r.kind)) secondary.push({ label: `Terminal for ${r.name}`, title: "Terminal", icon: <Icons.Terminal />, run: () => pick({ kind: "row", id: r.id }, "terminal") });
    if (REMOVABLE.has(r.kind) && !nested && supports("delete")) {
      secondary.push({ label: `Remove ${r.name}`, title: "Remove", icon: <Icons.Trash />, run: () => void removeRow(r), danger: true, disabled: off });
    }
    return (
      <li key={r.id} className={`sandbox-tab__row${selected ? " is-selected" : ""}${isRunning(r) ? " is-running" : ""}${nested ? " is-nested" : ""}`}
        aria-current={selected ? "true" : undefined}>
        <div className="sandbox-tab__row-line">
          {r.kind === "stack" ? (
            <button type="button" className="icon-btn sandbox-tab__disclose" aria-expanded={expanded}
              aria-label={`${expanded ? "Hide" : "Show"} services of ${r.name}`} onClick={() => toggleFolded(r.id)}>
              {expanded ? <Icons.ChevronDown /> : <Icons.ChevronRight />}
            </button>
          ) : null}
          <button type="button" className="sandbox-tab__row-main" data-row-id={r.id}
            onClick={() => pick({ kind: "row", id: r.id }, "details")}>
            {nested ? <span className="sandbox-tab__dot" title={r.state} /> : <KindIcon kind={r.kind} />}
            <span className="sandbox-tab__text">
              <span className="sandbox-tab__name">{r.name}</span>
              <span className="sandbox-tab__sub">{nested && isRunning(r) ? (port ? `:${port}` : "") : rowLine(r, app, services.length)}</span>
            </span>
            {isRunning(r) ? <RowUse row={r} use={use} services={services} /> : null}
          </button>
          {isRunning(r) && LIFECYCLE.has(r.kind) ? (
            <Suspense fallback={null}>
              {r.kind === "stack" ? (
                <button type="button" className="sandbox-tab__limits" aria-label={`Limits for ${r.name}`} disabled={!overview}
                  onClick={() => void openLimits()}>Limits</button>
              ) : (
                <RowLimitsButton row={r} setLimits={panelSetLimits} className="sandbox-tab__limits"
                  title={nested && r.project ? `${plainName(r.project, r.conv_id)} › ${r.name}` : r.name} />
              )}
            </Suspense>
          ) : null}
          <span className="sandbox-tab__actions">
            {LIFECYCLE.has(r.kind) && isRunning(r) && (r.kind === "app" || supports("stop")) ? (
              <button type="button" className="icon-btn" title="Stop" aria-label={`Stop ${r.name}`} disabled={off}
                onClick={() => void stopRow(r)}><Icons.Stop /></button>
            ) : null}
            {LIFECYCLE.has(r.kind) && !isRunning(r) && (r.kind === "app" || supports("start")) ? (
              <button type="button" className="icon-btn" title={r.kind === "app" ? "Run" : "Start"}
                aria-label={`${r.kind === "app" ? "Run" : "Start"} ${r.name}`} disabled={off}
                onClick={() => void startRow(r)}><Icons.Play /></button>
            ) : null}
            {narrow ? (
              <MoreActions name={r.name} items={secondary} />
            ) : (
              secondary.map((a) => (
                <button key={a.label} type="button" className={`icon-btn${a.danger ? " is-danger" : ""}`} title={a.title}
                  aria-label={a.label} disabled={a.disabled} onClick={a.run}>{a.icon}</button>
              ))
            )}
          </span>
        </div>
        {expanded && services.length ? (
          <ul className="sandbox-tab__rows" aria-label={`Services of ${r.name}`}>{services.map((s) => renderRow(s, [], true))}</ul>
        ) : null}
      </li>
    );
  };

  const failure = actionFailure ?? loadFailure;
  const paneName = target ? (target.kind === "row" ? target.row.name : target.group.title) : "";
  const paneRow = target?.kind === "row" ? target.row : undefined;
  const paneServices = paneRow ? groups.flatMap((g) => g.services.get(paneRow.id) ?? []) : [];
  const paneStack = paneRow?.parent_id ? allRows.find((r) => r.id === paneRow.parent_id && r.kind === "stack") : undefined;
  const paneApp = paneRow?.kind === "app" ? appOf(paneRow) : undefined;
  const panePort = paneRow && isRunning(paneRow) ? paneRow.ports?.[0] ?? paneApp?.ports[0] : undefined;
  const paneUse = paneRow ? (isRunning(paneRow) ? useOf(paneRow, paneServices) : null) : sumOf((target?.kind === "group" ? target.group.rows : []).map((r) => useOf(r, target?.kind === "group" ? target.group.services.get(r.id) : [])));
  const paneFacts = [
    panePort ? `:${panePort}` : "",
    paneServices.length ? plural(paneServices.length, "service") : "",
    target?.kind === "group" ? plural(listed(target.group).length, "app") : "",
    paneUse?.memory_mb ? fmtMb(paneUse.memory_mb) : "",
    paneUse?.memory_mb ? `${Math.round(paneUse.cpu_percent)}% CPU` : "",
  ].filter(Boolean).join(" · ");
  const paneBusy = !!paneRow && (busy === paneRow.id || busy === "bulk");
  const pane = selection && paneHome === page ? (
    <section className="sandbox-tab__pane" aria-label={target ? `Details for ${paneName}` : "Missing item"}
      onKeyDown={(e) => {
        if (e.key === "Escape") {
          e.stopPropagation();
          closePane();
        }
      }}>
      <div className="sandbox-tab__pane-head">
        {narrow ? (
          <button type="button" className="sandbox-tab__back" onClick={closePane}>
            <Icons.ChevronLeft /> Back to the list
          </button>
        ) : null}
        {target ? (<>
          <KindIcon kind={paneRow?.kind ?? "sandbox"} />
          <h3 className="sandbox-tab__pane-title">
            {paneStack ? <>{paneStack.name} <span className="sandbox-tab__crumb">›</span> </> : null}{paneName}
          </h3>
          {paneRow ? <span className={`sandbox-tab__chip${isRunning(paneRow) ? " is-running" : paneRow.state === "failed" ? " is-failed" : ""}`}>{paneRow.state}</span> : null}
          <span className="sandbox-tab__pane-facts">{paneFacts}</span>
        </>) : null}
        <span className="sandbox-tab__pane-actions">
          {panePort ? (
            <button type="button" className="sandbox-tab__btn" onClick={() => openRow(panePort)}><Icons.Globe /> Open</button>
          ) : null}
          {paneRow && LIFECYCLE.has(paneRow.kind) && isRunning(paneRow) && (paneRow.kind === "app" || supports("stop")) ? (
            <button type="button" className="sandbox-tab__btn" disabled={paneBusy} onClick={() => void stopRow(paneRow)}><Icons.Stop /> Stop</button>
          ) : null}
          {paneRow && LIFECYCLE.has(paneRow.kind) && !isRunning(paneRow) && (paneRow.kind === "app" || supports("start")) ? (
            <button type="button" className="sandbox-tab__btn" disabled={paneBusy} onClick={() => void startRow(paneRow)}>
              <Icons.Play /> {paneRow.kind === "app" ? "Run" : "Start"}
            </button>
          ) : null}
          {paneRow && REMOVABLE.has(paneRow.kind) && !paneStack && supports("delete") ? (
            <button type="button" className="sandbox-tab__btn is-danger" disabled={paneBusy} onClick={() => void removeRow(paneRow)}><Icons.Trash /> Remove</button>
          ) : null}
          {narrow ? null : (
            <button type="button" className="icon-btn" aria-label="Close details" onClick={closePane}>
              <Icons.Close />
            </button>
          )}
        </span>
      </div>
      {target ? (
          <div role="tablist" aria-label="Detail views" className="sandbox-tab__pane-tabs">
            {DETAIL_TABS.map((t, i) => (
              <button key={t.id} ref={(el) => void (tabRefs.current[i] = el)} type="button" role="tab"
                id={`sandbox-tab-${t.id}`} aria-selected={tab === t.id} aria-controls="sandbox-tab-panel"
                tabIndex={tab === t.id ? 0 : -1} className={`sandbox-tab__pane-tab${tab === t.id ? " is-active" : ""}`}
                onClick={() => setTab(t.id)} onKeyDown={(e) => onTabKey(e, i)}>
                <TabIcon id={t.id} /> {t.label}
              </button>
            ))}
          </div>
      ) : null}
      {target ? (
        <div role="tabpanel" id="sandbox-tab-panel" aria-labelledby={`sandbox-tab-${tab}`} className="sandbox-tab__pane-body">
          {env.chatId() ? (
            <OsPicker key={env.chatId()} chatId={env.chatId()}
              setUpVm={overview?.os === "windows" ? () => unwrap(panelCall("walls_enable_wsl")) : undefined} />
          ) : null}
          {detail?.(target, tab, detailSignal.signal) ?? (
            <PaneDetail key={`${selKey}:${tab}`} target={target} tab={tab} wall={overview?.wall} tick={tick}
              services={paneServices} />
          )}
        </div>
      ) : (
        <p className="sandbox-tab__pane-body sandbox-tab__muted" role="status">
          {selection.kind === "row" ? selection.id : "This sandbox"} is no longer listed. Nothing else was selected in its place.
        </p>
      )}
    </section>
  ) : null;
  // Narrow: the list and the pane take turns.
  const showList = !(narrow && pane);
  const onOverview = page === "overview";
  // Sandboxes and Images stand in the switch; every other page sits under its More.
  const pageTabs: { id: PageTabId; title: string; count?: number }[] = [
    { id: "overview", title: "Sandboxes", count: groups.filter((g) => g.convId).length },
    { id: "images", title: "Images", count: (rows ?? []).filter((r) => r.kind === "image").length },
    ...mounts.filter((m) => m.id !== "images").map((m) => ({ id: m.id, title: m.title })),
  ];
  const mount = mounts.find((m) => m.id === page);
  const underMore = pageTabs.slice(PAGES_IN_SWITCH).find((p) => p.id === page);
  const onPageKey = (e: KeyboardEvent, index: number) => {
    const next = rovingIndex(e.key, index, pageTabs.length);
    if (next === null) return;
    e.preventDefault();
    setPage(pageTabs[next].id);
    setMorePages(next >= PAGES_IN_SWITCH);
    // A page under More is drawn once its menu is open.
    requestAnimationFrame(() => pageTabRefs.current[next]?.focus());
    pageTabRefs.current[next]?.focus();
  };
  const pageTab = (p: (typeof pageTabs)[number], i: number) => (
    <button key={p.id} ref={(el) => void (pageTabRefs.current[i] = el)} type="button" role="tab"
      id={`sandbox-page-${p.id}`} aria-selected={page === p.id} aria-controls="sandbox-page-panel" aria-label={p.title}
      tabIndex={page === p.id ? 0 : -1} className={`sandbox-tab__page-tab${page === p.id ? " is-active" : ""}`}
      onClick={() => {
        setPage(p.id);
        setMorePages(false);
      }} onKeyDown={(e) => onPageKey(e, i)}>
      {p.title}{p.count ? <span className="sandbox-tab__count">{p.count}</span> : null}
    </button>
  );
  const running = topRows.filter(isRunning);
  const useNow = (r: SandboxRow) => useOf(r, groups.flatMap((g) => g.services.get(r.id) ?? []));
  const total = sumOf(running.map(useNow));
  const appsMb = sumOf(running.filter((r) => r.kind === "app").map(useNow)).memory_mb;
  const containersNow = sumOf(running.filter((r) => r.kind !== "app" && r.kind !== "cluster").map(useNow));
  const budget = overview?.budgets?.find((b) => b.kind === "containers");

  return (
    <div ref={rootRef} className={`${SANDBOX_ROOT_CLASS} sandbox-tab${narrow ? ` ${SANDBOX_ROOT_CLASS}--narrow` : ""}`}
      data-layout={layout}>
      {showList ? (
      <div className="sandbox-tab__top">
        <h2 className="sandbox-tab__title"><Icons.Grid /> Sandbox</h2>
        <div role="tablist" aria-label="Sandbox pages" className="sandbox-tab__pages">
          {pageTabs.slice(0, PAGES_IN_SWITCH).map(pageTab)}
          <span className={`sandbox-tab__more-pages${morePages ? " is-open" : ""}`} role="presentation"
            onBlur={(e) => void (!e.currentTarget.contains(e.relatedTarget) && setMorePages(false))}
            onKeyDown={(e) => void (e.key === "Escape" && setMorePages(false))}>
            <button type="button" className={`sandbox-tab__page-tab${underMore ? " is-active" : ""}`} aria-expanded={morePages}
              aria-label={underMore ? `${underMore.title}, more pages` : "More pages"} onClick={() => setMorePages((o) => !o)}>
              {underMore?.title ?? "More"} <Icons.ChevronDown />
            </button>
            <span className="sandbox-tab__more-list" role="presentation">
              {pageTabs.slice(PAGES_IN_SWITCH).map((p, i) => pageTab(p, i + PAGES_IN_SWITCH))}
            </span>
          </span>
        </div>
        {onOverview || page === "images" ? (
          <label className="sandbox-tab__field">
            <Icons.Search />
            <input className="sandbox-tab__search" type="search" placeholder="Search apps, chats or images…" value={query}
              aria-label="Search sandboxes" onChange={(e) => setQuery(e.target.value)} />
          </label>
        ) : null}
        {onOverview ? (
          <div className="sandbox-tab__filters" role="group" aria-label="Filter rows">
            <button type="button" className="sandbox-tab__filter" title="Change the order"
              onClick={() => setSort((s) => SORTS[(SORTS.indexOf(s) + 1) % SORTS.length])}>
              Sort: {sort === "cpu" ? "CPU" : sort}
            </button>
            {FILTERS.map((f) => (
              <button key={f.id} type="button" aria-pressed={filter === f.id}
                className={`sandbox-tab__filter${filter === f.id ? " is-active" : ""}`} onClick={() => setFilter(f.id)}>
                {f.label} <span className="sandbox-tab__count">{counts[f.id]}</span>
              </button>
            ))}
          </div>
        ) : null}
      </div>
      ) : null}
      {showList && onOverview && (total.memory_mb || now?.vm || now?.pc) ? (
        <p className="sandbox-tab__totals" aria-label="What sandboxes use">
          <span>Sandboxes use <b>{fmtMb(total.memory_mb)}</b> and <b>{Math.round(total.cpu_percent)}% CPU</b></span>
          {now?.vm ? <span>Linux VM <b>{fmtMb(now.vm.memory_mb)}</b>{overview?.os === "windows" ? " (shared with your own WSL)" : ""}</span> : null}
          {appsMb ? <span>apps on this PC <b>{fmtMb(appsMb)}</b></span> : null}
          {now?.pc ? <span>PC <b>{fmtMb(now.pc.free_mb)} free</b></span> : null}
        </p>
      ) : null}
      {showList && onOverview && picked.length ? (
        <div className="sandbox-tab__toolbar">
          {picked.length ? (
            <div className="sandbox-tab__selection" role="toolbar" aria-label="Selected sandboxes">
              <span>{picked.length} selected</span>
              {picked.some((g) => g.rows.some((r) => isRunning(r) && LIFECYCLE.has(r.kind))) ? (
                <button type="button" disabled={busy === "bulk"} onClick={() => void stopGroups(picked)}>
                  <Icons.Stop /> Stop
                </button>
              ) : null}
              <button type="button" className="is-danger" disabled={busy === "bulk"} onClick={() => void clear(picked)}>
                <Icons.Trash /> Clear {picked.length}
              </button>
              <button type="button" className="icon-btn" aria-label="Clear selection" onClick={() => setTicked(new Set())}>
                <Icons.Close />
              </button>
            </div>
          ) : null}
        </div>
      ) : null}

      {failure ? (
        <div className="sandbox-tab__error" role="alert">
          <Icons.AlertTriangle />
          <span>
            {failure.error}
            {failure.fix ? <span className="sandbox-tab__fix"> {failure.fix}</span> : null}
          </span>
          <button type="button" onClick={failure.retry}>Retry</button>
        </div>
      ) : null}

      <div className={`sandbox-tab__body${onOverview ? " is-overview" : ""}${pane ? " has-pane" : ""}`}>
        {showList ? (
          <div ref={listRef} role="tabpanel" id="sandbox-page-panel" aria-labelledby={`sandbox-page-${page}`} className="sandbox-tab__page">
          {mount ? (
            <PageHost mount={mount} transport={transport} overview={overview} narrow={narrow} revision={revision} query={page === "images" ? q : ""} />
          ) : (<>
          <div className="sandbox-tab__list" onKeyDown={onListKey}>
            {rows === null && !loadFailure ? <p className="sandbox-tab__muted" role="status">Loading sandboxes…</p> : null}
            {rows !== null && !groups.length ? (
              <p className="sandbox-tab__muted">No sandboxes yet. When a chat runs an app or a container, it shows up here.</p>
            ) : null}
            {groups.length && !shown.length ? <p className="sandbox-tab__muted" role="status">Nothing matches.</p> : null}
            {shown.map(({ g, visible, services }) => {
              const selected = selection?.kind === "group" && selection.key === g.key;
              const size = g.sandbox?.disk_mb;
              const inUse = sumOf(g.rows.filter(isRunning).map((r) => useOf(r, g.services.get(r.id)))).memory_mb;
              const limit = shownCount[g.key] ?? SANDBOX_ROWS_PAGE;
              const left = visible.length - limit;
              return (
                <section key={g.key} className={`sandbox-tab__group${selected ? " is-selected" : ""}`} aria-label={g.title}>
                  <header className="sandbox-tab__group-head">
                    <h3 className="sandbox-tab__group-title">
                      {g.convId ? (
                        <button type="button" className="sandbox-tab__chat-link" title="Open the chat"
                          onClick={() => requestOpenChatTab(g.convId, g.title)}>{g.title}</button>
                      ) : g.title}
                    </h3>
                    <span className="sandbox-tab__meta">
                      <WallsBadge wall={wallOf(g.sandbox) ?? overview?.wall} title={g.title} onOpen={() => pick({ kind: "group", key: g.key }, "details")} />
                      {size || inUse ? <span>{[size ? fmtMb(size) : "", inUse ? `${fmtMb(inUse)} in use` : ""].filter(Boolean).join(" · ")}</span> : null}
                      {g.shared.map((name) => <span key={name} className="sandbox-tab__tag">shared: {name}</span>)}
                    </span>
                    <span className="sandbox-tab__actions">
                      <input type="checkbox" className={`sandbox-tab__tick${ticked.size ? " is-on" : ""}`} checked={ticked.has(g.key)} title="Select"
                        aria-label={`Select ${g.title}`} onChange={() => toggleTick(g.key)} />
                      {g.convId ? (<>
                        <button type="button" className="icon-btn" title="Terminal" aria-label={`Terminal for ${g.title}`}
                          onClick={() => pick({ kind: "group", key: g.key }, "terminal")}><Icons.Terminal /></button>
                        <button type="button" className="icon-btn" title="Open folder" aria-label={`Open folder of ${g.title}`}
                          onClick={() => void act(g.key, "Open folder", () => getApi()?.sandbox_open_folder?.(g.convId))}>
                          <Icons.Folder />
                        </button>
                        <button type="button" className="icon-btn" title="Clear" aria-label={`Clear ${g.title}`}
                          disabled={busy === "bulk"} onClick={() => void clear([g])}><Icons.Trash /></button>
                      </>) : null}
                    </span>
                  </header>
                  {visible.length ? (
                    <ul className="sandbox-tab__rows" aria-label={`In ${g.title}`}>
                      {visible.slice(0, limit).map((r) => renderRow(r, services.get(r.id) ?? []))}
                    </ul>
                  ) : (
                    <p className="sandbox-tab__muted sandbox-tab__empty">Nothing running{g.sandbox?.project ? ` · ${g.sandbox.project}` : ""}</p>
                  )}
                  {left > 0 ? (
                    <button type="button" className="sandbox-tab__more-rows"
                      onClick={() => setShownCount((c) => ({ ...c, [g.key]: limit + SANDBOX_ROWS_PAGE }))}>
                      Show {Math.min(left, SANDBOX_ROWS_PAGE)} more of {left} in {g.title}
                    </button>
                  ) : null}
                </section>
              );
            })}
          </div>
          <button type="button" className="sandbox-tab__more-rows" aria-expanded={showActivity}
            onClick={() => setShowActivity((s) => !s)}>{showActivity ? "Hide activity" : "Show activity"}</button>
          {showActivity ? (
            <PageBoundary name="Activity">
              <Suspense fallback={<p className="sandbox-tab__muted" role="status">Loading activity…</p>}>
                <ActivityPane api={activityApi} />
              </Suspense>
            </PageBoundary>
          ) : null}
          </>)}
          </div>
        ) : null}
        {pane ?? (onOverview && layout === "split" && groups.length ? (
          <p className="sandbox-tab__pane is-empty">Pick an app to see its logs, terminal, use and details.</p>
        ) : null)}
      </div>
      <PageBoundary name="The engine bar">
        <Suspense fallback={null}>
          <EngineBar overview={overview ? { os: overview.os, vm: containersCounted(overview), totals: (overview as { totals?: SandboxTotals | null }).totals } : null}
            captureFocus={captureFocusReturn} checks={checkApi}
            use={budget ? { memory_mb: containersNow.memory_mb, cpu_percent: containersNow.cpu_percent, budget_mb: budget.memory_mb, cores: budget.cpus, enforced_by: budget.enforced_by } : null}
            onLimits={overview?.budgets?.length ? () => void openLimits() : undefined}
            actions={{
              start: () => unwrap(panelCall("sandbox_vm_start")).finally(() => void load()),
              stop: () => unwrap(panelCall("sandbox_vm_stop")).finally(() => void load()),
              removeVm: () => unwrap(panelCall("sandbox_vm_remove")),
              turnOnWsl: () => unwrap(panelCall("walls_enable_wsl")),
              recover: () => unwrap(panelCall("sandbox_recover", "adopt", generation.current)),
            }} />
        </Suspense>
      </PageBoundary>
      {limits ? (
        <Suspense fallback={null}>
          <LimitsPopover info={limits} setBudget={panelSetBudget} openWslSettings={() => panelCall("wsl_open_settings")} onClose={() => {
            setLimits(null);
            void load();
          }} />
        </Suspense>
      ) : null}
    </div>
  );
}

export default SandboxView;

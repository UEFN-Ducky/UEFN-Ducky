// The Sandbox tab's main screen (S8.13): a group per sandbox with what runs and what is kept in
// it, the buttons to act on each row, and a detail pane (Logs, Terminal, Details) for the
// selected row or sandbox. The pane's tabs are filled by their owners through `detail`.
// The list says one thing per line: what runs stands first with its live graph, ended commands
// are one line together, and with many sandboxes the idle and the empty ones are stacked away.
// Keyboard and small screens (S8.49): arrows move between rows, closing the pane puts focus
// back where it was opened, and under NARROW_WIDTH_PX (a narrow tab or 200% zoom) the list and
// the pane take turns, with Back, and secondary row actions move into a "More actions" menu.
// Pages (view-link): a tab strip mounts each dashboard page lazily through `definePage`, with its
// own API object built here from the panel API, and the pane shows the owners' Logs, Terminal,
// Stats and Details for the selected row.
import "../theme/styles/sandbox.css"; // first: the pages' own module styles come after it and win a tie
import {
  Fragment,
  Suspense,
  lazy,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type ComponentType,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { confirmFromHost } from "../contexts/ConfirmModalContext";
import { getApi } from "../hooks/usePanelApi";
import { Icons } from "../icons/Icons";
import { getFocusedChatForAsk } from "../ask-user/focusedChatForAsk";
import { requestOpenChatTab } from "../navigation/openChatReference";
import { sandboxLimitsInfo } from "../navigation/openSandboxTab";
import { requestOpenSandboxAppTab } from "../navigation/openSandboxAppTab";
import { stopKey, useStopping, whileStopping } from "../utils/sandboxStopping";
import { setVisibleInterval } from "../utils/visibleInterval";
import type {
  SandboxApp,
  SandboxLimits,
  SandboxOverview,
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
// ponytail: these page modules load with the view for their command ids and error class;
// every other page and pane is imported only when its tab opens.
import { useNoticesFront } from "./sandbox/ActivityPane";
import type { AllLogsPageApi } from "./sandbox/AllLogsPage";
import type { BuildsPageProps } from "./sandbox/BuildsPage";
import type { EngineHealth, SandboxTotals } from "./sandbox/EngineBar";
import { HowItWorks, useHowItWorks } from "./sandbox/HowItWorks";
import { CROWD, isRun, lastUsed, rowDetail, rowState, rowTitle, rowWhat, span, splitRuns, stackGroups } from "./sandbox/listModel";
import { Trail, sumTrails, useTrails, type TrailPoint } from "./sandbox/RowTrail";
import type { ComposeProjectProps } from "./sandbox/ComposeProject";
import { PageBoundary } from "./sandbox/detailCards";
import { IMAGE_REMOVE_COMMAND, VM_START_COMMAND, type SandboxImageRow } from "./sandbox/ImagesPage";
import type { LimitsInfo } from "./sandbox/LimitsPopover";
import type { LogsRowKind } from "./sandbox/LogsPane";
import type { ModelProject, ModelsPageApi } from "./sandbox/ModelsPage";
import { NETWORK_COMMANDS, type NetworkRow } from "./sandbox/NetworksPage";
import OsPicker, { type Later, type SandboxOsInfo } from "./sandbox/OsPicker";
import { plainName } from "./sandbox/plainName";
import { NO_PROJECT_CHAT, PROJECT_COMMANDS, type ProjectEngine, type ProjectListProps, type ProjectRow, type ProjectSetup, type ProjectState } from "./sandbox/ProjectList";
import type { QuickSearchApi } from "./sandbox/QuickSearch";
import type { RunImageProps } from "./sandbox/RunImage";
import type { SettingsShellProps } from "./sandbox/SettingsShell";
import type { ChatChoice, ImagesShellProps, RefusedImage } from "./sandbox/shellPages";
import type { StorageApi } from "./sandbox/StoragePage";
import type { TemplatesPageApi } from "./sandbox/TemplatesPage";
import type { UsagePageApi, UsageRow } from "./sandbox/UsagePage";
import type { VolumesApi } from "./sandbox/VolumesPage";
import {
  CallError,
  MAX_PAGES,
  NO_CHAT_FOR_COMPOSE,
  STACK_ID,
  allLogsApi,
  buildInsightApi,
  checkApi,
  checkDockerfile,
  containersApi,
  devicesOf,
  fetchAllRows,
  followTabJob,
  fromWire,
  isRunning,
  kubeChats,
  makeActivityApi,
  makeBuildFields,
  makeBuildsApi,
  makeClusterOptionsApi,
  makeComposeApi,
  makeEditApi,
  makeHelmApi,
  makeImageDetailApi,
  makeImagesApi,
  makeInitProjectApi,
  makeInspectApi,
  makeOsPickerApi,
  makeOwnMachineApi,
  makeRunImageApi,
  makeScanApi,
  makeSignatureApi,
  makeStorageApi,
  makeTemplatesApi,
  makeVolumesApi,
  panelCall,
  panelFetchLogs,
  panelMetrics,
  panelPods,
  panelRules,
  panelSetBudget,
  panelSetLimits,
  plainFailure,
  refused,
  resetApi,
  settingsApi,
  slowVmApi,
  stackLogs,
  startVm,
  systemApi,
  unwrap,
  watchingApi,
  type NetMemberRow,
  type Refused,
} from "./sandbox/sandboxApi";

export {
  LOGS_LIMIT,
  NO_CHAT_FOR_COMPOSE,
  NO_CHAT_FOR_CREATE,
  NO_ROW_CHAT,
  STACK_ID,
  followTabJob,
  fromWire,
  kubeChats,
  makeComposeApi,
  makeInspectApi,
  makeRecoveryApi,
  makeRunImageApi,
  panelCall,
  panelFetchLogs,
  rollUpHealth,
  toActivityJob,
  wireRow,
} from "./sandbox/sandboxApi";
export type { Health, NetMember, NetMemberRow } from "./sandbox/sandboxApi";
export { OS_HELP, VM_NOT_READY } from "./sandbox/OsPicker";
export type { Later } from "./sandbox/OsPicker";

const POLL_MS = 5000;
/** `sandbox_health` looks at the internet and the disk too: once a minute is enough. */
const HEALTH_MS = 60_000;
/** Rows drawn per sandbox before "Show more": 500 rows never render at once. */
export const SANDBOX_ROWS_PAGE = 100;
/** From this width the pane sits beside the list; below it, under it. */
export const SPLIT_WIDTH_PX = 860;
/** From this width the header has room for more than two pages. */
const WIDE_SWITCH_PX = 760;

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
/** Pages that stand in the header's switch, as many as there is room for; the rest are under its More. */
const SWITCH_PAGES: readonly SandboxPageId[] = ["overview", "images"];
const WIDE_SWITCH_PAGES: readonly SandboxPageId[] = [...SWITCH_PAGES, "stacks", "volumes", "builds"];
/** The pages under More, by what they are about, in the order the arrows walk them. */
const PAGE_GROUPS: readonly { label: string; pages: readonly SandboxPageId[] }[] = [
  { label: "Apps", pages: ["containers", "stacks", "clusters", "templates"] },
  { label: "Images and builds", pages: ["builds", "models"] },
  { label: "Data", pages: ["volumes", "storage"] },
  { label: "Network", pages: ["networks"] },
  { label: "System", pages: ["budgets", "usage", "all-logs", "tools", "settings"] },
];
/** A question before a Clear names this many sandboxes, then counts. */
const NAMED = 8;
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

const fmtMb = (mb: number) => (mb >= 1024 ? `${(mb / 1024).toFixed(1).replace(/\.0$/, "")} GB` : `${Math.round(mb)} MB`);
/** Use against a cap, each with its unit: "471 MB of 512 MB", "96 MB of 4 GB". */
const fmtOf = (mb: number, cap: number) => `${fmtMb(mb)} of ${fmtMb(cap)}`;
const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;
const selectionKey = (s: Selection) => (s ? (s.kind === "row" ? `row:${s.id}` : s.key) : "");

/** The engine bar's VM. Until the containers are first listed (`counts.service` is null) its
 *  running list is empty, not zero: the bar says it is counting instead of "0 containers". */
export function containersCounted(ov: SandboxOverview): SandboxOverview["vm"] {
  const counts = (ov as { counts?: Record<string, number | null> }).counts;
  return ov.vm && counts?.service === null ? { ...ov.vm, running: undefined } : ov.vm;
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
const rowStopKey = (r: SandboxRow): string => (r.parent_id && r.project ? r.id : stopKey(r.conv_id ?? "", r.name));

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

/** What a stack of ended commands says: how many failed, and when the last one ended. */
function endedFacts(ended: readonly SandboxRow[]): string {
  const failed = ended.filter((r) => rowState(r).tone === "bad").length;
  const last = lastUsed(ended);
  return [failed ? `${failed} failed` : "", last ? `last ${span(last, Date.now() / 1000)} ago` : ""].filter(Boolean).join(" · ");
}

/** The rows the Sandboxes list shows of a sandbox. */
const listed = (g: SandboxGroup) => g.rows.filter((r) => !OWN_PAGE.has(r.kind));

/** What a row uses: its CPU over the last ten minutes and now, then its memory against its cap with
 *  a thin bar. A stack has no cap of its own: its bar is against its services' caps together. */
function RowUse({ row, use, services, trail }: { row: SandboxRow; use: Use | null; services: readonly SandboxRow[]; trail?: readonly TrailPoint[] }) {
  if (!use) return <span className="sandbox-tab__use is-unmeasured" title="Not measured yet">—</span>;
  const own = row.limits?.memory_mb;
  const cap = own ?? services.reduce((n, s) => n + (s.limits?.memory_mb ?? 0), 0);
  const full = cap ? Math.min(1, use.memory_mb / cap) : 0;
  return (
    <span className="sandbox-tab__use">
      <Trail points={trail} of="cpu_percent" floor={25} />
      <span className="sandbox-tab__cpu" title="CPU now; the graph shows the last 10 minutes">{`${Math.round(use.cpu_percent)}% CPU`}</span>
      <span className="sandbox-tab__memory">
        <span>{own ? fmtOf(use.memory_mb, own) : fmtMb(use.memory_mb)}</span>
        <meter className={`sandbox-tab__meter${full >= 0.9 ? " is-high" : full >= 0.8 ? " is-warn" : ""}`} min={0} max={1} value={full}
          aria-label={`Memory of ${row.name}`} />
      </span>
    </span>
  );
}

const WALL_LABEL: Record<SandboxWall, string> = { native: "Walled", linux_vm: "Walled · Linux VM", none: "Not walled" };
const WALL_HINT: Record<SandboxWall, string> = {
  native: "Walled: what runs in it can't reach your files. Click for the details.",
  linux_vm: "Walled in Ducky's Linux VM: what runs in it can't reach your files. Click for the details.",
  none: "Not walled: what runs in it can reach your files. Click for the details.",
};

/** A sandbox's own walls, as its row names them (`walls_tag`). */
const wallOf = (r?: SandboxRow): SandboxWall | undefined =>
  r?.walls === "native" ? "native" : r?.walls === "vm" ? "linux_vm" : r?.walls === "off" || r?.walls === "none" ? "none" : undefined;

/** The walls; pressing it opens the sandbox's details (what its walls allow). As it should be, it
 *  is a quiet shield; only a sandbox without walls says so in words. */
function WallsBadge({ wall, title, onOpen }: { wall?: SandboxWall; title: string; onOpen: () => void }) {
  return (
    <button type="button" className={`sandbox-tab__walls is-${wall ?? "none"}`} title={wall ? WALL_HINT[wall] : "Details"} aria-label={`Details for ${title}`} onClick={onOpen}>
      <Icons.Shield /> <span className="sandbox-tab__walls-word">{wall ? WALL_LABEL[wall] ?? "Not walled" : "Details"}</span>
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

/** The Projects page's word for the machine, from the same `vm` the engine bar shows. */
export function projectEngine(ov: SandboxOverview | null): ProjectEngine | undefined {
  if (!ov) return undefined;
  switch (ov.vm?.state) {
    case undefined: return { text: "Not set up yet", tone: "off" };
    case "running": return { text: "Engine ready", tone: "ready" };
    case "starting": return { text: "Starting", tone: "waiting" };
    case "setting_up": return { text: "Setting up", tone: "waiting" };
    case "stopping": return { text: "Stopping", tone: "waiting" };
    case "stopped": return { text: "Stopped, starts by itself", tone: "off" };
    default: return { text: "Can't run", tone: "failed" };
  }
}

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
const meterName = (r: SandboxRow): string => (r as NetMemberRow).container ?? (r.kind === "stack" && r.project ? r.project : r.name);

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
  /** The chat the tab was opened for while no row of it is listed ('' when none). */
  unlistedChat?(): string;
  /** The selected row's project ('' when none): recovery compares within it. */
  project(): string;
  /** Shows a row on the Sandboxes page, whatever page is open. */
  show(rowId: string, tab: SandboxDetailTab): void;
  /** Shows a chat's sandbox there. */
  showChat(convId: string): void;
  /** Start or Stop as the row's own button does it; a failure shows in the tab's alert. */
  act(rowId: string, action: "start" | "stop"): Promise<void>;
  /** The image a project's list refused last, until the person decided about it. */
  refusedImage(): RefusedImage | null;
  notAllowed(image: string): void;
  settleRefused(): void;
}
/** What the transport needs of it. */
type TransportEnv = Pick<ShellEnv, "generation" | "overview" | "rows" | "open" | "openByName" | "goTo" | "reload" | "chatId" | "project">;

/** Every chat with a sandbox, by its title. */
const chatChoices = (rows: readonly SandboxRow[]): ChatChoice[] =>
  rows.flatMap((r) => (r.kind === "sandbox" && r.conv_id ? [{ id: r.conv_id, title: chatTitle(r) ?? "Chat sandbox" }] : []));

/** The object `make` gives for a chat and project, the same one until either changes: pages load in effects keyed on it. */
function keptFor<T>(make: (chat: string, project: string) => T): (chat: string, project?: string) => T {
  let last: { chat: string; project: string; made: T } | null = null;
  return (chat, project = "") => {
    if (!last || last.chat !== chat || last.project !== project) last = { chat, project, made: make(chat, project) };
    return last.made;
  };
}

/** The names in a detail's list; undefined when it has none. */
function namesIn(value: unknown): string[] | undefined {
  const names = Array.isArray(value) ? value.filter((v): v is string => typeof v === "string" && !!v) : [];
  return names.length ? names : undefined;
}

/** The states the Projects page has no word of its own for: shown as the engine says them. */
const BETWEEN = new Set(["paused", "restarting"]);

/** What a container's row says beyond its state, for the Projects page's filters, search and order. */
function containerFacts(r: SandboxRow): Pick<ProjectRow, "engineState" | "exitCode" | "createdAt" | "networks" | "volumes" | "error"> {
  const d = rowDetail(r);
  return {
    // Why Ducky stopped it: over its own or its project's memory.
    error: typeof d.stopped_why === "string" && d.stopped_why && !isRunning(r) ? d.stopped_why : undefined,
    engineState: BETWEEN.has(r.state) ? r.state : undefined,
    exitCode: typeof d.exit_code === "number" && !isRunning(r) && !BETWEEN.has(r.state) ? d.exit_code : undefined,
    createdAt: typeof d.created === "number" && d.created > 0 ? d.created * 1000 : undefined,
    networks: namesIn(d.networks),
    volumes: namesIn(d.volumes),
  };
}

/** A project's facts from its containers': its own row is a copy of one of them. It is paused or
 *  restarting only when all of them are; each keeps its own exit code. */
function stackFacts(services: readonly SandboxRow[]): ReturnType<typeof containerFacts> {
  const all = services.map(containerFacts);
  const states = new Set(all.map((f) => f.engineState));
  const made = all.flatMap((f) => f.createdAt ?? []);
  const every = (key: "networks" | "volumes") => namesIn([...new Set(all.flatMap((f) => f[key] ?? []))]);
  return {
    error: all.find((f) => f.error)?.error,
    engineState: states.size === 1 ? [...states][0] : undefined,
    createdAt: made.length ? Math.min(...made) : undefined,
    networks: every("networks"),
    volumes: every("volumes"),
  };
}

/** An image's layers, when the listing knows them all. */
function layersIn(value: unknown): SandboxImageRow["layers"] {
  if (!Array.isArray(value) || !value.length) return undefined;
  const layers = value.filter((l): l is { digest: string; size_mb: number } => typeof l?.digest === "string" && typeof l?.size_mb === "number");
  return layers.length === value.length ? layers : undefined;
}

const projectState = (r: SandboxRow): ProjectState =>
  r.state === "running" || r.state === "starting" || r.state === "failed" ? r.state : "stopped";

/** Podman lists an image once per name, each time with all of them: one row per image. */
const imagesOnce = (all: readonly SandboxRow[]): SandboxRow[] => [...new Map(all.filter((r) => r.kind === "image").map((r) => [r.id, r])).values()];
/** Names nobody gave an image: the tag of Ducky's build record, and a pull's digest. */
const OWN_TAG = /(^|\/)ducky-image-|@sha256:/;

/** The saved rows in each page's own row shape. */
export function rowsForPage(page: SandboxPageId, all: readonly SandboxRow[]): SandboxContractRow[] {
  const byId = new Map(all.map((r) => [r.id, r]));
  // A chat is shown by its name, never its id.
  const chats = new Map(all.flatMap((r) => (r.conv_id && chatTitle(r) ? [[r.conv_id, chatTitle(r)!] as const] : [])));
  switch (page) {
    case "images":
      // `sandbox_rows` sends an image's size and build time in its `detail` (podman's own answer), never a meter.
      return imagesOnce(all).map((r): SandboxImageRow => {
        const d = rowDetail(r);
        const names = namesIn(d.names);
        const name = OWN_TAG.test(r.name) ? names?.find((n) => !OWN_TAG.test(n)) ?? r.name : r.name;
        return {
          names, platform: typeof d.platform === "string" && d.platform ? d.platform : undefined, layers: layersIn(d.layers),
          id: r.id, name, size_mb: typeof d.size_mb === "number" && d.size_mb > 0 ? d.size_mb : null,
          created: typeof d.created === "number" && d.created > 0 ? d.created : 0, conv_id: r.conv_id, stale: r.stale, updated: r.updated,
          chat_title: chats.get(r.conv_id ?? ""),
          in_use_by: all.filter((c) => c.kind === "container" && !!c.image && (c.image === r.name || !!names?.includes(c.image))).map((c) => (c.project ? `${plainName(c.project, c.conv_id)} › ${c.name}` : c.name)),
        };
      });
    case "stacks":
      return all
        // A command run once in an image is no project: it stands under its chat, and can't be started.
        .filter((r) => r.kind === "stack" || (r.kind === "container" && !isRun(r) && (!r.parent_id || byId.get(r.parent_id)?.kind === "sandbox")))
        .map((r): ProjectRow => ({
          ...(r.kind === "stack" ? stackFacts(all.filter((s) => s.parent_id === r.id)) : containerFacts(r)),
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
            ...containerFacts(s), id: s.id, name: s.name, state: projectState(s), health: (s as NetMemberRow).health, image: s.image, endpoints: s.ports?.map((p) => `localhost:${p}`),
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
          sandboxes: [...new Set(members.map((m) => m.conv_id).filter(Boolean))].map((id) => chats.get(id) ?? "Chat sandbox"),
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

export function panelTransport(env: TransportEnv): SandboxTransport {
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
      (raw: unknown) => {
        if (ac.signal.aborted) return;
        const e = plainFailure(raw) as CallError;
        setLoad(/answer|offline|disconnected/i.test(e.message) ? "offline" : "error");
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
const SlowVmNotice = lazy(() => import("./sandbox/SlowVmNotice"));
const QuickSearch = lazy(() => import("./sandbox/QuickSearch"));
const InitProject = lazy(() => import("./sandbox/InitProject"));
const EditContainer = lazy(() => import("./sandbox/EditContainer"));
const CardDialog = lazy(() => import("./sandbox/CardDialog").then((m) => ({ default: m.CardDialog })));
const AskText = lazy(() => import("./sandbox/CardDialog").then((m) => ({ default: m.AskText })));
const ActivityPane = lazy(() => import("./sandbox/ActivityPane"));
const LimitsPopover = lazy(() => import("./sandbox/LimitsPopover").then((m) => ({ default: m.LimitsPopover })));
const RowLimitsButton = lazy(() => import("./sandbox/LimitsPopover").then((m) => ({ default: m.RowLimitsButton })));

// Ducky's own containers are `service` rows: without it the menu offered Logs the pane refused.
const LOG_KINDS = new Set<SandboxRowKind>(["app", "container", "service", "stack"]);

// ── Not in this version: what this Ducky's backend says it leaves out, each with its one sentence ──

/** The rows the chat sandbox's own walls hold; a container and a cluster stand behind their own. */
const HAS_CHAT_WALLS = new Set<SandboxRowKind>(["sandbox", "app", "terminal"]);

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
    if (!later) return <p className="sandbox-tab__muted" role="status">Loading…</p>;
    const said = keys.map((k) => later[k]).filter((s): s is string => !!s);
    return said.length ? <LaterNotice said={said} /> : <Page {...props} />;
  };
}

/** Every dashboard page but the Sandboxes list, in tab order, each with its own API props. */
function buildPageMounts(env: ShellEnv): SandboxPageMount[] {
  const runImageApi = makeRunImageApi(env); // one object for the tab's life: RunImage keys effects on it
  // The chat Compose previews for: the selected project row's owner, else the tab's chat.
  let composeChat = "";
  const composeApi = makeComposeApi(() => composeChat); // one object: ComposeProject keys effects on it
  const volumesApi = makeVolumesApi(env.chatId);
  const storageApi = makeStorageApi(env.chatId);
  const buildFields = makeBuildFields(env.chatId);
  const buildsApi = makeBuildsApi(env.chatId);
  /** What another page asked for: the image Run image starts with, the build to do again. */
  let imageToRun = "";
  let buildAgain: string | null = null;
  const imagesApi = makeImagesApi((update) => {
    buildAgain = update.job;
    env.goTo("builds");
  });
  const templatesFor = keptFor(makeTemplatesApi);
  const starterFor = keptFor(makeInitProjectApi);
  // An image without a name is asked for by its id.
  const imageRef = (image: SandboxImageRow) => (image.name && !image.name.includes("<none>") ? image.name : image.id);
  const imageParts: Pick<ImagesShellProps, "api" | "detail" | "scan" | "signature" | "run" | "openRow"> = {
    api: imagesApi,
    detail: (image) => makeImageDetailApi(imageRef(image)),
    scan: (image) => makeScanApi(imageRef(image)),
    signature: (image) => makeSignatureApi(imageRef(image), image.conv_id || env.chatId()),
    run: (name) => {
      imageToRun = name;
      env.goTo("containers");
    },
    openRow: (rowId) => env.show(rowId, "details"),
  };
  /** The listed row a usage line is about: both go by the meter's name. */
  const rowOfUse = (u: UsageRow) => {
    const name = u.name.startsWith(`${u.sandbox}/`) ? u.name.slice(u.sandbox.length + 1) : u.name;
    return env.rows().find((r) => r.kind !== "sandbox" && (r.conv_id ?? "") === u.sandbox && meterName(r) === name);
  };
  const usageApi: UsagePageApi = {
    async usage(range) {
      const r: Awaited<ReturnType<UsagePageApi["usage"]>> = await watchingApi.usage(range);
      if (!r.ok) return r;
      // Each by the name the list gives it; a container that ended since has nothing to stop.
      const listedAs = (u: UsageRow): UsageRow => {
        const row = rowOfUse(u);
        if (!row) return u;
        const stack = row.kind !== "stack" && row.project ? `${plainName(row.project, row.conv_id)} › ` : "";
        return { ...u, title: `${stack}${row.name}`, ended: !isRunning(row) && !BETWEEN.has(row.state) };
      };
      return { ...r, rows: r.rows.map(listedAs) };
    },
    async stop(u) {
      const row = rowOfUse(u);
      if (!row) return { ok: false, error: `${u.name} is no longer listed.` };
      await env.act(row.id, "stop");
      return { ok: true };
    },
    open: (u) => {
      const row = rowOfUse(u);
      if (row) env.show(row.id, "stats");
    },
  };
  function StacksPageWith(ProjectList: ComponentType<ProjectListProps>, ComposeProject: ComponentType<ComposeProjectProps>) {
    return function StacksPage(ctx: SandboxPageProps) {
      const [starter, setStarter] = useState(false);
      const projectId = [...ctx.rowState.selected][0];
      const projectChat = projectId ? env.rows().find((r) => r.id === projectId)?.conv_id : undefined;
      composeChat = projectChat || env.chatId();
      const later = useLater();
      return (
        <>
          <ProjectList {...ctx} setup={projectSetup(env.overview())} engine={projectEngine(env.overview())} devices={devicesOf} />
          {!later ? null : later.stacks ? (
            <LaterNotice said={[later.stacks]} />
          ) : composeChat ? (
            <ComposeProject key={composeChat} api={composeApi} availableFiles={[]} availableProfiles={[]} onOpenSource={() => undefined}
              onOpenView={(view, service) => env.openByName(service, view === "limits" ? "details" : view)} />
          ) : (
            <p className="sandbox-tab__muted" role="status">{NO_CHAT_FOR_COMPOSE}</p>
          )}
          {later && !later.stacks && composeChat ? (<>
            <button type="button" className="sandbox-tab__more-rows" aria-expanded={starter} onClick={() => setStarter((s) => !s)}>
              {starter ? "Hide starter files" : "Add container files to a project that has none…"}
            </button>
            {starter ? (
              <PageBoundary name="Starter files">
                <Suspense fallback={null}><InitProject key={composeChat} api={starterFor(composeChat)} /></Suspense>
              </PageBoundary>
            ) : null}
          </>) : null}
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
          initialRef: imageToRun || undefined, generation: env.generation(), onFocusRow: (id) => env.open(id, "details"), onStale: env.reload,
        };
      },
    }),
    definePage<ImagesShellProps>({
      id: "images",
      title: "Images",
      load: () => import("./sandbox/shellPages").then((m) => ({ default: m.ImagesShell })),
      props: (ctx) => ({
        ...ctx, ...imageParts,
        allowed: { chats: chatChoices(env.rows()), chatId: env.chatId(), asked: env.refusedImage(), onAsked: env.settleRefused },
      }),
    }),
    definePage<SandboxPageProps>({
      id: "stacks",
      title: "Projects",
      load: async () => {
        const [list, compose] = await Promise.all([import("./sandbox/ProjectList"), import("./sandbox/ComposeProject")]);
        return { default: StacksPageWith(list.default, compose.default) };
      },
      props: (ctx) => ctx,
    }),
    definePage<SandboxPageProps>({
      id: "networks",
      title: "Networks",
      load: () => import("./sandbox/shellPages").then((m) => ({ default: m.NetworksShell })),
      props: (ctx) => ctx,
    }),
    definePage<SandboxPageProps & { chatId?: string; chatIds?: readonly string[]; chatTitles?: Readonly<Record<string, string>>; openChatId?: string; helmApi?: typeof makeHelmApi; optionsApi?: typeof makeClusterOptionsApi }>({
      id: "clusters",
      title: "Clusters",
      load: async () => ({ default: laterOr(["cluster", "kube"], (await import("./sandbox/KubernetesPane")).default) }),
      props: (ctx) => {
        const chats = kubeChats(env.rows());
        const openChatId = getFocusedChatForAsk();
        const chatTitles = Object.fromEntries(env.rows().flatMap((r) => (r.conv_id && chatTitle(r) ? [[r.conv_id, chatTitle(r)!]] : [])));
        return { ...ctx, chatId: env.chatId() || env.unlistedChat?.() || "", chatIds: chats.length ? chats : [openChatId], chatTitles, openChatId, helmApi: makeHelmApi, optionsApi: makeClusterOptionsApi };
      },
    }),
    definePage<SandboxPageProps>({ id: "budgets", title: "Use and limits", load: async () => ({ default: BudgetsPage }), props: (ctx) => ctx }),
    definePage<BuildsPageProps>({
      id: "builds",
      title: "Builds",
      load: () => import("./sandbox/BuildsPage"),
      props: (ctx) => ({
        api: buildsApi, fields: buildFields, check: checkDockerfile, insight: buildInsightApi, narrow: ctx.narrow,
        retryJob: buildAgain, onRetryTaken: () => void (buildAgain = null),
        onOpenImage: () => env.goTo("images"), onConnect: () => env.goTo("containers"),
      }),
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
      load: () => import("./sandbox/shellPages").then((m) => ({ default: m.StorageShell })),
      props: () => ({ api: storageApi }),
    }),
    definePage<{ api: ModelsPageApi; projects: readonly ModelProject[] }>({
      id: "models",
      title: "Models",
      load: () => import("./sandbox/ModelsPage"),
      props: () => ({
        api: systemApi,
        projects: env.rows().flatMap((r) => (r.kind === "stack" && r.conv_id && r.project ? [{ chat_id: r.conv_id, project: r.project, title: chatTitle(r) }] : [])),
      }),
    }),
    definePage<SettingsShellProps>({
      id: "settings",
      title: "Settings",
      load: () => import("./sandbox/SettingsShell"),
      props: (ctx) => ({ os: env.overview()?.os, goTo: env.goTo, onReset: env.reload, narrow: ctx.narrow }),
    }),
    definePage<{ api: TemplatesPageApi; hasChat: boolean; hasProject: boolean }>({
      id: "templates",
      title: "Templates",
      load: () => import("./sandbox/TemplatesPage"),
      props: () => {
        const chat = env.chatId();
        // The project of the chat's sandbox, not of a Compose row picked in it.
        const project = env.rows().find((r) => r.kind === "sandbox" && r.conv_id === chat)?.project ?? "";
        return { api: templatesFor(chat, project), hasChat: !!chat, hasProject: !!project };
      },
    }),
    definePage<{ api: UsagePageApi }>({
      id: "usage",
      title: "Usage",
      load: () => import("./sandbox/shellPages").then((m) => ({ default: m.UsageShell })),
      props: () => ({ api: usageApi }),
    }),
    definePage<{ api: AllLogsPageApi }>({ id: "all-logs", title: "All logs", load: () => import("./sandbox/AllLogsPage"), props: () => ({ api: allLogsApi }) }),
    definePage<{ chatId: string }>({
      id: "tools",
      title: "Developer tools",
      load: () => import("./sandbox/shellPages").then((m) => ({ default: m.ToolsPage })),
      props: () => ({ chatId: env.chatId() }),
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
    const stack = row.kind === "stack" ? stackLogs(services) : undefined;
    body = LOG_KINDS.has(row.kind) ? (
      <LogsPane rowId={row.id} kind={row.kind as LogsRowKind} running={isRunning(row)} services={stack?.names}
        fetchLogs={stack?.fetchLogs ?? panelFetchLogs} saveLog={stack?.saveLog} />
    ) : <p className="sandbox-tab__muted">A {row.kind} has no logs.</p>;
  } else if (tab === "terminal") {
    body = <TerminalTab row={row} visible wall={wall} />;
  } else if (tab === "stats") {
    body = <StatsPage row={row} services={services} metrics={panelMetrics} pods={panelPods} tick={tick} />;
  } else {
    body = <DetailsPane row={row} fetchRules={HAS_CHAT_WALLS.has(row.kind) ? panelRules : undefined} inspect={row.kind === "container" ? inspect : undefined} />;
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

/** A container's settings, with one set of calls while the dialog is open. */
function EditRow({ rowId, onApplied, onClose }: { rowId: string; onApplied: () => void; onClose: () => void }) {
  const api = useMemo(() => makeEditApi(rowId), [rowId]);
  return <EditContainer api={api} onApplied={onApplied} onClose={onClose} />;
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
  /** Stacks the person folded (a stack of one: opened); a stack shows its services until then. */
  const [folded, setFolded] = useState<ReadonlySet<string>>(new Set());
  /** Sandboxes the person opened or closed; the others stand as the list decides. */
  const [groupOpen, setGroupOpen] = useState<Readonly<Record<string, boolean>>>({});
  /** Whether the empty sandboxes are shown, and whose ended commands are. */
  const [emptyOpen, setEmptyOpen] = useState(false);
  const [runsOpen, setRunsOpen] = useState<ReadonlySet<string>>(new Set());
  const [how, setHow] = useHowItWorks();
  const [sort, setSort] = useState<Sort>("name");
  /** What runs uses now (`sandbox_metrics`), asked with each poll. */
  const [now, setNow] = useState<MetricsNow | null>(null);
  /** The VM as `sandbox_health` sees it: the overview reads a silent machine as running or asleep. */
  const [vmHealth, setVmHealth] = useState<EngineHealth | null>(null);
  const [morePages, setMorePages] = useState(false);
  const [limits, setLimits] = useState<LimitsInfo | null>(null);
  /** An image Run image was refused for, by the project's list: offered to be allowed. */
  const [refusedImage, setRefusedImage] = useState<RefusedImage | null>(null);
  /** The dialog a row's menu opened. The row is the one it was opened for, whatever the list does. */
  const [rowDialog, setRowDialog] = useState<{ what: "rename" | "save-image" | "edit"; row: SandboxRow } | null>(null);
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
  const moreRef = useRef<HTMLButtonElement>(null);
  const moreListRef = useRef<HTMLSpanElement>(null);
  // Opened with the button: the keys go to its pages at once, and the arrows walk them from there.
  useEffect(() => {
    if (!morePages || document.activeElement !== moreRef.current) return;
    const tabs = moreListRef.current?.querySelectorAll<HTMLElement>("[role=tab]");
    ([...(tabs ?? [])].find((t) => t.getAttribute("aria-selected") === "true") ?? tabs?.[0])?.focus();
  }, [morePages]);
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
      const why = plainFailure(e) as CallError;
      const error = why.message || "Couldn't list sandboxes.";
      const fix = why.fix;
      // The same failure on every poll keeps its alert: a screen reader hears it once.
      setLoadFailure((prev) => (prev && prev.error === error && prev.fix === fix ? prev : { error, fix, retry: () => void load() }));
    }
  }, []);

  useEffect(() => {
    void load();
    return setVisibleInterval(() => void load(), POLL_MS);
  }, [load]);

  const hasVm = !!overview?.vm;
  const askHealth = useCallback(
    () => systemApi.health<{ ok: boolean; vm?: EngineHealth }>().then((r) => void (mounted.current && setVmHealth(r?.ok ? r.vm ?? null : null)), () => undefined),
    [],
  );
  useEffect(() => {
    if (!hasVm) return setVmHealth(null);
    void askHealth();
    return setVisibleInterval(() => void askHealth(), HEALTH_MS);
  }, [hasVm, askHealth]);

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
      await load();
    },
    [load],
  );

  const groups = useMemo(() => groupSandboxRows(withMeters(rows ?? [], now)), [rows, now]);
  const allRows = useMemo(() => groups.flatMap((g) => [...g.rows, ...[...g.services.values()].flat()]), [groups]);
  const trails = useTrails(allRows, now ? Math.floor((now.at_ms ?? 0) / 1000) || undefined : undefined, panelMetrics);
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
  const live = useRef({ rows, overview, pick, load, target: null as SandboxTarget | null, selection, refusedImage });
  live.current = { rows, overview, pick, load, target, selection, refusedImage };
  /** Rows the person removes: the pane closes with them, and nobody is told that they are gone. */
  const leaving = useRef(new Set<string>());
  useEffect(() => {
    if (rows && selection?.kind === "row" && !target && leaving.current.has(selection.id)) setSelection(null);
  }, [rows, selection, target]);
  /** The row buttons' own Start and Stop, for the pages that offer them too. */
  const rowActs = useRef<Partial<Record<"start" | "stop", (r: SandboxRow) => Promise<void>>>>({});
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
    unlistedChat: () => {
      const s = live.current.selection;
      return (s?.kind === "row" && /^missing:(?!project:)([^/]+)\//.exec(s.id)?.[1]) || "";
    },
    project: () => {
      const t = live.current.target;
      return (t?.kind === "row" ? t.row.project : t?.group.sandbox?.project) ?? "";
    },
    show: (rowId, t) => {
      returnTo.current = null; // Back goes to its row
      setPage("overview");
      setPaneHome("overview");
      setSelection({ kind: "row", id: rowId });
      setTab(t);
    },
    showChat: (convId) => {
      returnTo.current = null;
      setPage("overview");
      setPaneHome("overview");
      setSelection({ kind: "group", key: `g:${convId}` });
      setTab("details");
    },
    act: async (rowId, action) => {
      const row = (live.current.rows ?? []).find((r) => r.id === rowId);
      if (row) await rowActs.current[action]?.(row);
    },
    refusedImage: () => live.current.refusedImage,
    notAllowed: (image) => {
      const t = live.current.target;
      setRefusedImage({ image, chat: (t?.kind === "row" ? t.row.conv_id : t?.group.convId) ?? "" });
    },
    settleRefused: () => setRefusedImage(null),
  }), []);
  const mounts = useMemo(() => buildPageMounts(env), [env]);
  const transport = useMemo(() => panelTransport(env), [env]);
  const activityApi = useMemo(() => makeActivityApi(() => generation.current, env.project), [env]);
  useNoticesFront(activityApi.notices);
  const quickApi = useMemo<QuickSearchApi>(() => ({
    items: async () => (await import("./sandbox/QuickSearch")).itemsFromRows(env.rows(), chatTitle),
    open: (item) => {
      if (item.kind === "chat") return env.showChat(item.id.replace(/^chat:/, ""));
      const row = env.rows().find((r) => r.id === item.id);
      if (row && !OWN_PAGE.has(row.kind)) env.show(row.id, "details");
      else env.goTo(item.page);
    },
    run: (item, action) => (action === "start" || action === "stop" ? env.act(item.id, action) : env.show(item.id, action as SandboxDetailTab)),
  }), [env]);

  /** The budgets dialog; the idle minutes come from the app's settings. */
  const openLimits = async () => {
    if (!overview) return;
    const [settings, saved] = await Promise.all([
      Promise.resolve(getApi()?.get_settings?.()).catch(() => null),
      settingsApi.settings_get().catch(() => null),
    ]);
    if (!mounted.current) return;
    setLimits({
      ...sandboxLimitsInfo({ ...overview, budgets: budgetsInUse(overview.budgets, now ? groups : null) }, settings),
      // Not read: the dialog leaves the projects' part out and their saved budgets alone.
      ...(saved?.ok ? { projects: { budgets: saved.settings.sandbox_project_budgets, used_mb: saved.projects_use } } : {}),
    });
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

  const stoppingNow = useStopping();
  const isStopping = (r: SandboxRow) => isRunning(r) && stoppingNow.has(rowStopKey(r));
  /** `sandbox_action` on a row; a project row (`stack:<chat>/<project>`) is one compose job. */
  const rowAction = (r: SandboxRow, action: "start" | "stop" | "delete") => getApi()?.sandbox_action?.(r.id, action, generation.current);
  /** A command run once in an image is never started again: the backend refuses it. */
  const startable = (r: SandboxRow) => LIFECYCLE.has(r.kind) && !isRunning(r) && !isRun(r) && (r.kind === "app" || supports("start"));
  const stopRow = (r: SandboxRow) =>
    whileStopping([rowStopKey(r)], () => act(r.id, `Stop ${r.name}`, () =>
      r.kind === "app"
        ? getApi()?.sandbox_stop_program?.(r.conv_id ?? "", appOf(r)?.pid)
        : rowAction(r, "stop")));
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
    if (!ok) return;
    leaving.current.add(r.id);
    await act(r.id, `Remove ${r.name}`, () => rowAction(r, "delete"));
  };
  rowActs.current = { start: startRow, stop: stopRow };
  const killRow = async (r: SandboxRow) => {
    const ok = await confirmFromHost({
      title: `Kill ${r.name}?`,
      message: `Ends ${r.name} at once, without letting it save or close anything. Stop asks it to end first.`,
      confirmLabel: "Kill",
      danger: true,
    }).catch(() => false);
    if (ok) await act(r.id, `Kill ${r.name}`, () => containersApi.state(r.id, "kill"));
  };
  /** The rare actions of a container, always under its More. A stack's service is made by its Compose
   *  file, which would undo a new name or other settings. */
  const rareActions = (r: SandboxRow, off: boolean): RowAction[] => {
    if (r.kind !== "container") return [];
    const paused = (r.state as string) === "paused";
    const lone = !r.project && !isRun(r);
    const change = (what: "rename" | "save-image" | "edit") => () => setRowDialog({ what, row: r });
    const all: (RowAction | false)[] = [
      isRunning(r) && { label: `Pause ${r.name}`, title: "Pause", icon: <Icons.Pause />, disabled: off, run: () => void act(r.id, `Pause ${r.name}`, () => containersApi.state(r.id, "pause")) },
      paused && { label: `Resume ${r.name}`, title: "Resume", icon: <Icons.Play />, disabled: off, run: () => void act(r.id, `Resume ${r.name}`, () => containersApi.state(r.id, "resume")) },
      lone && { label: `Edit settings of ${r.name}…`, title: "Edit settings", icon: <Icons.Pencil />, disabled: off, run: change("edit") },
      lone && { label: `Rename ${r.name}…`, title: "Rename", icon: <Icons.Pencil />, disabled: off, run: change("rename") },
      { label: `Save ${r.name} as an image…`, title: "Save as an image", icon: <Icons.Save />, disabled: off, run: change("save-image") },
      (isRunning(r) || paused) && { label: `Kill ${r.name}`, title: "Kill", icon: <Icons.Close />, disabled: off, danger: true, run: () => void killRow(r) },
    ];
    return all.filter((a): a is RowAction => !!a);
  };
  /** Runs a menu dialog's change: null when it is done (the list is asked again), else why not. */
  const settle = async (call: Promise<unknown>): Promise<string | null> => {
    const r = await call;
    if (refused(r)) return [r.error ?? "It was refused.", r.fix].filter(Boolean).join(" ");
    void load();
    return null;
  };
  /** Ended commands go together; what they printed goes with them. */
  const removeRuns = async (ended: readonly SandboxRow[]) => {
    const ok = await confirmFromHost({
      title: `Remove ${plural(ended.length, "finished command")}?`,
      message: "Removes them with what they printed. The sandbox and its files stay.",
      confirmLabel: "Remove",
      danger: true,
    }).catch(() => false);
    if (!ok) return;
    for (const r of ended) leaving.current.add(r.id);
    await act("bulk", "Remove", () => Promise.allSettled(ended.map((r) => Promise.resolve(rowAction(r, "delete")))));
  };
  /** In a tab of its own; one service of a stack, and a window that can't, get the Browser tab. */
  const openRow = (r: SandboxRow, port: number) => {
    const own = !r.parent_id && !!r.conv_id && ["app", "container", "stack"].includes(r.kind);
    if (own && requestOpenSandboxAppTab({ conv_id: r.conv_id!, kind: r.kind, name: r.name }, plainName(r.name, r.conv_id))) return;
    void getApi()?.plugin_call?.("browser", "open_page", { url: `localhost:${port}`, front: true });
  };

  /** Clear deletes each sandbox's files, apps and containers; its named volumes are kept. */
  const clear = async (picked: SandboxGroup[]) => {
    const kept = picked.flatMap((g) => g.rows.filter((r) => r.kind === "volume").map((r) => r.name));
    const mb = picked.reduce((n, g) => n + (g.sandbox?.disk_mb ?? 0), 0);
    const ok = await confirmFromHost({
      title: picked.length === 1 ? `Clear ${picked[0].title}?` : `Clear ${picked.length} sandboxes?`,
      message: [
        picked.length > 1 ? `Clears ${picked.slice(0, NAMED).map((g) => g.title).join(", ")}${picked.length > NAMED ? ` and ${picked.length - NAMED} more` : ""}.` : "",
        `Stops what runs and deletes ${mb ? `${fmtMb(mb)} of ` : ""}files, apps and containers.`,
        kept.length ? `Keeps ${plural(kept.length, "named volume")}: ${kept.join(", ")}.` : "No named volumes to keep.",
        "Your projects don't change.",
      ].filter(Boolean).join(" "),
      confirmLabel: "Clear",
      danger: true,
    }).catch(() => false);
    if (!ok) return;
    // What is still to clear: Retry asks again only for the ones that failed.
    let left = picked.filter((g) => g.convId);
    // Together: a slow clear never holds up the rest, and one that fails never stops them.
    await act("bulk", "Clear", async () => {
      const asked = left;
      const answers = await Promise.all(asked.map(async (g): Promise<{ ok?: boolean; gone?: string[]; error?: string } | undefined> => {
        try {
          return (await getApi()?.sandbox_delete?.(g.convId)) as { ok?: boolean; gone?: string[]; error?: string } | undefined;
        } catch (e) {
          return { ok: false, error: (e as Error).message };
        }
      }));
      left = asked.filter((_, i) => refused(answers[i]));
      // The cleared rows go now, not with the next poll (up to 5 s); the list asked right after settles the rest.
      const gone = answers.flatMap((a) => (a?.ok ? a.gone ?? [] : []));
      if (mounted.current) {
        if (gone.length) setRows((rs) => rs && withoutRows(rs, gone));
        setTicked(new Set(left.map((g) => g.key)));
      }
      // Several asked: say which one failed.
      const named = answers.map((a, i) => (refused(a) && asked.length > 1 ? { ...a, error: `${asked[i].title}: ${a.error ?? "no reason given"}` } : a));
      return Promise.allSettled(named);
    });
  };
  const stopGroups = (picked: SandboxGroup[]) => {
    const running = picked.flatMap((g) => g.rows.filter((r) => isRunning(r) && LIFECYCLE.has(r.kind) && !isStopping(r)));
    return whileStopping(running.map(rowStopKey), () => act("bulk", "Stop", () =>
      Promise.allSettled(running.map((r) =>
        r.kind === "app"
          ? getApi()?.sandbox_stop_program?.(r.conv_id ?? "", appOf(r)?.pid)
          : getApi()?.sandbox_action?.(r.id, "stop", generation.current)))));
  };

  const q = query.trim().toLowerCase();
  const stateOk = (r: SandboxRow) => filter === "all" || isRunning(r) === (filter === "running");
  const textHit = (r: SandboxRow) => [r.name, rowTitle(r), r.image ?? "", ...(r.ports ?? []).map((p) => `:${p}`)].some((t) => t.toLowerCase().includes(q));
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
  const crowded = groups.length > CROWD;
  const allOf = (g: SandboxGroup) => [...listed(g), ...[...g.services.values()].flat()];
  const stacked = stackGroups(shown, ({ g }) => {
    const use = sort === "name" ? null : sumOf(g.rows.filter(isRunning).map((r) => useOf(r, g.services.get(r.id))));
    return {
      running: allOf(g).some(isRunning), empty: !listed(g).length, last: lastUsed(allOf(g)),
      weight: !use ? 0 : sort === "memory" ? use.memory_mb : use.cpu_percent,
    };
  });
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

  /** A row's graph; a stack's is its services' together. */
  const trailOf = (r: SandboxRow, services: readonly SandboxRow[]) => (r.kind === "stack" ? sumTrails(services.map((s) => trails.get(s.id))) : trails.get(r.id));
  /** Which page of the pane a click on a row opens: the one being read, else what the row is opened for. */
  const tabFor = (r: SandboxRow): SandboxDetailTab => {
    if (selection?.kind === "row" && (tab === "logs" || tab === "stats") && LOG_KINDS.has(r.kind)) return tab;
    return LOG_KINDS.has(r.kind) && (isRun(r) || rowState(r).tone === "bad") ? "logs" : "details";
  };

  const renderRow = (r: SandboxRow, services: readonly SandboxRow[], nested = false): ReactNode => {
    const app = r.kind === "app" ? appOf(r) : undefined;
    const port = isRunning(r) ? r.ports?.[0] ?? app?.ports[0] : undefined;
    const selected = selection?.kind === "row" && selection.id === r.id;
    // A stack of one says it all in its own line: its service is folded away at first.
    const twin = services.length === 1 && isRunning(services[0]) === isRunning(r);
    const holds = twin && selection?.kind === "row" && selection.id === services[0].id;
    const expanded = folded.has(r.id) === twin || holds || (narrowing && services.length > 0);
    const stopping = isStopping(r);
    const off = busy === r.id || busy === "bulk" || stopping;
    const use = isRunning(r) ? useOf(r, services) : null;
    const state = rowState(r, stopping);
    const title = rowTitle(r);
    // Open, a stack's services stand under it: their names once are enough.
    const what = r.kind === "stack" && expanded && services.length ? plural(services.length, "service") : rowWhat(r, services);
    const secondary: RowAction[] = [];
    // Wide, the port itself is the button.
    if (port && narrow) secondary.push({ label: `Open ${r.name}`, title: `Open localhost:${port}`, icon: <Icons.Globe />, run: () => openRow(r, port) });
    if (HAS_LOGS.has(r.kind)) secondary.push({ label: `Logs for ${r.name}`, title: "Logs", icon: <Icons.List />, run: () => pick({ kind: "row", id: r.id }, "logs") });
    if (HAS_TERMINAL.has(r.kind)) secondary.push({ label: `Terminal for ${r.name}`, title: "Terminal", icon: <Icons.Terminal />, run: () => pick({ kind: "row", id: r.id }, "terminal") });
    if (REMOVABLE.has(r.kind) && !nested && supports("delete")) {
      secondary.push({ label: `Remove ${r.name}`, title: "Remove", icon: <Icons.Trash />, run: () => void removeRow(r), danger: true, disabled: off });
    }
    const rare = rareActions(r, off);
    return (
      <li key={r.id} className={`sandbox-tab__row${selected ? " is-selected" : ""}${isRunning(r) ? " is-running" : ""}${stopping ? " is-stopping" : ""}${nested ? " is-nested" : ""}`} data-tone={state.tone}
        aria-current={selected ? "true" : undefined}>
        <div className="sandbox-tab__row-line">
          {r.kind === "stack" ? (
            <button type="button" className="icon-btn sandbox-tab__disclose" aria-expanded={expanded}
              aria-label={`${expanded ? "Hide" : "Show"} services of ${r.name}`} onClick={() => toggleFolded(r.id)}>
              {expanded ? <Icons.ChevronDown /> : <Icons.ChevronRight />}
            </button>
          ) : null}
          <button type="button" className="sandbox-tab__row-main" data-row-id={r.id}
            onClick={() => pick({ kind: "row", id: r.id }, tabFor(r))}>
            <span className="sandbox-tab__dot" aria-hidden="true" />
            {nested ? null : <KindIcon kind={r.kind} />}
            <span className="sandbox-tab__name" title={title}>{title}</span>
            <span className="sandbox-tab__sub">
              {what ? <span className="sandbox-tab__what" title={what}>{what}</span> : null}
              <span className="sandbox-tab__state" title={state.why}>{state.text}</span>
            </span>
            {isRunning(r) ? <RowUse row={r} use={use} services={services} trail={trailOf(r, services)} /> : null}
          </button>
          {!narrow ? (
            <span className="sandbox-tab__port">
              {port ? (
                <button type="button" className="sandbox-tab__port-btn" title={`Open localhost:${port}${(r.ports?.length ?? 0) > 1 ? ` (also ${r.ports!.slice(1).map((p) => `:${p}`).join(", ")})` : ""}`}
                  aria-label={`Open ${r.name}`} onClick={() => openRow(r, port)}>:{port}</button>
              ) : null}
            </span>
          ) : null}
          <span className="sandbox-tab__actions">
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
            {LIFECYCLE.has(r.kind) && isRunning(r) && (r.kind === "app" || supports("stop")) ? (
              <button type="button" className="icon-btn" title={stopping ? "Stopping…" : "Stop"} aria-label={`Stop ${r.name}`} disabled={off}
                onClick={() => void stopRow(r)}><Icons.Stop /></button>
            ) : null}
            {startable(r) ? (
              <button type="button" className="icon-btn" title={r.kind === "app" ? "Run" : "Start"}
                aria-label={`${r.kind === "app" ? "Run" : "Start"} ${r.name}`} disabled={off}
                onClick={() => void startRow(r)}><Icons.Play /></button>
            ) : null}
            {narrow ? (
              <MoreActions name={r.name} items={[...secondary, ...rare]} />
            ) : (<>
              {secondary.map((a) => (
                <button key={a.label} type="button" className={`icon-btn${a.danger ? " is-danger" : ""}`} title={a.title}
                  aria-label={a.label} disabled={a.disabled} onClick={a.run}>{a.icon}</button>
              ))}
              <MoreActions name={r.name} items={rare} />
            </>)}
          </span>
        </div>
        {expanded && services.length ? (
          <ul className="sandbox-tab__rows" aria-label={`Services of ${r.name}`}>{services.map((s) => renderRow(s, [], true))}</ul>
        ) : null}
      </li>
    );
  };

  // Another page says itself why it couldn't read, with its own Retry: the same words never stand twice.
  const failure = actionFailure ?? (page === "overview" ? loadFailure : null);
  const paneName = target ? (target.kind === "row" ? rowTitle(target.row) : target.group.title) : "";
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
  const paneStopping = !!paneRow && isStopping(paneRow);
  const paneBusy = !!paneRow && (busy === paneRow.id || busy === "bulk" || paneStopping);
  const osChat = env.chatId();
  const osApi = useMemo(() => makeOsPickerApi(osChat), [osChat]);
  const ownApi = useMemo(() => makeOwnMachineApi(osChat), [osChat]);
  const paneState = paneRow ? rowState(paneRow, paneStopping) : null;
  const pane = selection && target && paneHome === page ? (
    <section className="sandbox-tab__pane" aria-label={`Details for ${paneName}`}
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
        <KindIcon kind={paneRow?.kind ?? "sandbox"} />
        <h3 className="sandbox-tab__pane-title" title={paneName}>
          {paneStack ? <>{paneStack.name} <span className="sandbox-tab__crumb">›</span> </> : null}{paneName}
        </h3>
        {paneState ? <span className={`sandbox-tab__chip${paneState.tone === "ok" ? " is-running" : paneState.tone === "bad" ? " is-failed" : ""}`} title={paneState.why}>{paneState.text}</span> : null}
        <span className="sandbox-tab__pane-facts">{paneFacts}</span>
        <span className="sandbox-tab__pane-actions">
          {paneRow && panePort ? (
            <button type="button" className="sandbox-tab__btn" onClick={() => openRow(paneRow, panePort)}><Icons.Globe /> Open</button>
          ) : null}
          {paneRow && LIFECYCLE.has(paneRow.kind) && isRunning(paneRow) && (paneRow.kind === "app" || supports("stop")) ? (
            <button type="button" className="sandbox-tab__btn" disabled={paneBusy} onClick={() => void stopRow(paneRow)}><Icons.Stop /> {paneStopping ? "Stopping…" : "Stop"}</button>
          ) : null}
          {paneRow && startable(paneRow) ? (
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
      <div role="tabpanel" id="sandbox-tab-panel" aria-labelledby={`sandbox-tab-${tab}`} className="sandbox-tab__pane-body">
        {/* A container or a cluster has its own system: this one is the sandbox's, for its apps and terminals. */}
        {osChat && (!paneRow || paneRow.kind === "app" || paneRow.kind === "terminal") ? (
          <OsPicker key={osChat} api={osApi} own={ownApi}
            setUpVm={overview?.os === "windows" ? () => unwrap(panelCall("walls_enable_wsl")) : undefined} />
        ) : null}
        {detail?.(target, tab, detailSignal.signal) ?? (
          <PaneDetail key={`${selKey}:${tab}`} target={target} tab={tab} wall={overview?.wall} tick={tick}
            services={paneServices} />
        )}
      </div>
    </section>
  ) : null;
  /** What was open and is gone: one line says so, the list keeps its room. Nothing else is selected in its place. */
  const missing = selection && !target && rows !== null && paneHome === page ? selection : null;
  // Narrow: the list and the pane take turns.
  const showList = !(narrow && pane);
  const onOverview = page === "overview";
  // The pages a person needs most stand in the switch; every other one sits under its More.
  const inSwitch = width >= WIDE_SWITCH_PX ? WIDE_SWITCH_PAGES : SWITCH_PAGES;
  const titleOf = (id: PageTabId) => (id === "overview" ? "Sandboxes" : mounts.find((m) => m.id === id)?.title);
  const pageTabs: { id: PageTabId; title: string; count?: number }[] = [...inSwitch, ...PAGE_GROUPS.flatMap((g) => g.pages).filter((id) => !inSwitch.includes(id))].flatMap((id) => {
    const title = titleOf(id);
    return title ? [{ id, title, count: id === "images" ? imagesOnce(rows ?? []).length : undefined }] : [];
  });
  const mount = mounts.find((m) => m.id === page);
  const underMore = pageTabs.slice(inSwitch.length).find((p) => p.id === page);
  const onPageKey = (e: KeyboardEvent, index: number) => {
    const next = rovingIndex(e.key, index, pageTabs.length);
    if (next === null) return;
    e.preventDefault();
    setPage(pageTabs[next].id);
    setMorePages(next >= inSwitch.length);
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
        // Its own button goes out of sight with the menu.
        if (i >= inSwitch.length) moreRef.current?.focus();
      }} onKeyDown={(e) => onPageKey(e, i)}>
      {p.title}{p.count ? <span className="sandbox-tab__count">{p.count}</span> : null}
    </button>
  );
  const running = topRows.filter(isRunning);
  const useNow = (r: SandboxRow) => useOf(r, groups.flatMap((g) => g.services.get(r.id) ?? []));
  const total = sumOf(running.map(useNow));
  const totalTrail = sumTrails([...trails.values()]);
  const appsMb = sumOf(running.filter((r) => r.kind === "app").map(useNow)).memory_mb;
  const containersNow = sumOf(running.filter((r) => r.kind !== "app" && r.kind !== "cluster").map(useNow));
  const budget = overview?.budgets?.find((b) => b.kind === "containers");
  const emptyMb = stacked.empty.reduce((n, x) => n + (x.g.sandbox?.disk_mb ?? 0), 0);
  const howNow = {
    chats: groups.filter((g) => g.convId).length,
    apps: running.filter((r) => r.kind === "app").length,
    containers: allRows.filter((r) => isRunning(r) && (r.kind === "container" || r.kind === "service")).length,
    port: running.flatMap((r) => r.ports ?? [])[0],
    vm: overview?.os !== "linux",
  };

  /** One sandbox: its own line, and what is in it while it stands open. */
  const renderGroup = ({ g, visible, services }: (typeof shown)[number], openAtFirst: boolean): ReactNode => {
    const selected = selection?.kind === "group" && selection.key === g.key;
    const holds = selection?.kind === "row" && allOf(g).some((r) => r.id === selection.id);
    const open = visible.length > 0 && (narrowing || (groupOpen[g.key] ?? (openAtFirst || holds)));
    const size = g.sandbox?.disk_mb;
    const live = listed(g).filter(isRunning);
    const inUse = live.length > 1 ? sumOf(live.map((r) => useOf(r, g.services.get(r.id)))).memory_mb : 0;
    const last = live.length ? 0 : lastUsed(allOf(g));
    const { rest, ended } = splitRuns(visible);
    const limit = shownCount[g.key] ?? SANDBOX_ROWS_PAGE;
    const left = rest.length - limit;
    const facts = [
      live.length ? `${live.length} running` : visible.length ? `${visible.length} stopped` : `nothing in it${g.sandbox?.project ? ` · ${g.sandbox.project}` : ""}`,
      size ? `${fmtMb(size)} on disk` : "",
      inUse ? `${fmtMb(inUse)} in use` : "",
      last ? `used ${span(last, Date.now() / 1000)} ago` : "",
    ].filter(Boolean).join(" · ");
    const runsShown = runsOpen.has(g.key) || narrowing || (selection?.kind === "row" && ended.some((r) => r.id === selection.id));
    return (
      <section key={g.key} className={`sandbox-tab__group${selected ? " is-selected" : ""}${open ? " is-open" : ""}`} aria-label={g.title}>
        <header className="sandbox-tab__group-head">
          <h3 className="sandbox-tab__group-title">
            {visible.length ? (
              <button type="button" className="sandbox-tab__group-toggle" aria-expanded={open} title={g.title}
                onClick={() => setGroupOpen((s) => ({ ...s, [g.key]: !open }))}>
                {open ? <Icons.ChevronDown /> : <Icons.ChevronRight />}<span>{g.title}</span>
              </button>
            ) : (
              <button type="button" className="sandbox-tab__group-toggle is-bare" title={g.title}
                onClick={() => pick({ kind: "group", key: g.key }, "details")}><span>{g.title}</span></button>
            )}
          </h3>
          <span className="sandbox-tab__meta">
            <WallsBadge wall={wallOf(g.sandbox) ?? overview?.wall} title={g.title} onOpen={() => pick({ kind: "group", key: g.key }, "details")} />
            <span>{facts}</span>
            {g.shared.map((name) => <span key={name} className="sandbox-tab__tag" title={`shared: ${name}`}>shared: {name}</span>)}
          </span>
          <span className="sandbox-tab__actions">
            <input type="checkbox" className={`sandbox-tab__tick${ticked.size ? " is-on" : ""}`} checked={ticked.has(g.key)} title="Select"
              aria-label={`Select ${g.title}`} onChange={() => toggleTick(g.key)} />
            {g.convId ? (<>
              <button type="button" className="icon-btn" title="Open the chat" aria-label={`Open the chat ${g.title}`}
                onClick={() => requestOpenChatTab(g.convId, g.title)}><Icons.Chat /></button>
              <button type="button" className="icon-btn" title="Terminal" aria-label={`Terminal for ${g.title}`}
                onClick={() => pick({ kind: "group", key: g.key }, "terminal")}><Icons.Terminal /></button>
              <button type="button" className="icon-btn" title="Open folder" aria-label={`Open folder of ${g.title}`}
                onClick={() => void act(g.key, "Open folder", () => getApi()?.sandbox_open_folder?.(g.convId))}>
                <Icons.Folder />
              </button>
              <button type="button" className="icon-btn is-danger" title="Clear" aria-label={`Clear ${g.title}`}
                disabled={busy === "bulk"} onClick={() => void clear([g])}><Icons.Trash /></button>
            </>) : null}
          </span>
        </header>
        {open ? (
          <ul className="sandbox-tab__rows" aria-label={`In ${g.title}`}>
            {rest.slice(0, limit).map((r) => renderRow(r, services.get(r.id) ?? []))}
            {ended.length ? (
              <li className="sandbox-tab__runs">
                <div className="sandbox-tab__fold">
                  <button type="button" className="sandbox-tab__fold-main" aria-expanded={runsShown}
                    onClick={() => setRunsOpen((s) => {
                      const next = new Set(s);
                      if (runsShown) next.delete(g.key);
                      else next.add(g.key);
                      return next;
                    })}>
                    {runsShown ? <Icons.ChevronDown /> : <Icons.ChevronRight />}
                    <span className="sandbox-tab__name">{ended.length} finished commands</span>
                    <span className="sandbox-tab__sub">{endedFacts(ended)}</span>
                  </button>
                  {supports("delete") ? (
                    <button type="button" className="sandbox-tab__fold-act" disabled={busy === "bulk"} aria-label={`Remove the finished commands of ${g.title}`}
                      onClick={() => void removeRuns(ended)}>Remove…</button>
                  ) : null}
                </div>
                {runsShown ? <ul className="sandbox-tab__rows" aria-label={`Finished commands of ${g.title}`}>{ended.map((r) => renderRow(r, []))}</ul> : null}
              </li>
            ) : null}
          </ul>
        ) : null}
        {open && left > 0 ? (
          <button type="button" className="sandbox-tab__more-rows"
            onClick={() => setShownCount((c) => ({ ...c, [g.key]: limit + SANDBOX_ROWS_PAGE }))}>
            Show {Math.min(left, SANDBOX_ROWS_PAGE)} more of {left} in {g.title}
          </button>
        ) : null}
      </section>
    );
  };

  return (
    <div ref={rootRef} className={`${SANDBOX_ROOT_CLASS} sandbox-tab${narrow ? ` ${SANDBOX_ROOT_CLASS}--narrow` : ""}`}
      data-layout={layout}>
      {showList ? (
      <div className="sandbox-tab__top">
        <h2 className="sandbox-tab__title"><Icons.Grid /> Sandbox</h2>
        <div role="tablist" aria-label="Sandbox pages" className="sandbox-tab__pages">
          {pageTabs.slice(0, inSwitch.length).map(pageTab)}
          <span className={`sandbox-tab__more-pages${morePages ? " is-open" : ""}`} role="presentation"
            onBlur={(e) => void (!e.currentTarget.contains(e.relatedTarget) && setMorePages(false))}
            onKeyDown={(e) => {
              if (e.key !== "Escape" || !morePages) return;
              e.stopPropagation();
              setMorePages(false);
              moreRef.current?.focus();
            }}>
            <button ref={moreRef} type="button" className={`sandbox-tab__page-tab${underMore ? " is-active" : ""}`} aria-expanded={morePages}
              aria-label={underMore ? `${underMore.title}, more pages` : "More pages"} onClick={() => setMorePages((o) => !o)}>
              {underMore?.title ?? "More"} <Icons.ChevronDown />
            </button>
            {/* Taller than a small window: the list scrolls, it never runs off the screen. */}
            <span ref={moreListRef} className="sandbox-tab__more-list" role="presentation" tabIndex={-1} style={{ maxHeight: "min(70vh, 560px)", overflowY: "auto" }}>
              {PAGE_GROUPS.map((g) => (
                <Fragment key={g.label}>
                  <span aria-hidden="true" className="sandbox-tab__muted" style={{ padding: "6px 10px 2px", fontSize: 11 }}>{g.label}</span>
                  {g.pages.map((id) => {
                    const i = pageTabs.findIndex((p) => p.id === id);
                    return i < inSwitch.length ? null : pageTab(pageTabs[i], i);
                  })}
                </Fragment>
              ))}
            </span>
          </span>
        </div>
        {onOverview || page === "images" ? (
          <label className="sandbox-tab__field">
            <Icons.Search />
            <input className="sandbox-tab__search" type="search" placeholder={onOverview ? "Name, chat, image or :port" : "Image name"} value={query}
              aria-label="Search sandboxes" onChange={(e) => setQuery(e.target.value)} />
          </label>
        ) : null}
        <Suspense fallback={null}><QuickSearch api={quickApi} /></Suspense>
      </div>
      ) : null}
      {showList && onOverview ? (
        <div className="sandbox-tab__glance">
          <div className="sandbox-tab__figures" role="group" aria-label="What sandboxes use">
            <span className="sandbox-tab__figure" data-tone={running.length ? "ok" : "off"}>
              <span className="sandbox-tab__dot" aria-hidden="true" /> {running.length ? <><b>{running.length}</b> running</> : "Nothing runs"}
            </span>
            {running.length && total.memory_mb ? (<>
              <span className="sandbox-tab__figure" title="CPU of everything that runs, over the last 10 minutes">
                CPU <Trail points={totalTrail} of="cpu_percent" floor={25} /> <b>{Math.round(total.cpu_percent)}%</b>
              </span>
              <span className="sandbox-tab__figure" title={[
                budget ? `Containers use ${fmtOf(containersNow.memory_mb, budget.memory_mb)}` : "", appsMb ? `apps on this PC ${fmtMb(appsMb)}` : "",
              ].filter(Boolean).join(", ") || undefined}>
                Memory <Trail points={totalTrail} of="memory_mb" floor={64} /> <b>{fmtMb(total.memory_mb)}</b>
              </span>
            </>) : null}
            {now?.pc ? <span className="sandbox-tab__figure is-pc">PC <b>{fmtMb(now.pc.free_mb)}</b> free</span> : null}
          </div>
          <div className="sandbox-tab__filters" role="group" aria-label="Filter rows">
            {FILTERS.map((f) => (
              <button key={f.id} type="button" aria-pressed={filter === f.id}
                className={`sandbox-tab__filter${filter === f.id ? " is-active" : ""}`} onClick={() => setFilter(f.id)}>
                {f.label} <span className="sandbox-tab__count">{counts[f.id]}</span>
              </button>
            ))}
            <button type="button" className="sandbox-tab__filter" title="Change the order"
              onClick={() => setSort((s) => SORTS[(SORTS.indexOf(s) + 1) % SORTS.length])}>
              Sort: {sort === "cpu" ? "CPU" : sort}
            </button>
            <button type="button" className="icon-btn" title="How sandboxes work" aria-label="How sandboxes work" aria-pressed={how}
              onClick={() => setHow(!how)}><Icons.Help /></button>
          </div>
        </div>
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

      {refusedImage && page !== "images" ? (
        <div className="sandbox-tab__error" role="group" aria-label="Refused image">
          <Icons.AlertTriangle />
          <span>{refusedImage.image} isn't on this project's list of allowed images.</span>
          <button type="button" onClick={() => setPage("images")}>Allow this image…</button>
          <button type="button" onClick={() => setRefusedImage(null)}>Leave it out</button>
        </div>
      ) : null}

      {missing ? (
        <section className="sandbox-tab__missing" aria-label="Missing item">
          <span role="status">
            {missing.kind !== "row" ? "This sandbox" : /^[0-9a-f]{32,}$/.test(missing.id) ? "The container you had open" : missing.id.split("/").pop() || "This sandbox"} is no longer listed.
          </span>
          <button type="button" className="icon-btn" title="Close" aria-label="Close this note" onClick={() => setSelection(null)}><Icons.Close /></button>
        </section>
      ) : null}

      <div className={`sandbox-tab__body${onOverview ? " is-overview" : ""}${pane ? " has-pane" : ""}`}>
        {showList ? (
          <div ref={listRef} role="tabpanel" id="sandbox-page-panel" aria-labelledby={`sandbox-page-${page}`} className="sandbox-tab__page">
          {mount ? (
            // One host per page: another page's rows are never drawn while this one's are read.
            <PageHost key={mount.id} mount={mount} transport={transport} overview={overview} narrow={narrow} revision={revision} query={page === "images" ? q : ""} />
          ) : (<>
          {how && groups.length ? <HowItWorks {...howNow} onClose={() => setHow(false)} /> : null}
          <div className="sandbox-tab__list" onKeyDown={onListKey}>
            {rows === null && !loadFailure ? <p className="sandbox-tab__muted" role="status">Loading sandboxes…</p> : null}
            {rows !== null && !groups.length ? (<>
              <p className="sandbox-tab__muted">No sandboxes yet. When a chat runs an app or a container, it shows up here.</p>
              <HowItWorks {...howNow} />
            </>) : null}
            {groups.length && !shown.length ? <p className="sandbox-tab__muted" role="status">Nothing matches.</p> : null}
            {stacked.active.map((x) => renderGroup(x, true))}
            {crowded && stacked.active.length && stacked.idle.length ? <p className="sandbox-tab__band">Not running</p> : null}
            {stacked.idle.map((x) => renderGroup(x, !crowded))}
            {crowded && !narrowing && stacked.empty.length > 1 ? (
              <div className="sandbox-tab__fold">
                <button type="button" className="sandbox-tab__fold-main" aria-expanded={emptyOpen} onClick={() => setEmptyOpen((o) => !o)}>
                  {emptyOpen ? <Icons.ChevronDown /> : <Icons.ChevronRight />}
                  <span className="sandbox-tab__name">{stacked.empty.length} sandboxes with nothing in them</span>
                  {emptyMb ? <span className="sandbox-tab__sub">{fmtMb(emptyMb)} on disk</span> : null}
                </button>
                <button type="button" className="sandbox-tab__fold-act" disabled={busy === "bulk"}
                  onClick={() => void clear(stacked.empty.map((x) => x.g))}>Clear all…</button>
              </div>
            ) : null}
            {!crowded || narrowing || emptyOpen || stacked.empty.length === 1 ? stacked.empty.map((x) => renderGroup(x, true)) : null}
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
        {pane}
      </div>
      {overview?.os === "linux" ? (
        <PageBoundary name="The slow VM notice">
          <Suspense fallback={null}><SlowVmNotice api={slowVmApi} /></Suspense>
        </PageBoundary>
      ) : null}
      <PageBoundary name="The engine bar">
        <Suspense fallback={null}>
          <EngineBar overview={overview ? { os: overview.os, vm: containersCounted(overview), totals: (overview as { totals?: SandboxTotals | null }).totals } : null}
            captureFocus={captureFocusReturn} checks={checkApi} reset={resetApi} health={vmHealth}
            // The Sandboxes page says what they use in its own figures, with their graphs.
            use={budget && !onOverview ? { memory_mb: containersNow.memory_mb, cpu_percent: containersNow.cpu_percent, budget_mb: budget.memory_mb, cores: budget.cpus } : null}
            holdsMb={now?.vm?.memory_mb}
            onLimits={overview?.budgets?.length ? () => void openLimits() : undefined}
            actions={{
              start: () => startVm().finally(() => {
                void load();
                void askHealth();
              }),
              stop: () => unwrap(panelCall("sandbox_vm_stop")).finally(() => void load()),
              // The bar shows a refusal itself.
              migrate: () => systemApi.migrate<{ ok: boolean; error?: string }>().finally(() => void load()),
              removeVm: () => unwrap(panelCall("sandbox_vm_remove")),
              turnOnWsl: () => unwrap(panelCall("walls_enable_wsl")),
              recover: () => unwrap(panelCall("sandbox_recover", "adopt", generation.current)),
            }} />
        </Suspense>
      </PageBoundary>
      {rowDialog ? (
        <PageBoundary name="The dialog">
          <Suspense fallback={null}>
            {rowDialog.what === "rename" ? (
              <AskText title={`Rename ${rowDialog.row.name}`} label="New name" initial={rowDialog.row.name} confirmLabel="Rename"
                onConfirm={(name) => settle(containersApi.rename(rowDialog.row.id, name))} onClose={() => setRowDialog(null)} />
            ) : rowDialog.what === "save-image" ? (
              <AskText title={`Save ${rowDialog.row.name} as an image`} label="Image name, like my-app:2" confirmLabel="Save"
                note="What it changed since it started goes into the image. Volumes and mounted folders don't."
                onConfirm={(tag) => settle(containersApi.saveImage(rowDialog.row.id, tag))} onClose={() => setRowDialog(null)} />
            ) : (
              <CardDialog title={`Settings of ${rowDialog.row.name}`} onClose={() => setRowDialog(null)}>
                <EditRow rowId={rowDialog.row.id} onApplied={() => void load()} onClose={() => setRowDialog(null)} />
              </CardDialog>
            )}
          </Suspense>
        </PageBoundary>
      ) : null}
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

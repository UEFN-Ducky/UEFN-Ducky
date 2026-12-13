// The Sandbox tab's main screen (S8.13): a group per sandbox with what runs and what is kept in
// it, the buttons to act on each row, and a detail pane (Logs, Terminal, Details) for the
// selected row or sandbox. The pane's tabs are filled by their owners through `detail`.
// Keyboard and small screens (S8.49): arrows move between rows, closing the pane puts focus
// back where it was opened, and under NARROW_WIDTH_PX (a narrow tab or 200% zoom) the list and
// the pane take turns, with Back, and secondary row actions move into a "More actions" menu.
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent,
  type ReactNode,
} from "react";
import { confirmFromHost } from "../contexts/ConfirmModalContext";
import { getApi } from "../hooks/usePanelApi";
import { Icons } from "../icons/Icons";
import { requestOpenChatTab } from "../navigation/openChatReference";
import { setVisibleInterval } from "../utils/visibleInterval";
import type {
  SandboxApp,
  SandboxOverview,
  SandboxRefusal,
  SandboxRoute,
  SandboxRow,
  SandboxRowKind,
  SandboxWall,
} from "../types/panel";
import { NARROW_WIDTH_PX, SANDBOX_ROOT_CLASS, rovingIndex } from "./sandbox/pageContract";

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
  { id: "details", label: "Details" },
] as const;
export type SandboxDetailTab = (typeof DETAIL_TABS)[number]["id"];

const KIND_ICON: Record<SandboxRowKind, keyof typeof Icons> = {
  sandbox: "Box",
  container: "Box",
  stack: "Grid",
  network: "Share",
  volume: "Archive",
  image: "Image",
  cluster: "Share",
  app: "Globe",
  terminal: "Terminal",
};
/** What each kind can do; a button a kind doesn't have is left out. */
const LIFECYCLE = new Set<SandboxRowKind>(["app", "container", "stack", "cluster"]);
const REMOVABLE = new Set<SandboxRowKind>(["container", "stack", "cluster", "volume", "image"]);
const HAS_LOGS = new Set<SandboxRowKind>(["app", "container", "stack", "cluster"]);
const HAS_TERMINAL = new Set<SandboxRowKind>(["app", "container", "terminal"]);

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
let remembered: { selection: Selection; tab: SandboxDetailTab } = { selection: null, tab: "details" };
/** Forget the remembered selection (the shell calls it when the tab closes for good). */
export function forgetSandboxSelection(): void {
  remembered = { selection: null, tab: "details" };
}

class CallError extends Error {
  fix?: string;
  constructor(refusal: Pick<SandboxRefusal, "error" | "fix">) {
    super(refusal.error);
    this.fix = refusal.fix;
  }
}

const isRunning = (r: SandboxRow) => r.state === "running" || r.state === "starting";
const fmtMb = (mb: number) => (mb >= 1024 ? `${(mb / 1024).toFixed(1)} GB` : `${Math.round(mb)} MB`);
const plural = (n: number, word: string) => `${n} ${word}${n === 1 ? "" : "s"}`;
const selectionKey = (s: Selection) => (s ? (s.kind === "row" ? `row:${s.id}` : s.key) : "");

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
    if (r.kind === "sandbox") {
      g.sandbox = r;
      g.title = r.name;
    } else if (r.kind === "network") g.shared.push(r.name);
    else {
      const parent = r.parent_id ? byId.get(r.parent_id) : undefined;
      if (parent && parent.kind !== "sandbox") g.services.set(parent.id, [...(g.services.get(parent.id) ?? []), r]);
      else g.rows.push(r);
    }
  }
  return [...groups.values()];
}

function rowLine(r: SandboxRow, app?: SandboxApp): string {
  const parts: string[] = [r.state];
  const port = r.ports?.[0] ?? app?.ports[0];
  if (isRunning(r) && port) parts.push(`:${port}`);
  if (isRunning(r) && r.meter) parts.push(fmtMb(r.meter.memory_mb));
  if (r.stale) parts.push("not live");
  return parts.join(" · ");
}

function WallsBadge({ wall }: { wall: SandboxWall }) {
  const label = wall === "native" ? "Walled" : wall === "linux_vm" ? "Walled · Linux VM" : "Not walled";
  return <span className={`sandbox-tab__walls is-${wall}`}>{label}</span>;
}

function KindIcon({ kind }: { kind: SandboxRowKind }) {
  const Icon = Icons[KIND_ICON[kind]];
  return (
    <span className="sandbox-tab__kind" title={kind}>
      <Icon />
    </span>
  );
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
  const [open, setOpen] = useState<ReadonlySet<string>>(new Set());
  const [shownCount, setShownCount] = useState<Readonly<Record<string, number>>>({});
  const [selection, setSelection] = useState<Selection>(remembered.selection);
  const [tab, setTab] = useState<SandboxDetailTab>(remembered.tab);
  const [measured, setMeasured] = useState(() => (typeof window === "undefined" ? SPLIT_WIDTH_PX : window.innerWidth));
  const generation = useRef(0);
  const seq = useRef(0);
  const mounted = useRef(true);
  const rootRef = useRef<HTMLDivElement>(null);
  const tabRefs = useRef<(HTMLButtonElement | null)[]>([]);
  /** Where to go back to when the pane closes: the opener, its row, and the list's scroll. */
  const returnTo = useRef<{ el: Element | null; rowId?: string; scroll: number } | null>(null);
  const restorePending = useRef(false);

  useEffect(() => () => void (mounted.current = false), []);
  useEffect(() => {
    remembered = { selection, tab };
  }, [selection, tab]);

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
      generation.current = got.gen;
      setOverview(ov);
      setRows(got.all);
      setApps(appList?.ok ? appList.apps ?? [] : []);
      setLoadFailure(null);
    } catch (e) {
      if (!mounted.current || n !== seq.current) return;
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
        if (Array.isArray(r)) {
          for (const s of r as PromiseSettledResult<unknown>[]) results.push(s.status === "fulfilled" ? s.value : { ok: false, error: String(s.reason) });
        } else results.push(r);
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

  const groups = useMemo(() => groupSandboxRows(rows ?? []), [rows]);
  const allRows = useMemo(() => groups.flatMap((g) => [...g.rows, ...[...g.services.values()].flat()]), [groups]);
  const appOf = (r: SandboxRow) => apps.find((a) => a.conv_id === r.conv_id && a.name === r.name);
  const supports = (action: "start" | "stop" | "delete") => !overview || overview.supports.includes(action);

  // S8.11's target: select its row (opening the stack it sits in) or its sandbox. A target that
  // isn't listed is still selected, so the pane says it is missing instead of showing another row.
  const targetId = route?.row_id;
  useEffect(() => {
    if (!targetId || !rows) return;
    returnTo.current = null; // nothing on screen opened it: Back goes to its row
    const hit = rows.find((r) => r.id === targetId);
    if (hit?.kind === "sandbox") setSelection({ kind: "group", key: `g:${hit.conv_id ?? ""}` });
    else {
      setSelection({ kind: "row", id: targetId });
      if (hit?.parent_id) setOpen((s) => new Set(s).add(hit.parent_id!));
    }
    // Only when the target changes or first loads, never on every poll.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [targetId, rows === null]);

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
      scroll: rootRef.current?.scrollTop ?? 0,
    };
    setSelection(s);
    setTab(t);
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
    root.scrollTop = back.scroll;
    const el = back.el as HTMLElement | null;
    if (el?.isConnected && root.contains(el)) return el.focus();
    const row = [...root.querySelectorAll<HTMLElement>("[data-row-id]")].find((x) => x.dataset.rowId === back.rowId);
    row?.focus();
  }, [selection]);

  const stopRow = (r: SandboxRow) =>
    act(r.id, `Stop ${r.name}`, () =>
      r.kind === "app"
        ? getApi()?.sandbox_stop_program?.(r.conv_id ?? "", appOf(r)?.pid)
        : getApi()?.sandbox_action?.(r.id, "stop", generation.current));
  const startRow = (r: SandboxRow) =>
    act(r.id, `${r.kind === "app" ? "Run" : "Start"} ${r.name}`, () =>
      r.kind === "app"
        ? getApi()?.sandbox_relaunch?.(r.conv_id ?? "", r.name)
        : getApi()?.sandbox_action?.(r.id, "start", generation.current));
  // The row is captured when the dialog opens: a refresh while it is open never changes its target.
  const removeRow = async (r: SandboxRow) => {
    const ok = await confirmFromHost({
      title: `Remove ${r.name}?`,
      message: r.kind === "volume" ? `Deletes the data kept in ${r.name}. This can't be undone.` : `Stops and removes ${r.name}.`,
      confirmLabel: "Remove",
      danger: true,
    }).catch(() => false);
    if (ok) await act(r.id, `Remove ${r.name}`, () => getApi()?.sandbox_action?.(r.id, "delete", generation.current));
  };
  const openRow = (port: number) =>
    void getApi()?.plugin_call?.("browser", "open_page", { url: `localhost:${port}`, front: true });

  /** Clear deletes each sandbox's files, apps and containers; its named volumes are kept. */
  const clear = async (picked: SandboxGroup[]) => {
    const kept = picked.flatMap((g) => g.rows.filter((r) => r.kind === "volume").map((r) => r.name));
    const mb = picked.reduce((n, g) => n + (g.sandbox?.meter?.disk_mb ?? 0), 0);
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
      const visible = g.rows.filter((r) => {
        const own = stateOk(r) && (!q || titleHit || textHit(r));
        // A stack stays when one of its services matches; it then opens to show it.
        const svc = (g.services.get(r.id) ?? []).filter((s) => !narrowing || (stateOk(s) && (!q || titleHit || textHit(s) || textHit(r))));
        services.set(r.id, svc);
        return own || (narrowing && svc.length > 0);
      });
      return { g, visible, services, keep: visible.length > 0 || (filter === "all" && (!q || titleHit)) };
    })
    .filter((x) => x.keep);
  const topRows = groups.flatMap((g) => g.rows);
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
  const toggleOpen = (id: string) =>
    setOpen((s) => {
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
    const expanded = open.has(r.id) || (narrowing && services.length > 0);
    const selected = selection?.kind === "row" && selection.id === r.id;
    const off = busy === r.id || busy === "bulk";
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
              aria-label={`${expanded ? "Hide" : "Show"} services of ${r.name}`} onClick={() => toggleOpen(r.id)}>
              {expanded ? <Icons.ChevronDown /> : <Icons.ChevronRight />}
            </button>
          ) : null}
          <button type="button" className="sandbox-tab__row-main" data-row-id={r.id}
            onClick={() => pick({ kind: "row", id: r.id }, "details")}>
            <KindIcon kind={r.kind} />
            <span className="sandbox-tab__text">
              <span className="sandbox-tab__name">{r.name}</span>
              <span className="sandbox-tab__sub">{rowLine(r, app)}</span>
            </span>
          </button>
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
  const pane = selection ? (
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
        {target ? (
          <div role="tablist" aria-label="Detail views" className="sandbox-tab__pane-tabs">
            {DETAIL_TABS.map((t, i) => (
              <button key={t.id} ref={(el) => void (tabRefs.current[i] = el)} type="button" role="tab"
                id={`sandbox-tab-${t.id}`} aria-selected={tab === t.id} aria-controls="sandbox-tab-panel"
                tabIndex={tab === t.id ? 0 : -1} className={`sandbox-tab__pane-tab${tab === t.id ? " is-active" : ""}`}
                onClick={() => setTab(t.id)} onKeyDown={(e) => onTabKey(e, i)}>
                {t.label}
              </button>
            ))}
          </div>
        ) : null}
        {narrow ? null : (
          <button type="button" className="icon-btn" aria-label="Close details" onClick={closePane}>
            <Icons.Close />
          </button>
        )}
      </div>
      {target ? (
        <div role="tabpanel" id="sandbox-tab-panel" aria-labelledby={`sandbox-tab-${tab}`} className="sandbox-tab__pane-body">
          {detail?.(target, tab, detailSignal.signal) ?? <DefaultDetail target={target} tab={tab} />}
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

  return (
    <div ref={rootRef} className={`${SANDBOX_ROOT_CLASS} sandbox-tab${narrow ? ` ${SANDBOX_ROOT_CLASS}--narrow` : ""}`}
      data-layout={layout}>
      {showList ? (
        <div className="sandbox-tab__toolbar">
          <input className="sandbox-tab__search" type="search" placeholder="Search sandboxes, apps or images…" value={query}
            aria-label="Search sandboxes" onChange={(e) => setQuery(e.target.value)} />
          <div className="sandbox-tab__filters" role="group" aria-label="Filter rows">
            {FILTERS.map((f) => (
              <button key={f.id} type="button" aria-pressed={filter === f.id}
                className={`sandbox-tab__filter${filter === f.id ? " is-active" : ""}`} onClick={() => setFilter(f.id)}>
                {f.label} <span className="sandbox-tab__count">{counts[f.id]}</span>
              </button>
            ))}
          </div>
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

      <div className="sandbox-tab__body">
        {showList ? (
          <div className="sandbox-tab__list" onKeyDown={onListKey}>
            {rows === null && !loadFailure ? <p className="sandbox-tab__muted" role="status">Loading sandboxes…</p> : null}
            {rows !== null && !groups.length ? (
              <p className="sandbox-tab__muted">No sandboxes yet. When a chat runs an app or a container, it shows up here.</p>
            ) : null}
            {groups.length && !shown.length ? <p className="sandbox-tab__muted" role="status">Nothing matches.</p> : null}
            {shown.map(({ g, visible, services }) => {
              const selected = selection?.kind === "group" && selection.key === g.key;
              const size = g.sandbox?.meter?.disk_mb;
              const limit = shownCount[g.key] ?? SANDBOX_ROWS_PAGE;
              const left = visible.length - limit;
              return (
                <section key={g.key} className={`sandbox-tab__group${selected ? " is-selected" : ""}`} aria-label={g.title}>
                  <header className="sandbox-tab__group-head">
                    <input type="checkbox" className="sandbox-tab__tick" checked={ticked.has(g.key)}
                      aria-label={`Select ${g.title}`} onChange={() => toggleTick(g.key)} />
                    <h3 className="sandbox-tab__group-title">
                      {g.convId ? (
                        <button type="button" className="sandbox-tab__chat-link" title="Open the chat"
                          onClick={() => requestOpenChatTab(g.convId, g.title)}>{g.title}</button>
                      ) : g.title}
                    </h3>
                    <span className="sandbox-tab__meta">
                      {overview ? <WallsBadge wall={overview.wall} /> : null}
                      {size ? <span>{fmtMb(size)}</span> : null}
                      {g.shared.map((name) => <span key={name} className="sandbox-tab__tag">shared: {name}</span>)}
                    </span>
                    <span className="sandbox-tab__actions">
                      <button type="button" className="icon-btn" title="Details" aria-label={`Details for ${g.title}`}
                        onClick={() => pick({ kind: "group", key: g.key }, "details")}><Icons.List /></button>
                      {g.convId ? (<>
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
                  {visible.length ? (
                    <ul className="sandbox-tab__rows" aria-label={`In ${g.title}`}>
                      {visible.slice(0, limit).map((r) => renderRow(r, services.get(r.id) ?? []))}
                    </ul>
                  ) : (
                    <p className="sandbox-tab__muted sandbox-tab__empty">Nothing runs here.</p>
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
        ) : null}
        {pane}
      </div>
    </div>
  );
}

export default SandboxView;

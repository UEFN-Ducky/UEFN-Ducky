// The Sandbox tab's main screen (S8.13): a group per sandbox with what runs and what is kept in
// it, the buttons to act on each row, and a detail pane (Logs, Terminal, Details) for the
// selected row or sandbox. The pane's tabs are filled by their owners through `detail`.
import { useCallback, useEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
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
import { SANDBOX_ROOT_CLASS, rovingIndex } from "./sandbox/pageContract";

const POLL_MS = 5000;
// ponytail: stops after 50 pages of 100 rows; page in the list itself if a PC ever holds more.
const MAX_PAGES = 50;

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
  /** The pane's tab content (S8.15 Logs, S8.17 Terminal, S8.20 Details); a built-in summary until then. */
  detail?: (target: SandboxTarget, tab: SandboxDetailTab) => ReactNode;
}

interface Failure {
  error: string;
  fix?: string;
  retry: () => void;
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

type Selection = { kind: "row"; id: string } | { kind: "group"; key: string } | null;

export function SandboxView({ route, detail }: SandboxViewProps) {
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
  const [selection, setSelection] = useState<Selection>(null);
  const [tab, setTab] = useState<SandboxDetailTab>("details");
  const generation = useRef(0);
  const seq = useRef(0);
  const mounted = useRef(true);
  const tabRefs = useRef<(HTMLButtonElement | null)[]>([]);

  useEffect(() => () => void (mounted.current = false), []);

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
      setLoadFailure({ error: (e as Error).message || "Couldn't list sandboxes.", fix: (e as CallError).fix, retry: () => void load() });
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

  // S8.11's target: select its row (opening the stack it sits in) or its sandbox.
  const targetId = route?.row_id;
  useEffect(() => {
    if (!targetId || !rows) return;
    const hit = rows.find((r) => r.id === targetId);
    if (!hit) return;
    if (hit.kind === "sandbox") setSelection({ kind: "group", key: `g:${hit.conv_id ?? ""}` });
    else {
      setSelection({ kind: "row", id: hit.id });
      if (hit.parent_id) setOpen((s) => new Set(s).add(hit.parent_id!));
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

  const pick = (s: Selection, t: SandboxDetailTab) => {
    setSelection(s);
    setTab(t);
  };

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
    const ok = await confirmFromHost({
      title: picked.length === 1 ? `Clear ${picked[0].title}?` : `Clear ${picked.length} sandboxes?`,
      message: [
        `Stops what runs and deletes ${mb ? `${fmtMb(mb)} of ` : ""}files, apps and containers.`,
        kept.length ? `Keeps ${plural(kept.length, "named volume")}: ${kept.join(", ")}.` : "No named volumes to keep.",
        "Your projects don't change.",
      ].join(" "),
      confirmLabel: "Clear",
      danger: true,
    }).catch(() => false);
    if (!ok) return;
    const convs = picked.map((g) => g.convId).filter(Boolean);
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
  const shown = groups
    .map((g) => {
      const titleHit = !!q && g.title.toLowerCase().includes(q);
      const visible = g.rows.filter((r) =>
        stateOk(r) && (!q || titleHit || r.name.toLowerCase().includes(q) || (r.image ?? "").toLowerCase().includes(q)));
      return { g, visible, keep: visible.length > 0 || (filter === "all" && (!q || titleHit)) };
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

  const renderRow = (r: SandboxRow, nested = false): ReactNode => {
    const app = r.kind === "app" ? appOf(r) : undefined;
    const port = isRunning(r) ? r.ports?.[0] ?? app?.ports[0] : undefined;
    const services = r.kind === "stack" ? groups.flatMap((g) => g.services.get(r.id) ?? []) : [];
    const expanded = open.has(r.id);
    const selected = selection?.kind === "row" && selection.id === r.id;
    const off = busy === r.id || busy === "bulk";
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
          <button type="button" className="sandbox-tab__row-main" onClick={() => pick({ kind: "row", id: r.id }, "details")}>
            <KindIcon kind={r.kind} />
            <span className="sandbox-tab__text">
              <span className="sandbox-tab__name">{r.name}</span>
              <span className="sandbox-tab__sub">{rowLine(r, app)}</span>
            </span>
          </button>
          <span className="sandbox-tab__actions">
            {port ? (
              <button type="button" className="icon-btn" title={`Open localhost:${port}`} aria-label={`Open ${r.name}`}
                onClick={() => openRow(port)}><Icons.Globe /></button>
            ) : null}
            {LIFECYCLE.has(r.kind) && isRunning(r) && (r.kind === "app" || supports("stop")) ? (
              <button type="button" className="icon-btn" title="Stop" aria-label={`Stop ${r.name}`} disabled={off}
                onClick={() => void stopRow(r)}><Icons.Stop /></button>
            ) : null}
            {LIFECYCLE.has(r.kind) && !isRunning(r) && (r.kind === "app" || supports("start")) ? (
              <button type="button" className="icon-btn" title={r.kind === "app" ? "Run" : "Start"}
                aria-label={`${r.kind === "app" ? "Run" : "Start"} ${r.name}`} disabled={off}
                onClick={() => void startRow(r)}><Icons.Play /></button>
            ) : null}
            {HAS_LOGS.has(r.kind) ? (
              <button type="button" className="icon-btn" title="Logs" aria-label={`Logs for ${r.name}`}
                onClick={() => pick({ kind: "row", id: r.id }, "logs")}><Icons.List /></button>
            ) : null}
            {HAS_TERMINAL.has(r.kind) ? (
              <button type="button" className="icon-btn" title="Terminal" aria-label={`Terminal for ${r.name}`}
                onClick={() => pick({ kind: "row", id: r.id }, "terminal")}><Icons.Terminal /></button>
            ) : null}
            {REMOVABLE.has(r.kind) && !nested && supports("delete") ? (
              <button type="button" className="icon-btn is-danger" title="Remove" aria-label={`Remove ${r.name}`} disabled={off}
                onClick={() => void removeRow(r)}><Icons.Trash /></button>
            ) : null}
          </span>
        </div>
        {expanded && services.length ? (
          <ul className="sandbox-tab__rows" aria-label={`Services of ${r.name}`}>{services.map((s) => renderRow(s, true))}</ul>
        ) : null}
      </li>
    );
  };

  const failure = actionFailure ?? loadFailure;
  const pane = target ? (
    <section className="sandbox-tab__pane" aria-label={`Details for ${target.kind === "row" ? target.row.name : target.group.title}`}>
      <div className="sandbox-tab__pane-head">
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
        <button type="button" className="icon-btn" aria-label="Close details" onClick={() => setSelection(null)}>
          <Icons.Close />
        </button>
      </div>
      <div role="tabpanel" id="sandbox-tab-panel" aria-labelledby={`sandbox-tab-${tab}`} className="sandbox-tab__pane-body">
        {detail?.(target, tab) ?? <DefaultDetail target={target} tab={tab} />}
      </div>
    </section>
  ) : null;

  return (
    <div className={`${SANDBOX_ROOT_CLASS} sandbox-tab`}>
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
        <div className="sandbox-tab__list">
          {rows === null && !loadFailure ? <p className="sandbox-tab__muted">Loading sandboxes…</p> : null}
          {rows !== null && !groups.length ? (
            <p className="sandbox-tab__muted">No sandboxes yet. When a chat runs an app or a container, it shows up here.</p>
          ) : null}
          {groups.length && !shown.length ? <p className="sandbox-tab__muted">Nothing matches.</p> : null}
          {shown.map(({ g, visible }) => {
            const selected = selection?.kind === "group" && selection.key === g.key;
            const size = g.sandbox?.meter?.disk_mb;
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
                  <ul className="sandbox-tab__rows" aria-label={`In ${g.title}`}>{visible.map((r) => renderRow(r))}</ul>
                ) : (
                  <p className="sandbox-tab__muted sandbox-tab__empty">Nothing runs here.</p>
                )}
              </section>
            );
          })}
        </div>
        {pane}
      </div>
    </div>
  );
}

export default SandboxView;

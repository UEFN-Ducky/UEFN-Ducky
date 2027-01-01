// The pieces of one row on the Sandbox tab: its icon, use, walls and menu, and the detail pane.
import { Suspense, lazy, useEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { Icons } from "../../icons/Icons";
import type { SandboxRow, SandboxRowKind, SandboxWall } from "../../types/panel";
import { formatMb } from "../../utils/format";
import type { LogsRowKind } from "./LogsPane";
import { Trail, type TrailPoint } from "./RowTrail";
import { PageBoundary } from "./detailCards";
import { rovingIndex } from "./pageContract";
import { isRunning, makeEditApi, makeInspectApi, panelFetchLogs, panelMetrics, panelPods, panelRules, stackLogs } from "./sandboxApi";
import { fmtOf, plural, type SandboxDetailTab, type SandboxTarget, type Use } from "./viewModel";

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

/** What a row uses: its CPU over the last ten minutes and now, then its memory against its cap with
 *  a thin bar. A stack has no cap of its own: its bar is against its services' caps together. */
export function RowUse({ row, use, services, trail }: { row: SandboxRow; use: Use | null; services: readonly SandboxRow[]; trail?: readonly TrailPoint[] }) {
  if (!use) return <span className="sandbox-tab__use is-unmeasured" title="Not measured yet">—</span>;
  const own = row.limits?.memory_mb;
  const cap = own ?? services.reduce((n, s) => n + (s.limits?.memory_mb ?? 0), 0);
  const full = cap ? Math.min(1, use.memory_mb / cap) : 0;
  return (
    <span className="sandbox-tab__use">
      <Trail points={trail} of="cpu_percent" floor={25} />
      <span className="sandbox-tab__cpu" title="CPU now; the graph shows the last 10 minutes">{`${Math.round(use.cpu_percent)}% CPU`}</span>
      <span className="sandbox-tab__memory">
        <span>{own ? fmtOf(use.memory_mb, own) : formatMb(use.memory_mb)}</span>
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
export const wallOf = (r?: SandboxRow): SandboxWall | undefined =>
  r?.walls === "native" ? "native" : r?.walls === "vm" ? "linux_vm" : r?.walls === "off" || r?.walls === "none" ? "none" : undefined;

/** The walls; pressing it opens the sandbox's details (what its walls allow). As it should be, it
 *  is a quiet shield; only a sandbox without walls says so in words. */
export function WallsBadge({ wall, title, onOpen }: { wall?: SandboxWall; title: string; onOpen: () => void }) {
  return (
    <button type="button" className={`sandbox-tab__walls is-${wall ?? "none"}`} title={wall ? WALL_HINT[wall] : "Details"} aria-label={`Details for ${title}`} onClick={onOpen}>
      <Icons.Shield /> <span className="sandbox-tab__walls-word">{wall ? WALL_LABEL[wall] ?? "Not walled" : "Details"}</span>
    </button>
  );
}

export function KindIcon({ kind }: { kind: SandboxRowKind }) {
  // A kind this build doesn't know (a newer backend) gets a box, never an undefined element (React #130).
  const Icon = Icons[KIND_ICON[kind] ?? "Box"];
  return (
    <span className="sandbox-tab__kind" title={kind}>
      <Icon />
    </span>
  );
}

const TAB_ICON: Record<SandboxDetailTab, keyof typeof Icons> = { logs: "List", terminal: "Terminal", stats: "Chart", details: "Shield" };
export function TabIcon({ id }: { id: SandboxDetailTab }) {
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
    ["Limit", r.limits ? `${formatMb(r.limits.memory_mb)} · ${plural(r.limits.cpus, "core")} · held by ${r.limits.enforced_by === "os" ? "the OS" : "Ducky's watchdog"}` : undefined],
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

// ── Detail panes: the owners' Logs, Terminal, Stats and Details for the selected row ──

const LogsPane = lazy(() => import("./LogsPane"));
const TerminalTab = lazy(() => import("./TerminalTab").then((m) => ({ default: m.TerminalTab })));
const DetailsPane = lazy(() => import("./DetailsPane"));
const StatsPage = lazy(() => import("./StatsPane").then((m) => ({ default: m.StatsPage })));
const EditContainer = lazy(() => import("./EditContainer"));

// Ducky's own containers are `service` rows: without it the menu offered Logs the pane refused.
export const LOG_KINDS = new Set<SandboxRowKind>(["app", "container", "service", "stack"]);

/** The rows the chat sandbox's own walls hold; a container and a cluster stand behind their own. */
const HAS_CHAT_WALLS = new Set<SandboxRowKind>(["sandbox", "app", "terminal"]);

export function PaneDetail({ target, tab, wall, tick, services }: {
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

export interface RowAction {
  label: string;
  title: string;
  icon: ReactNode;
  run: () => void;
  danger?: boolean;
  disabled?: boolean;
}

/** A container's settings, with one set of calls while the dialog is open. */
export function EditRow({ rowId, onApplied, onClose }: { rowId: string; onApplied: () => void; onClose: () => void }) {
  const api = useMemo(() => makeEditApi(rowId), [rowId]);
  return <EditContainer api={api} onApplied={onApplied} onClose={onClose} />;
}

/** Secondary row actions behind one button (narrow widths); arrows move, Escape returns to the button. */
export function MoreActions({ name, items }: { name: string; items: readonly RowAction[] }) {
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

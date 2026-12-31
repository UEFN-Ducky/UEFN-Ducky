import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { setVisibleInterval } from "../utils/visibleInterval";
import { createPortal } from "react-dom";
import { confirmFromHost } from "../contexts/ConfirmModalContext";
import { getApi, isRemote } from "../hooks/usePanelApi";
import { requestOpenSandboxTab } from "../navigation/openSandboxTab";
import { canShowSandboxApp, openSandboxAppWindow, requestOpenSandboxAppTab } from "../navigation/openSandboxAppTab";
import { popOrigin, useDropdownDismiss, useMenuPop } from "./DropdownPanel";
import { Icons } from "../icons/Icons";
import type { SandboxApp as PanelSandboxApp } from "../types/panel";
import { stopKey, useStopping, whileStopping } from "../utils/sandboxStopping";
import { plainName } from "../views/sandbox/plainName";
import { LocalServersSwitch, WallsFixButton, canAllowLocal, wallsFix, type SandboxWallsInfo } from "./SandboxSection";

/** What a row is (S8.7): an app a sandbox launched, or a container, compose stack, Kubernetes
 * pod file or cluster it runs. Rows without `kind` are apps. */
export type SandboxAppKind = "app" | "container" | "stack" | "kube" | "cluster";
export interface SandboxAppService {
  name: string;
  container?: string;
  image?: string;
  running?: boolean;
  ports?: number[];
}
/** An app or container row, plus how its sandbox is walled (S8.4). */
export type SandboxApp = PanelSandboxApp & SandboxWallsInfo & {
  kind?: SandboxAppKind;
  /** Ports the person can open on this PC (a stack's published ones). */
  open_ports?: number[];
  services?: SandboxAppService[];
  /** Shared networks the sandbox joined. */
  networks?: string[];
  container?: string;
  image?: string;
};
/** S8.7's stop for container kinds; it keeps the container. */
interface ContainerApi {
  sandbox_stop_container?(conv_id: string, name: string): Promise<{ ok: boolean; error?: string }>;
}

const isApp = (a: SandboxApp) => !a.kind || a.kind === "app";
/** What the row reads: an app's name is the agent's own, a container's has Ducky's `ducky-<chat>-` in front. */
const shownName = (a: SandboxApp) => (isApp(a) ? a.name : plainName(a.name, a.conv_id));
const CLUSTER_STOP = "Stop or remove a cluster on its Kubernetes page.";
/** Running and stoppable from the menu (a cluster can only be removed). */
const canStop = (a: SandboxApp) => a.running && a.kind !== "cluster";
/** The port to open from this PC: S3.7's `open_ports` (an empty list = no way in through the
 * walls), else the app's own. None while stopped: its old port is stale. */
const openPort = (a: SandboxApp): number | undefined => (a.running ? (a.open_ports ?? a.ports ?? [])[0] : undefined);
/** A row the Sandbox tab's project dashboard (S8.36) shows. */
const isProject = (a: SandboxApp) => a.kind === "stack" || a.kind === "kube";
type Reply = { ok?: boolean; error?: string } | null | undefined;
const failed = (r: PromiseSettledResult<Reply>) => r.status === "rejected" || r.value?.ok === false;
const why = (r: PromiseSettledResult<Reply>) =>
  r.status === "rejected" ? String((r.reason as Error)?.message ?? r.reason) : r.value?.error || "it failed";
function kindLabel(a: SandboxApp): string {
  if (isApp(a)) return "";
  if (a.kind === "stack") {
    const n = a.services?.length ?? 0;
    return `stack · ${n} service${n === 1 ? "" : "s"}`;
  }
  return a.kind ?? "";
}
const KIND_ICON: Record<Exclude<SandboxAppKind, "app">, typeof Icons.Box> = {
  container: Icons.Box,
  stack: Icons.Layers,
  kube: Icons.Helm,
  cluster: Icons.Helm,
};

const MENU_WIDTH = 440;
const FILTERS = [
  { id: "all", label: "All" },
  { id: "running", label: "Running" },
  { id: "stopped", label: "Stopped" },
] as const;
type Filter = (typeof FILTERS)[number]["id"];
const MENU_GAP = 6;
const POLL_OPEN_MS = 5000;
// Closed, the list only needs to keep the running badge roughly current.
const POLL_CLOSED_MS = 30000;

/** The app's own favicon while it runs, else the last screenshot of it, else a box. */
function AppIcon({ app }: { app: SandboxApp }) {
  const port = openPort(app);
  const sources = isApp(app) ? [app.running && port ? `http://localhost:${port}/favicon.ico` : "", app.picture]
    .filter(Boolean) : [];
  const key = sources.join("|");
  const [at, setAt] = useState(0);
  useEffect(() => setAt(0), [key]);
  const src = sources[at];
  if (app.kind && app.kind !== "app") {
    // A kind this build doesn't know gets a box, never an undefined element (React #130).
    const KindIcon = (KIND_ICON as Record<string, typeof Icons.Box | undefined>)[app.kind] ?? Icons.Box;
    return <span className={`sandbox-app-icon sandbox-app-icon--${app.kind}`} aria-hidden="true"><KindIcon /></span>;
  }
  return src ? (
    <img className="sandbox-app-icon" src={src} alt="" draggable={false} onError={() => setAt((i) => i + 1)} />
  ) : (
    <span className="sandbox-app-icon"><Icons.Box /></span>
  );
}

/** What Tab reaches inside `root`, in order. */
function focusables(root: HTMLElement): HTMLElement[] {
  return Array.from(root.querySelectorAll<HTMLElement>("button:not([disabled]), input:not([disabled]), [tabindex]:not([tabindex='-1'])"));
}

/** Tab and Shift+Tab go round the menu instead of leaving it for the page behind. */
export function cycleTab(e: { key: string; shiftKey: boolean; currentTarget: HTMLElement; preventDefault: () => void }): void {
  if (e.key !== "Tab") return;
  const all = focusables(e.currentTarget);
  if (!all.length) return;
  const at = all.indexOf(document.activeElement as HTMLElement);
  if (e.shiftKey ? at <= 0 : at === all.length - 1) {
    e.preventDefault();
    all[e.shiftKey ? all.length - 1 : 0].focus();
  }
}

/** Header menu of every app a sandbox built, in any chat: open, run, stop, delete. Always shown. */
export function SandboxAppsDropdown() {
  const [apps, setApps] = useState<SandboxApp[]>([]);
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState("");
  const stoppingNow = useStopping();
  const isStopping = (a: SandboxApp) => a.running && stoppingNow.has(stopKey(a.conv_id, a.name));
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState<Filter>("all");
  /** Ticked apps (`conv:name`) for Stop / Delete on several at once. */
  const [selected, setSelected] = useState<ReadonlySet<string>>(new Set());
  const [anchor, setAnchor] = useState("");
  const [menuPos, setMenuPos] = useState<{ top: number; left: number } | null>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  const pop = useMenuPop(open);
  const close = useCallback(() => setOpen(false), []);
  useDropdownDismiss(open, close, menuRef, triggerRef);
  /** What the last action could not do (kept until the next action). */
  const [problem, setProblem] = useState("");
  // Focus goes back to the Apps button when the menu closes with focus inside it (or nowhere).
  const wasOpen = useRef(false);
  useEffect(() => {
    if (wasOpen.current && !open) {
      const active = document.activeElement;
      if (!active || active === document.body || menuRef.current?.contains(active)) triggerRef.current?.focus();
    }
    wasOpen.current = open;
  }, [open]);
  // Opening it puts focus in it (S9.23): the menu is portaled to the page's end, so focus left
  // on Apps made Tab walk the page behind it. The search box takes it when there is one.
  useEffect(() => {
    const menu = menuRef.current;
    if (!open || !menu || menu.contains(document.activeElement)) return;
    (focusables(menu)[0] ?? menu).focus();
  }, [open, menuPos, pop.mounted]);

  // Revision check: only the newest list request may set the rows, and a local change (a row
  // removed) outdates every request still in flight, so a slow poll never brings it back.
  // ponytail: sandbox_apps carries no generation yet; use the reply's once it does.
  const revision = useRef(0);
  const refresh = useCallback(async () => {
    const mine = ++revision.current;
    const got = await Promise.resolve(getApi()?.sandbox_apps?.()).catch(() => null);
    if (got?.ok && mine === revision.current) setApps(got.apps ?? []);
  }, []);
  const dropSandboxes = (convs: string[]) => {
    revision.current += 1;
    setApps((prev) => prev.filter((a) => !convs.includes(a.conv_id)));
    setSelected((prev) => new Set([...prev].filter((id) => !convs.some((c) => id.startsWith(`${c}:`)))));
  };

  useEffect(() => {
    void refresh();
    return setVisibleInterval(() => void refresh(), open ? POLL_OPEN_MS : POLL_CLOSED_MS);
  }, [open, refresh]);

  useLayoutEffect(() => {
    if (!open || !triggerRef.current) return;
    const rect = triggerRef.current.getBoundingClientRect();
    setMenuPos({ top: rect.bottom + MENU_GAP, left: Math.max(8, Math.min(rect.right - MENU_WIDTH, window.innerWidth - MENU_WIDTH - 8)) });
  }, [open]);

  const act = async (key: string, work: () => Promise<unknown> | undefined) => {
    setBusy(key);
    setProblem("");
    try {
      const got = (await work()) as Reply;
      if (got && typeof got === "object" && got.ok === false) setProblem(got.error || "That didn't work.");
    } catch (e) {
      setProblem(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy("");
      void refresh();
    }
  };
  // front: the person's own click brings the Browser tab up (an agent's open stays behind their tab).
  const openHere = (port: number) => void getApi()?.plugin_call?.("browser", "open_page", { url: `localhost:${port}`, front: true });
  /** What its own tab and window are named by. */
  const refOf = (a: SandboxApp) => ({ conv_id: a.conv_id, kind: a.kind ?? "app", name: a.name });
  const ownTab = canShowSandboxApp();
  const openOutside = (port: number) => void getApi()?.open_external_url?.(`http://localhost:${port}`);
  // Stop with each row's own method: apps by pid, container kinds by name (kept, not removed).
  const stopRow = (a: SandboxApp) =>
    isApp(a)
      ? getApi()?.sandbox_stop_program?.(a.conv_id, a.pid)
      : (getApi() as ContainerApi | null | undefined)?.sandbox_stop_container?.(a.conv_id, a.name);
  /** Its rows say "stopping" until the list has their new state. */
  const stopAll = (key: string, rows: SandboxApp[], work: () => Promise<unknown> | undefined) =>
    void whileStopping(rows.map((a) => stopKey(a.conv_id, a.name)), async () => {
      await act(key, work);
      await refresh();
    });
  /** The Sandbox tab on this row: its logs, or its project on the dashboard (S8.36). */
  const openInTab = (a: SandboxApp, pane: "logs" | "stacks") => {
    requestOpenSandboxTab({ conv_id: a.conv_id, name: a.name, pane });
    setOpen(false);
  };
  const remove = async (app: SandboxApp) => {
    const mates = apps.filter((a) => a.conv_id === app.conv_id && appId(a) !== appId(app));
    const others = mates.map(shownName);
    // The header also renders outside the modal provider (focus view, tests): no dialog, no delete.
    const ok = await confirmFromHost({
      title: `Delete ${shownName(app)}?`,
      message: `Stops it and deletes the sandbox it was built in${others.length ? ` (with ${others.join(", ")})` : ""}, with its local files.${keptNote([app, ...mates])} Your projects don't change.`,
      confirmLabel: "Delete",
      danger: true,
    }).catch(() => false);
    if (!ok) return;
    await act(`del-${app.conv_id}`, async () => {
      const got = await getApi()?.sandbox_delete?.(app.conv_id);
      if (got?.ok) dropSandboxes([app.conv_id]);
      return got;
    });
  };

  const removeMany = async (picked: SandboxApp[]) => {
    const convs = [...new Set(picked.map((a) => a.conv_id))];
    const names = new Set(picked.map((a) => a.name));
    // A sandbox goes as a whole, so its other apps go with the ticked one.
    const others = apps.filter((a) => convs.includes(a.conv_id) && !names.has(a.name)).map(shownName);
    const ok = await confirmFromHost({
      title: `Delete ${picked.length} app${picked.length === 1 ? "" : "s"}?`,
      message: `Stops ${picked.length === 1 ? "it" : "them"} and deletes the sandbox${convs.length === 1 ? "" : "es"} they were built in${others.length ? ` (with ${others.join(", ")})` : ""}, with their local files.${keptNote(apps.filter((a) => convs.includes(a.conv_id)))} Your projects don't change.`,
      confirmLabel: "Delete",
      danger: true,
    }).catch(() => false);
    if (!ok) return;
    // Together: a slow delete never holds up the rest, and one that fails never stops them.
    // Each sandbox leaves the list (and the selection) as soon as its own delete is done;
    // the ones that failed stay ticked for another try.
    await act("bulk", async () => {
      const results = await Promise.allSettled(convs.map(async (conv) => {
        const got = (await getApi()?.sandbox_delete?.(conv)) as Reply;
        if (got?.ok !== false) dropSandboxes([conv]);
        return got;
      }));
      const bad = results.flatMap((r, i) => (failed(r) ? [`${convs[i]}: ${why(r)}`] : []));
      if (bad.length) setProblem(`Couldn't delete ${bad.length}: ${bad.join("; ")}`);
    });
  };

  const stopMany = (picked: SandboxApp[]) => {
    const rows = picked.filter((a) => canStop(a) && !isStopping(a));
    // Together: one that takes long to end never holds up the rest.
    stopAll("bulk", rows, async () => {
      const results = await Promise.allSettled(rows.map(async (a) => (await stopRow(a)) as Reply));
      const bad = results.flatMap((r, i) => (failed(r) ? [`${shownName(rows[i])}: ${why(r)}`] : []));
      if (bad.length) setProblem(`Couldn't stop ${bad.length}: ${bad.join("; ")}`);
    });
  };
  // Named data (volumes) outlives a delete from this menu; the Sandbox tab removes it.
  const keptNote = (rows: SandboxApp[]) =>
    rows.some((a) => !isApp(a)) ? " Named volumes stay: remove them in the Sandbox tab." : "";

  // S8.5's prompt: offered here too when an app's sandbox is unwalled for want of WSL.
  const wslFix = apps.some((a) => a.walls === false && wallsFix(a.walls_why) === "wsl");
  const running = apps.filter((a) => a.running).length;
  const title = running ? `Apps · ${running} running` : "Apps";
  const q = query.trim().toLowerCase();
  const shown = apps.filter((a) =>
    (filter === "all" || a.running === (filter === "running")) &&
    (!q || a.name.toLowerCase().includes(q) || (a.chat ?? "").toLowerCase().includes(q)));
  const counts: Record<Filter, number> = { all: apps.length, running, stopped: apps.length - running };
  function appId(a: SandboxApp) {
    return isApp(a) ? `${a.conv_id}:${a.name}` : `${a.conv_id}:${a.kind}:${a.name}`;
  }
  // Only what is on screen: a filter never hides an app that a bulk delete would take.
  const picked = shown.filter((a) => selected.has(appId(a)));
  const toggle = (id: string, range: boolean) => {
    setSelected((prev) => {
      const next = new Set(prev);
      const ids = shown.map(appId);
      const from = ids.indexOf(anchor);
      const to = ids.indexOf(id);
      if (range && from >= 0 && to >= 0) {
        for (const x of ids.slice(Math.min(from, to), Math.max(from, to) + 1)) next.add(x);
      } else if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
    setAnchor(id);
  };
  const menu = pop.mounted && menuPos ? (
    <div ref={menuRef} role="dialog" aria-label="Apps you built" tabIndex={-1} onKeyDown={(e) => cycleTab(e)}
      className={`terminal-header-menu terminal-header-menu--portaled sandbox-apps-menu no-drag menu-pop${pop.closing ? " is-closing" : ""}`}
      style={{ top: menuPos.top, left: menuPos.left, width: MENU_WIDTH, transformOrigin: popOrigin(triggerRef.current, menuPos) }}>
      <div className="sandbox-apps-head">
        <div className="sandbox-apps-title">
          <Icons.Grid />
          <span>Apps you built</span>
          {!isRemote() ? (
            <button type="button" className="sandbox-apps-selection-btn sandbox-apps-open-tab"
              onClick={() => { requestOpenSandboxTab(); setOpen(false); }}>
              <Icons.FullScreen /> Open Sandbox
            </button>
          ) : null}
        </div>
        {wslFix ? (
          <div className="sandbox-apps-walls">
            <span>Sandboxes here aren't walled: this PC needs WSL.</span>
            <WallsFixButton fix="wsl" onDone={() => void refresh()} />
          </div>
        ) : null}
        {problem ? <div className="sandbox-apps-problem" role="alert">{problem}</div> : null}
        {apps.length ? (<>
        <input className="sandbox-apps-search" type="search" placeholder="Search apps or chats…" value={query}
          aria-label="Search apps" autoFocus onChange={(e) => setQuery(e.target.value)} />
        <div className="sandbox-apps-filters" role="group" aria-label="Filter apps">
          {FILTERS.map((f) => (
            <button key={f.id} type="button" aria-pressed={filter === f.id}
              className={`sandbox-apps-filter${filter === f.id ? " is-active" : ""}`} onClick={() => setFilter(f.id)}>
              {f.label} <span className="sandbox-apps-filter-count">{counts[f.id]}</span>
            </button>
          ))}
        </div>
        {picked.length ? (
          <div className="sandbox-apps-selection" role="toolbar" aria-label="Selected apps">
            <span className="sandbox-apps-selection-count">{picked.length} selected</span>
            {picked.length < shown.length ? (
              <button type="button" className="sandbox-apps-selection-btn"
                onClick={() => setSelected(new Set(shown.map(appId)))}>Select all</button>
            ) : null}
            {picked.some(canStop) ? (
              <button type="button" className="sandbox-apps-selection-btn" disabled={busy === "bulk"}
                onClick={() => stopMany(picked)}>
                <Icons.Stop /> Stop
              </button>
            ) : null}
            <button type="button" className="sandbox-apps-selection-btn is-danger" disabled={busy === "bulk"}
              onClick={() => void removeMany(picked)}>
              <Icons.Trash /> Delete {picked.length}
            </button>
            <button type="button" className="terminal-header-item-close icon-btn no-drag" title="Clear selection"
              aria-label="Clear selection" onClick={() => setSelected(new Set())}>
              <Icons.Close />
            </button>
          </div>
        ) : null}
        </>) : null}
      </div>
      <div className="terminal-header-list sandbox-apps-list">
        {!apps.length ? (
          <div className="sandbox-apps-empty">
            <span className="sandbox-app-icon"><Icons.Grid /></span>
            <strong>No apps yet</strong>
            <span>When a chat builds and runs an app in its sandbox, it shows up here to open, run, stop or delete.</span>
          </div>
        ) : !shown.length ? <p className="terminal-header-empty">No apps match.</p> : null}
        {shown.map((app) => {
          const id = appId(app);
          const stopping = isStopping(app);
          const port = stopping ? undefined : openPort(app);
          const label = kindLabel(app);
          return (
            <div key={id}
              className={`terminal-header-item sandbox-app-row${app.running ? " is-running" : ""}${stopping ? " is-stopping" : ""}${selected.has(id) ? " is-selected" : ""}${picked.length ? " is-selecting" : ""}`}>
              <input type="checkbox" className="sandbox-app-check" checked={selected.has(id)}
                aria-label={`Select ${shownName(app)}`}
                onChange={(e) => toggle(id, (e.nativeEvent as MouseEvent).shiftKey)} />
              <button type="button" className="terminal-header-item-main" disabled={!port}
                title={port ? (ownTab ? "Open in its own tab" : `Open localhost:${port} in the Browser tab`)
                  : stopping ? "Stopping…" : app.running ? "Its port can't be reached from this PC" : "Run it to open it"}
                onClick={() => {
                  if (!port) return;
                  if (!requestOpenSandboxAppTab(refOf(app), shownName(app))) openHere(port);
                  setOpen(false);
                }}>
                <AppIcon app={app} />
                <span className="sandbox-app-text">
                  <span className="terminal-header-item-name">
                    {shownName(app)}
                    {app.walls === "vm" ? (
                      <span className="sandbox-app-tag is-vm" aria-label="Linux VM" title="Walled in Ducky's Linux VM">VM</span>
                    ) : app.walls === false ? (
                      <span className="sandbox-app-tag is-warning" aria-label="Not walled" title={app.walls_why || "Not walled"}>
                        Not walled
                      </span>
                    ) : null}
                    {app.networks?.length ? (
                      <span className="sandbox-app-tag is-shared" title="This sandbox joined a shared network">
                        shared: {app.networks.join(", ")}
                      </span>
                    ) : null}
                  </span>
                  <span className="terminal-header-item-owner">
                    {label ? `${label} · ` : ""}
                    {stopping ? <span role="status">stopping…</span> : app.running ? `running${app.ports?.[0] ? ` · :${app.ports[0]}` : ""}` : "stopped"}
                    {app.chat ? ` · ${app.chat}` : ""}
                  </span>
                </span>
              </button>
              <button type="button" className="terminal-header-item-close icon-btn no-drag" title="Logs: opens the Sandbox tab"
                aria-label={`Logs of ${shownName(app)}`} onClick={() => openInTab(app, "logs")}>
                <Icons.List />
              </button>
              {port && ownTab ? (
                <button type="button" className="terminal-header-item-close icon-btn no-drag" title="Open in its own window"
                  aria-label={`Open ${shownName(app)} in its own window`}
                  onClick={() => { openSandboxAppWindow(refOf(app), shownName(app)); setOpen(false); }}>
                  <Icons.WindowRestore />
                </button>
              ) : null}
              {port ? (
                <button type="button" className="terminal-header-item-close icon-btn no-drag" title="Open in your browser"
                  aria-label={`Open ${shownName(app)} in your browser`} onClick={() => openOutside(port)}>
                  <Icons.Globe />
                </button>
              ) : null}
              {app.running && app.open_ports?.length === 0 && canAllowLocal(app) ? (
                <LocalServersSwitch convId={app.conv_id} on={!!app.local_servers} onDone={() => void refresh()}
                  onError={setProblem} />
              ) : null}
              {isProject(app) ? (
                <button type="button" className="terminal-header-item-close icon-btn no-drag" title="Open its project dashboard"
                  aria-label={`Open project ${shownName(app)}`} onClick={() => openInTab(app, "stacks")}>
                  <Icons.Layers />
                </button>
              ) : null}
              {app.running ? (
                <button type="button" className="terminal-header-item-close icon-btn no-drag"
                  title={app.kind === "cluster" ? CLUSTER_STOP : stopping ? "Stopping…" : "Stop"}
                  aria-label={`Stop ${shownName(app)}`} disabled={busy === id || stopping || app.kind === "cluster"}
                  onClick={() => stopAll(id, [app], () => stopRow(app))}>
                  <Icons.Stop />
                </button>
              ) : isApp(app) ? (
                <button type="button" className="terminal-header-item-close icon-btn no-drag" title="Run"
                  aria-label={`Run ${shownName(app)}`} disabled={busy === id}
                  onClick={() => void act(id, () => getApi()?.sandbox_relaunch?.(app.conv_id, app.name))}>
                  <Icons.Play />
                </button>
              ) : null}
              <button type="button" className="terminal-header-item-close icon-btn no-drag" title="Delete"
                aria-label={`Delete ${shownName(app)}`} disabled={busy === `del-${app.conv_id}`}
                onClick={() => void remove(app)}>
                <Icons.Trash />
              </button>
            </div>
          );
        })}
      </div>
    </div>
  ) : null;

  return (
    <div className="terminal-header-root">
      <button ref={triggerRef} type="button" title={title} aria-label={title}
        className={`connection-status-btn terminal-header-trigger${open ? " is-active" : ""}${running ? " has-terminals" : ""}`}
        onClick={() => setOpen(!open)}>
        <Icons.Grid />
        {running ? <span className="terminal-header-badge">{running}</span> : null}
      </button>
      {menu ? createPortal(menu, document.body) : null}
    </div>
  );
}

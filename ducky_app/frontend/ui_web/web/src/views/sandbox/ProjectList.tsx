// Projects page of the Sandbox tab: one row per project (a Compose stack, a
// run image or a Dockerfile build) with its services, owner chat, state,
// health, endpoints, CPU and RAM. It only reads what the shell lists: nothing
// here wakes the VM; Resume and Start are explicit commands.
import { useEffect, useMemo, useRef, useState } from "react";
import type { SandboxPageProps, SandboxRow } from "./pageContract";
import styles from "./ProjectList.module.css";

export type ProjectState = "running" | "stopped" | "saved" | "offline" | "failed" | "starting";

export interface ProjectService {
  id: string;
  name: string;
  state: ProjectState;
  health?: "healthy" | "unhealthy" | "starting";
  endpoints?: readonly string[];
  image?: string;
}

export interface ProjectRow extends SandboxRow {
  name: string;
  kind?: "compose" | "image" | "dockerfile";
  ownerChat?: string;
  /** Owner chat id, for search and the chat link. */
  ownerChatId?: string;
  state: ProjectState;
  health?: "healthy" | "unhealthy" | "starting";
  /** "localhost:8080" style; searched by port. */
  endpoints?: readonly string[];
  /** A lone container's image. */
  image?: string;
  cpuPct?: number;
  memMb?: number;
  services?: readonly ProjectService[];
  /** ISO time the project was last seen running (offline and stale rows). */
  lastSeen?: string;
  /** The list reply is older than the engine's last change. */
  stale?: boolean;
  error?: string;
  /** Last lines of the failing service's log. */
  logTail?: string;
}

/** What a create command will download and where it runs, shown before it starts. */
export interface ProjectSetup {
  target: string;
  sizeMb?: number;
  available: boolean;
  /** Why it isn't available, and the fix. */
  reason?: string;
}

/** A bulk run that only partly worked rejects with this; the rest succeeded. */
export class BulkError extends Error {
  constructor(readonly failedIds: readonly string[], message = "Some projects failed") {
    super(message);
    this.name = "BulkError";
  }
}

export type ProjectFilter = "all" | "saved" | "running" | "stopped" | "problems";
const FILTERS: readonly ProjectFilter[] = ["all", "saved", "running", "stopped", "problems"];

/** Commands the shell maps to the backend. Clear never deletes data volumes: that is `delete-volumes` only. */
export const PROJECT_COMMANDS = {
  refresh: "refresh",
  start: "start",
  stop: "stop",
  restart: "restart",
  remove: "remove",
  resume: "resume",
  clear: "clear",
  deleteVolumes: "delete-volumes",
  runImage: "run-image",
  build: "build-dockerfile",
  compose: "open-compose",
  logs: "logs",
  stats: "stats",
  terminal: "terminal",
  details: "details",
} as const;

const BULK = [
  { id: PROJECT_COMMANDS.start, label: "Start" },
  { id: PROJECT_COMMANDS.stop, label: "Stop" },
  { id: PROJECT_COMMANDS.clear, label: "Clear" },
  { id: PROJECT_COMMANDS.deleteVolumes, label: "Delete data volumes" },
] as const;

const CREATE = [
  { id: PROJECT_COMMANDS.runImage, label: "Run image" },
  { id: PROJECT_COMMANDS.build, label: "Build from Dockerfile" },
  { id: PROJECT_COMMANDS.compose, label: "Open Compose project" },
] as const;

/** Start, Stop, Restart and Remove for a project (all its containers) or one container. */
const LIFECYCLE = [
  { id: PROJECT_COMMANDS.start, label: "Start" },
  { id: PROJECT_COMMANDS.stop, label: "Stop" },
  { id: PROJECT_COMMANDS.restart, label: "Restart" },
] as const;

/** Why a Compose project with no owner chat has no Start, Stop, Restart or Remove: its id would name no chat. */
export const NO_PROJECT_CHAT = "This project's chat isn't known, so Ducky can't start, stop or remove it from here.";

/** "shop (3 containers)" for a Compose project; a lone container's own name. */
export function projectTitle(r: ProjectRow): string {
  const n = r.services?.length ?? 0;
  return r.kind === "compose" ? `${r.name} (${n} container${n === 1 ? "" : "s"})` : r.name;
}

/** Deep link the Apps menu opens: the Sandbox tab's Projects page with one project focused. */
export function projectDeepLink(projectId: string): string {
  return `#/sandbox/stacks?project=${encodeURIComponent(projectId)}`;
}

/** The project id a deep link names, or null. */
export function projectFromHash(hash: string): string | null {
  const q = hash.indexOf("?");
  if (q < 0 || !hash.slice(0, q).endsWith("/sandbox/stacks")) return null;
  return new URLSearchParams(hash.slice(q + 1)).get("project");
}

export function isProblem(r: ProjectRow): boolean {
  return r.state === "failed" || r.health === "unhealthy" || !!r.error || !!r.services?.some((s) => s.state === "failed" || s.health === "unhealthy");
}

export function matchesFilter(r: ProjectRow, f: ProjectFilter): boolean {
  switch (f) {
    case "all":
      return true;
    case "problems":
      return isProblem(r);
    case "running":
      return r.state === "running" || r.state === "starting";
    case "stopped":
      return r.state === "stopped" || r.state === "offline";
    case "saved":
      return r.state === "saved";
  }
}

/** Search by project or service name, port or owner chat. */
export function matchesQuery(r: ProjectRow, query: string): boolean {
  const q = query.trim().toLowerCase();
  if (!q) return true;
  const hay = [
    r.name,
    r.ownerChat,
    r.ownerChatId,
    ...(r.endpoints ?? []),
    ...(r.services ?? []).flatMap((s) => [s.name, ...(s.endpoints ?? [])]),
  ];
  return hay.some((h) => h?.toLowerCase().includes(q));
}

export function lastSeenText(iso: string | undefined, now = Date.now()): string {
  if (!iso) return "never seen";
  const t = Date.parse(iso);
  if (Number.isNaN(t)) return "never seen";
  const min = Math.max(0, Math.round((now - t) / 60_000));
  if (min < 1) return "last seen just now";
  if (min < 60) return `last seen ${min} min ago`;
  const h = Math.round(min / 60);
  return h < 48 ? `last seen ${h} h ago` : `last seen ${Math.round(h / 24)} days ago`;
}

// View state that survives a restart: filter, search and expanded rows.
export const VIEW_KEY = "ducky.sandbox.projects.view";
interface ViewState {
  filter: ProjectFilter;
  query: string;
  expanded: string[];
}
function readView(): ViewState {
  try {
    const v = JSON.parse(localStorage.getItem(VIEW_KEY) ?? "null") as Partial<ViewState> | null;
    return {
      filter: FILTERS.includes(v?.filter as ProjectFilter) ? (v!.filter as ProjectFilter) : "all",
      query: typeof v?.query === "string" ? v.query : "",
      expanded: Array.isArray(v?.expanded) ? v!.expanded.filter((x) => typeof x === "string") : [],
    };
  } catch {
    return { filter: "all", query: "", expanded: [] };
  }
}

const cx = (...names: Array<string | false | undefined>) => names.filter(Boolean).join(" ");
const c = (k: string) => (styles as Record<string, string | undefined>)[k];

export interface ProjectListProps extends SandboxPageProps {
  /** Setup the create commands need; unknown until the shell asks the engine. */
  setup?: ProjectSetup;
  /** Hash to read a deep link from; defaults to the window's. */
  hash?: string;
}

export default function ProjectList(props: ProjectListProps) {
  const { load, error, rowState, onSelect, runCommand, narrow, captureFocus, setup } = props;
  const rows = props.rows as readonly ProjectRow[];
  const [view, setView] = useState<ViewState>(readView);
  const [bulk, setBulk] = useState<null | { cmd: string; label: string; ids: string[] }>(null);
  const [create, setCreate] = useState<null | { cmd: string; label: string }>(null);
  const [failed, setFailed] = useState<null | { cmd: string; label: string; ids: string[]; message: string }>(null);
  const restoreFocus = useRef<null | (() => void)>(null);
  const focusedLink = useRef<string | null>(null);
  const rowRefs = useRef(new Map<string, HTMLElement>());

  useEffect(() => {
    try {
      localStorage.setItem(VIEW_KEY, JSON.stringify(view));
    } catch {
      // ponytail: storage full or blocked; the view just won't survive a restart.
    }
  }, [view]);

  // Deep link: expand the named project once it is listed and bring it into view.
  const linked = projectFromHash(props.hash ?? (typeof window === "undefined" ? "" : window.location.hash));
  useEffect(() => {
    if (!linked || focusedLink.current === linked || !rows.some((r) => r.id === linked)) return;
    focusedLink.current = linked;
    setView((v) => ({ ...v, filter: "all", query: "", expanded: v.expanded.includes(linked) ? v.expanded : [...v.expanded, linked] }));
    rowRefs.current.get(linked)?.scrollIntoView?.({ block: "nearest" });
  }, [linked, rows]);

  const shown = useMemo(
    () => rows.filter((r) => matchesFilter(r, view.filter) && matchesQuery(r, view.query)),
    [rows, view.filter, view.query],
  );
  const expanded = new Set(view.expanded);
  const selected = rowState.selected;
  const selectedIds = rows.filter((r) => selected.has(r.id)).map((r) => r.id);

  const toggleExpanded = (id: string) =>
    setView((v) => ({ ...v, expanded: v.expanded.includes(id) ? v.expanded.filter((x) => x !== id) : [...v.expanded, id] }));
  const toggleSelected = (id: string) =>
    onSelect(selected.has(id) ? selectedIds.filter((x) => x !== id) : [...selectedIds, id]);

  const openModal = () => {
    restoreFocus.current = captureFocus();
  };
  const closeModal = () => {
    restoreFocus.current?.();
    restoreFocus.current = null;
  };

  // Run on a scope; successful ids leave the selection, failed ones stay with Retry.
  async function runScope(cmd: string, label: string, ids: string[]) {
    try {
      await runCommand(cmd, ids);
      setFailed(null);
      onSelect(selectedIds.filter((x) => !ids.includes(x)));
    } catch (e) {
      const failedIds = e instanceof BulkError ? e.failedIds.filter((x) => ids.includes(x)) : ids;
      setFailed({ cmd, label, ids: failedIds, message: (e as Error).message });
      onSelect(failedIds);
    }
  }

  // One row's command, or a page command with no rows (id ""). Failures show on the row after the reload.
  const run = (cmd: string, id: string) => {
    void runCommand(cmd, id ? [id] : []).catch(() => {});
  };

  const status =
    load === "offline" ? "Engine offline" : load === "error" ? "Engine error" : load === "loading" ? "Checking engine" : "Engine ready";
  const running = rows.filter((r) => r.state === "running").length;
  const problems = rows.filter(isProblem).length;

  return (
    <section className={cx(c("root"), narrow && c("narrow"))} aria-label="Projects">
      <header className={c("header")}>
        <span className={cx(c("engine"), c(`engine-${load}`))} role="status" data-testid="engine-status">
          {status}
        </span>
        {load === "ready" && (
          <span className={c("activity")} data-testid="activity">
            {rows.length} project{rows.length === 1 ? "" : "s"} · {running} running · {problems} problem{problems === 1 ? "" : "s"}
          </span>
        )}
        <div className={c("create")} role="toolbar" aria-label="New project">
          {CREATE.map((a) => (
            <button
              key={a.id}
              type="button"
              onClick={() => {
                openModal();
                setCreate({ cmd: a.id, label: a.label });
              }}
            >
              {a.label}
            </button>
          ))}
        </div>
      </header>

      <div className={c("filters")}>
        <input
          type="search"
          aria-label="Search projects by name, port or chat"
          placeholder="Search name, port or chat"
          value={view.query}
          onChange={(e) => setView((v) => ({ ...v, query: e.target.value }))}
        />
        <div role="group" aria-label="Filter">
          {FILTERS.map((f) => (
            <button
              key={f}
              type="button"
              aria-pressed={view.filter === f}
              className={cx(view.filter === f && c("active"))}
              onClick={() => setView((v) => ({ ...v, filter: f }))}
            >
              {f[0].toUpperCase() + f.slice(1)}
            </button>
          ))}
        </div>
      </div>

      {selectedIds.length > 0 && (
        <div className={c("bulk")} role="toolbar" aria-label="Selected projects">
          <span>{selectedIds.length} selected</span>
          {BULK.map((b) => (
            <button
              key={b.id}
              type="button"
              className={cx(b.id !== PROJECT_COMMANDS.start && b.id !== PROJECT_COMMANDS.stop && c("danger"))}
              onClick={() => {
                openModal();
                setBulk({ cmd: b.id, label: b.label, ids: selectedIds });
              }}
            >
              {b.label}
            </button>
          ))}
        </div>
      )}

      {failed && (
        <div className={c("failed")} role="alert">
          <span>
            {failed.label} failed for {failed.ids.length} project{failed.ids.length === 1 ? "" : "s"}: {failed.message}
          </span>
          <button type="button" onClick={() => void runScope(failed.cmd, failed.label, failed.ids)}>
            Retry
          </button>
          <button type="button" onClick={() => setFailed(null)}>
            Dismiss
          </button>
        </div>
      )}

      {load === "loading" && rows.length === 0 && <p className={c("note")}>Loading projects…</p>}
      {load === "offline" && (
        <div className={c("note")} role="alert">
          <p>The sandbox engine is offline. Saved projects stay listed; nothing starts until you resume one.</p>
          <button type="button" onClick={() => run(PROJECT_COMMANDS.refresh, "")}>
            Try again
          </button>
        </div>
      )}
      {load === "error" && (
        <div className={c("note")} role="alert">
          <p>Couldn't list projects: {error ?? "unknown error"}</p>
          <button type="button" onClick={() => run(PROJECT_COMMANDS.refresh, "")}>
            Try again
          </button>
        </div>
      )}
      {load === "ready" && rows.length === 0 && (
        <div className={c("note")} data-testid="empty">
          <p>No projects yet. Run an image, build a Dockerfile or open a Compose project to start one.</p>
        </div>
      )}
      {load === "ready" && rows.length > 0 && shown.length === 0 && <p className={c("note")}>No projects match.</p>}

      {shown.length > 0 && (
        <ul className={c("list")} aria-label="Project list" data-testid="projects">
          {shown.map((r) => {
            const open = expanded.has(r.id);
            const pending = rowState.pending.get(r.id);
            const problem = isProblem(r);
            const noChat = r.kind === "compose" && !r.ownerChatId;
            return (
              <li
                key={r.id}
                ref={(el) => {
                  if (el) rowRefs.current.set(r.id, el);
                  else rowRefs.current.delete(r.id);
                }}
                className={cx(c("row"), problem && c("problem"), r.stale && c("stale"))}
                data-testid={`project-${r.id}`}
                data-state={r.state}
              >
                <div className={c("line")}>
                  <input
                    type="checkbox"
                    aria-label={`Select ${r.name}`}
                    checked={selected.has(r.id)}
                    onChange={() => toggleSelected(r.id)}
                  />
                  <button
                    type="button"
                    className={c("toggle")}
                    aria-expanded={open}
                    aria-label={`${open ? "Collapse" : "Expand"} ${r.name}`}
                    onClick={() => toggleExpanded(r.id)}
                  >
                    {open ? "▾" : "▸"}
                  </button>
                  <span className={c("name")}>{projectTitle(r)}</span>
                  <span className={cx(c("state"), c(`state-${r.state}`))}>{pending ? `${pending}…` : r.state}</span>
                  {r.image && <span className={c("image")}>{r.image}</span>}
                  {r.health && <span className={c("health")}>{r.health}</span>}
                  {r.ownerChat && <span className={c("chat")}>{r.ownerChat}</span>}
                  {r.endpoints?.map((e) => (
                    <span key={e} className={c("endpoint")}>
                      {e}
                    </span>
                  ))}
                  {r.cpuPct !== undefined && <span className={c("metric")}>CPU {Math.round(r.cpuPct)}%</span>}
                  {r.memMb !== undefined && <span className={c("metric")}>RAM {Math.round(r.memMb)} MB</span>}
                  {(r.state === "offline" || r.stale) && <span className={c("seen")}>{lastSeenText(r.lastSeen)}</span>}
                  {r.state === "offline" && (
                    <button type="button" disabled={!!pending} onClick={() => run(PROJECT_COMMANDS.resume, r.id)}>
                      Resume
                    </button>
                  )}
                </div>
                {(open || problem) && (r.error || r.logTail) && (
                  <div className={c("error")} data-testid={`problem-${r.id}`}>
                    {r.error && <p>{r.error}</p>}
                    {r.logTail && <pre>{r.logTail}</pre>}
                    <div className={c("actions")}>
                      <button type="button" disabled={!!pending} onClick={() => run(PROJECT_COMMANDS.start, r.id)}>
                        Restart
                      </button>
                      <button type="button" onClick={() => run(PROJECT_COMMANDS.logs, r.id)}>
                        Full log
                      </button>
                    </div>
                  </div>
                )}
                {open && (
                  <div className={c("detail")}>
                    <div className={c("actions")}>
                      {LIFECYCLE.map((a) => (
                        <button key={a.id} type="button" disabled={!!pending || noChat} title={noChat ? NO_PROJECT_CHAT : undefined}
                          onClick={() => run(a.id, r.id)}>
                          {a.label}
                        </button>
                      ))}
                      <button type="button" className={c("danger")} disabled={!!pending || noChat} title={noChat ? NO_PROJECT_CHAT : undefined}
                        onClick={() => {
                          openModal();
                          setBulk({ cmd: PROJECT_COMMANDS.remove, label: "Remove", ids: [r.id] });
                        }}>
                        Remove
                      </button>
                      <button type="button" onClick={() => run(PROJECT_COMMANDS.stats, r.id)}>Stats</button>
                      <button type="button" onClick={() => run(PROJECT_COMMANDS.logs, r.id)}>Logs</button>
                      <button type="button" onClick={() => run(PROJECT_COMMANDS.terminal, r.id)}>Terminal</button>
                      <button type="button" onClick={() => run(PROJECT_COMMANDS.details, r.id)}>Details</button>
                    </div>
                    {noChat && <p className={c("note")} data-testid={`no-chat-${r.id}`}>{NO_PROJECT_CHAT}</p>}
                    {r.services && r.services.length > 0 ? (
                      <ul className={c("services")} aria-label={`${r.name} services`}>
                        {r.services.map((s) => (
                          <li key={s.id} data-testid={`service-${s.id}`}>
                            <span className={c("name")}>{s.name}</span>
                            <span className={cx(c("state"), c(`state-${s.state}`))}>{s.state}</span>
                            {s.health && <span className={c("health")}>{s.health}</span>}
                            {s.image && <span className={c("image")}>{s.image}</span>}
                            {s.endpoints?.map((e) => (
                              <span key={e} className={c("endpoint")}>
                                {e}
                              </span>
                            ))}
                            <span className={c("actions")}>
                              {LIFECYCLE.map((a) => (
                                <button key={a.id} type="button" aria-label={`${a.label} ${s.name}`} onClick={() => run(a.id, s.id)}>
                                  {a.label}
                                </button>
                              ))}
                              <button type="button" aria-label={`Logs of ${s.name}`} onClick={() => run(PROJECT_COMMANDS.logs, s.id)}>
                                Logs
                              </button>
                              <button type="button" className={c("danger")} aria-label={`Remove ${s.name}`}
                                onClick={() => {
                                  openModal();
                                  setBulk({ cmd: PROJECT_COMMANDS.remove, label: "Remove", ids: [s.id] });
                                }}>
                                Remove
                              </button>
                            </span>
                          </li>
                        ))}
                      </ul>
                    ) : (
                      <p className={c("note")}>No services listed.</p>
                    )}
                  </div>
                )}
              </li>
            );
          })}
        </ul>
      )}

      {bulk && (
        <div className={c("modal")} role="dialog" aria-modal="true" aria-label={`${bulk.label} preview`}>
          <p>
            {bulk.label} {bulk.ids.length} project{bulk.ids.length === 1 ? "" : "s"}:
          </p>
          <ul data-testid="bulk-scope">
            {bulk.ids.map((id) => (
              <li key={id}>{rows.find((r) => r.id === id)?.name ?? rows.flatMap((r) => r.services ?? []).find((s) => s.id === id)?.name ?? id}</li>
            ))}
          </ul>
          {bulk.cmd === PROJECT_COMMANDS.clear && <p>Data volumes are kept. Delete them separately with Delete data volumes.</p>}
          {bulk.cmd === PROJECT_COMMANDS.deleteVolumes && <p>Only data volumes are deleted; the projects stay listed.</p>}
          <div className={c("actions")}>
            <button
              type="button"
              autoFocus
              onClick={() => {
                const b = bulk;
                setBulk(null);
                closeModal();
                void runScope(b.cmd, b.label, b.ids);
              }}
            >
              {bulk.label}
            </button>
            <button
              type="button"
              onClick={() => {
                setBulk(null);
                closeModal();
              }}
            >
              Cancel
            </button>
          </div>
        </div>
      )}

      {create && (
        <div className={c("modal")} role="dialog" aria-modal="true" aria-label={create.label}>
          <p>{create.label}</p>
          <dl data-testid="setup">
            <dt>Runs in</dt>
            <dd>{setup?.target ?? "Checking…"}</dd>
            <dt>Setup download</dt>
            <dd>{setup?.sizeMb === undefined ? "Unknown until checked" : setup.sizeMb === 0 ? "Nothing to download" : `${setup.sizeMb} MB`}</dd>
            <dt>Available</dt>
            <dd>{setup ? (setup.available ? "Yes" : `No: ${setup.reason ?? "not available on this PC"}`) : "Checking…"}</dd>
          </dl>
          <div className={c("actions")}>
            <button
              type="button"
              autoFocus
              disabled={!setup?.available}
              onClick={() => {
                const cmd = create.cmd;
                setCreate(null);
                closeModal();
                run(cmd, "");
              }}
            >
              Continue
            </button>
            <button
              type="button"
              onClick={() => {
                setCreate(null);
                closeModal();
              }}
            >
              Cancel
            </button>
          </div>
        </div>
      )}
    </section>
  );
}

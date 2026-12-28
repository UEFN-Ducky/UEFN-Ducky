import { lazy, Suspense, useCallback, useEffect, useState, useSyncExternalStore, type CSSProperties, type FormEvent, type ReactNode } from "react";
import { useTerminalsSettings } from "../../contexts/TerminalsSettingsContext";
import { getApi } from "../../hooks/usePanelApi";
import type { SandboxRefusal, SandboxRow, SandboxWall } from "../../types/panel";
import { failedCall } from "./sandboxApi";
import styles from "./TerminalTab.module.css";

// xterm loads only when a terminal first shows.
const TerminalPane = lazy(() =>
  import("../../terminal/TerminalPane").then((m) => ({ default: m.TerminalPane })),
);

/** A shell opened in a sandbox or container row (S8.16 `sandbox_shell`). */
export interface SandboxShell {
  session_id: string;
  ws_url: string;
  /** `linux_vm` = the shell runs in Ducky's Linux VM. */
  wall?: SandboxWall;
  title?: string;
  /** The container user it was opened as, when one was chosen. */
  user?: string;
  /** A shell from Ducky's image beside the container. */
  debug?: boolean;
}

/** What `sandbox_shell` takes for one shell; nothing given = the row's usual shell. */
export interface SandboxShellOptions {
  /** One more shell, even when the row has one open. */
  another?: boolean;
  user?: string;
  workdir?: string;
  env?: Record<string, string>;
}

/** Why S8.16 refused a shell; `reason` picks the fix the tab offers. */
export type SandboxShellRefusal = SandboxRefusal & {
  reason?: "stopped" | "no_walls" | "terminals_off" | "no_shell";
};

export type SandboxShellReply = ({ ok: true; generation?: number } & SandboxShell) | SandboxShellRefusal;
export type OpenSandboxShell = (rowId: string, options?: SandboxShellOptions) => Promise<SandboxShellReply>;
export type OpenDebugShell = (rowId: string) => Promise<SandboxShellReply>;
/** The row's open shells, oldest first; `null` = this Ducky can't tell. */
export type ListSandboxShells = (rowId: string) => Promise<SandboxShell[] | null>;
export type KillTerminal = (sessionId: string) => Promise<unknown>;

const TERMINALS_OFF = "Terminals are turned off in Settings.";
const DEBUG_NOTE = "The tools come from Ducky's image; the container's files are under /proc/1/root.";

const tooOld = (what: string): SandboxShellRefusal => ({ ok: false, code: "unsupported", error: `This Ducky can't open ${what} yet.`, fix: "Update Ducky." });

const defaultOpenShell: OpenSandboxShell = async (rowId, options) => {
  const api = getApi() as unknown as { sandbox_shell?: OpenSandboxShell } | null;
  if (!api?.sandbox_shell) return tooOld("sandbox terminals");
  return options ? api.sandbox_shell(rowId, options) : api.sandbox_shell(rowId);
};

const defaultOpenDebug: OpenDebugShell = async (rowId) => {
  const api = getApi() as unknown as { sandbox_debug_shell?: OpenDebugShell } | null;
  return api?.sandbox_debug_shell ? api.sandbox_debug_shell(rowId) : tooOld("debug shells");
};

const defaultListShells: ListSandboxShells = async (rowId) => {
  type Listed = { ok: boolean; terminals?: SandboxShell[] };
  const api = getApi() as unknown as { sandbox_terminals?: (rowId: string) => Promise<Listed> } | null;
  const reply = await api?.sandbox_terminals?.(rowId);
  return reply?.ok && reply.terminals ? reply.terminals : null;
};

const defaultKill: KillTerminal = async (sessionId) => getApi()?.terminal_kill(sessionId);

/** An open shell with its number in the row, which it keeps when another one closes. */
type OpenShell = SandboxShell & { n: number };

interface RowShells {
  shells: OpenShell[];
  /** The session the pane shows. */
  active: string;
  loading: boolean;
  refusal: SandboxShellRefusal | null;
  /** The last shell ended: the next one opens only when asked. */
  closed: boolean;
}

const EMPTY: RowShells = { shells: [], active: "", loading: false, refusal: null, closed: false };

// The rows' shells while the Sandbox tab is open: switching Logs/Terminal or rows keeps them.
const rows = new Map<string, RowShells>();
const listeners = new Set<() => void>();
// Raised when the tab forgets its shells: an answer from before is dropped.
let epoch = 0;

const rowOf = (rowId: string): RowShells => rows.get(rowId) ?? EMPTY;

function update(rowId: string, change: Partial<RowShells>): void {
  rows.set(rowId, { ...rowOf(rowId), ...change });
  listeners.forEach((listener) => listener());
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** The Sandbox tab calls this when it closes. The shells stay alive in the header's terminal list. */
export function forgetSandboxShells(): void {
  epoch += 1;
  rows.clear();
  listeners.forEach((listener) => listener());
}

/** `list` as the row's shells: known ones keep their number and wall, new ones get the next. */
function numbered(list: SandboxShell[], known: OpenShell[]): OpenShell[] {
  let last = Math.max(0, ...known.map((shell) => shell.n));
  return list.map((shell) => {
    const before = known.find((old) => old.session_id === shell.session_id);
    const n = before?.n ?? (shell.debug ? 0 : (last += 1));
    return { ...before, ...shell, n };
  });
}

async function addShell(rowId: string, open: () => Promise<SandboxShellReply>, extra: Partial<SandboxShell> = {}): Promise<boolean> {
  const asked = epoch;
  update(rowId, { loading: true, refusal: null, closed: false });
  let reply: SandboxShellReply;
  try {
    reply = await open();
  } catch (err: unknown) {
    reply = failedCall(err);
  }
  if (asked !== epoch) return false;
  if (!reply.ok) {
    update(rowId, { loading: false, refusal: reply });
    return false;
  }
  const { session_id, ws_url, wall, title } = reply;
  const { shells } = rowOf(rowId);
  const others = shells.filter((shell) => shell.session_id !== session_id);
  update(rowId, { loading: false, shells: [...others, ...numbered([{ session_id, ws_url, wall, title, ...extra }], shells)], active: session_id });
  return true;
}

/** The backend's list for the row; `null` when it can't tell. */
async function listed(rowId: string, list: ListSandboxShells): Promise<SandboxShell[] | null> {
  try {
    return (await list(rowId))?.filter((shell) => shell.session_id && shell.ws_url) ?? null;
  } catch {
    return null;
  }
}

/** The Terminal tab shows: the row's open shells, or its first one. */
async function enter(rowId: string, list: ListSandboxShells, open: OpenSandboxShell): Promise<void> {
  const before = rowOf(rowId);
  if (before.loading || before.closed) return;
  const asked = epoch;
  if (before.shells.length === 0) update(rowId, { loading: true, refusal: null });
  const found = await listed(rowId, list);
  if (asked !== epoch) return;
  if (before.shells.length === 0) {
    if (found?.length) {
      const shells = numbered(found, []);
      update(rowId, { loading: false, shells, active: shells[shells.length - 1].session_id });
    } else {
      await addShell(rowId, () => open(rowId));
    }
    return;
  }
  // Shells that ended meanwhile go; a list from before a New or Close says nothing.
  const now = rowOf(rowId);
  if (!found || now.loading || now.shells !== before.shells) return;
  const shells = numbered(found, now.shells);
  const active = shells.some((shell) => shell.session_id === now.active) ? now.active : shells[shells.length - 1]?.session_id ?? "";
  update(rowId, { shells, active, closed: shells.length === 0 });
}

const chosenChip: CSSProperties = { borderColor: "transparent", background: "var(--blue-dim)", color: "var(--blue)" };
const fieldStyle: CSSProperties = {
  padding: "5px 10px",
  border: "1px solid var(--border-light)",
  borderRadius: 8,
  background: "none",
  color: "var(--fg)",
  font: "inherit",
  fontSize: 12,
};

function chipLabel(row: TerminalTabProps["row"], shell: OpenShell): string {
  if (shell.debug) return "debug";
  const name = row.name.split(" › ").pop();
  return `${name} ${shell.n}${shell.user ? ` (${shell.user})` : ""}`;
}

export interface TerminalTabProps {
  row: Pick<SandboxRow, "id" | "name" | "kind" | "state">;
  /** True only while the Terminal tab shows. */
  visible: boolean;
  /** The row's wall, when known before the shell answers. */
  wall?: SandboxWall;
  /** Starts a stopped container (the refusal's fix). */
  onStart?: () => void;
  /** The walls badge's buttons, shown when walls are missing. */
  wallsFix?: ReactNode;
  openShell?: OpenSandboxShell;
  openDebug?: OpenDebugShell;
  listShells?: ListSandboxShells;
  killTerminal?: KillTerminal;
}

export function TerminalTab({
  row,
  visible,
  wall,
  onStart,
  wallsFix,
  openShell = defaultOpenShell,
  openDebug = defaultOpenDebug,
  listShells = defaultListShells,
  killTerminal = defaultKill,
}: TerminalTabProps) {
  const { enabled } = useTerminalsSettings();
  const rowId = row.id;
  const { shells, active, loading, refusal, closed } = useSyncExternalStore(subscribe, () => rowOf(rowId));
  const [choosing, setChoosing] = useState(false);
  const inContainer = row.kind === "container" || row.kind === "service";
  const shown = shells.find((shell) => shell.session_id === active);

  // Never end a shell on unmount: it stays in the header's terminal list.
  useEffect(() => {
    if (visible && enabled) void enter(rowId, listShells, openShell);
  }, [visible, enabled, rowId, listShells, openShell]);

  useEffect(() => setChoosing(false), [rowId]);

  const newTerminal = useCallback(
    (options: SandboxShellOptions = {}) => addShell(rowId, () => openShell(rowId, { another: true, ...options }), options.user ? { user: options.user } : {}),
    [rowId, openShell],
  );

  const closeTerminal = useCallback(async () => {
    const asked = epoch;
    try {
      await killTerminal(active);
    } catch {
      /* already gone */
    }
    if (asked !== epoch) return;
    const now = rowOf(rowId);
    const left = now.shells.filter((shell) => shell.session_id !== active);
    const next = now.active === active ? left[left.length - 1]?.session_id ?? "" : now.active;
    update(rowId, { shells: left, active: next, closed: left.length === 0 });
  }, [rowId, active, killTerminal]);

  if (!enabled) {
    return (
      <div className={styles.root}>
        <p className={styles.message}>{TERMINALS_OFF}</p>
      </div>
    );
  }

  const refused = refusal ? (
    <Refusal
      refusal={refusal}
      row={row}
      onStart={onStart}
      wallsFix={wallsFix}
      onRetry={shown ? undefined : () => void addShell(rowId, () => openShell(rowId))}
      onDebug={() => void addShell(rowId, () => openDebug(rowId), { debug: true })}
    />
  ) : null;

  return (
    <div className={styles.root}>
      <div className={styles.header}>
        <span className={styles.where}>
          A shell inside {inContainer ? <>the <b className={styles.title}>{row.name}</b> container</> : <b className={styles.title}>{row.name}</b>}
        </span>
        {(shown?.wall ?? wall) === "linux_vm" ? (
          <span className={styles.badge} title="This terminal runs in Ducky's Linux VM">
            Linux
          </span>
        ) : null}
        <span className={styles.spacer} />
        {shown ? (
          <>
            <button type="button" className={styles.button} disabled={loading} onClick={() => void newTerminal()}>
              New terminal
            </button>
            {inContainer ? (
              <button
                type="button"
                className={styles.button}
                aria-label="New terminal with options"
                title="Choose the user, folder and variables"
                aria-expanded={choosing}
                onClick={() => setChoosing(!choosing)}
              >
                ▾
              </button>
            ) : null}
            <button type="button" className={styles.button} onClick={() => void closeTerminal()}>
              Close terminal
            </button>
          </>
        ) : null}
      </div>
      {shown ? (
        <div className={styles.actions} role="tablist" aria-label="Open terminals">
          {shells.map((shell) => (
            <button
              key={shell.session_id}
              type="button"
              role="tab"
              aria-selected={shell === shown}
              className={styles.button}
              style={shell === shown ? chosenChip : undefined}
              onClick={() => update(rowId, { active: shell.session_id })}
            >
              {chipLabel(row, shell)}
            </button>
          ))}
        </div>
      ) : null}
      {shown && choosing ? (
        <ShellForm
          disabled={loading}
          onOpen={async (options) => {
            if (await newTerminal(options)) setChoosing(false);
          }}
        />
      ) : null}
      {shown?.debug ? <span className={styles.where}>{DEBUG_NOTE}</span> : null}
      {shown ? refused : null}
      <div className={styles.body}>
        {shown ? (
          <Suspense fallback={<p className={styles.message}>Opening a terminal…</p>}>
            <TerminalPane key={shown.session_id} sessionId={shown.session_id} wsUrl={shown.ws_url} visible={visible} />
          </Suspense>
        ) : closed ? (
          <div className={styles.message}>
            <p>Terminal closed.</p>
            <button type="button" className={styles.button} onClick={() => void addShell(rowId, () => openShell(rowId))}>
              Open terminal
            </button>
          </div>
        ) : (
          refused ?? <p className={styles.message}>Opening a terminal…</p>
        )}
      </div>
    </div>
  );
}

/** `NAME=value` lines as variables; `null` when a line isn't one. */
function readVariables(text: string): Record<string, string> | null {
  const env: Record<string, string> = {};
  for (const line of text.split(/\r?\n/)) {
    if (!line.trim()) continue;
    const found = /^\s*([A-Za-z_][A-Za-z0-9_]*)=(.*)$/.exec(line);
    if (!found) return null;
    env[found[1]] = found[2];
  }
  return env;
}

function ShellForm({ disabled, onOpen }: { disabled: boolean; onOpen: (options: SandboxShellOptions) => Promise<void> }) {
  const [user, setUser] = useState("");
  const [workdir, setWorkdir] = useState("");
  const [variables, setVariables] = useState("");
  const [error, setError] = useState("");

  const submit = (event: FormEvent) => {
    event.preventDefault();
    const env = readVariables(variables);
    if (!env) {
      setError("Write each variable on its own line as NAME=value.");
      return;
    }
    setError("");
    void onOpen({
      ...(user.trim() ? { user: user.trim() } : {}),
      ...(workdir.trim() ? { workdir: workdir.trim() } : {}),
      ...(Object.keys(env).length ? { env } : {}),
    });
  };

  return (
    <form className={styles.actions} aria-label="New terminal options" onSubmit={submit}>
      <input style={fieldStyle} aria-label="User" placeholder="User, e.g. root" value={user} onChange={(e) => setUser(e.target.value)} />
      <input style={fieldStyle} aria-label="Folder" placeholder="Folder, e.g. /app" value={workdir} onChange={(e) => setWorkdir(e.target.value)} />
      <textarea style={fieldStyle} aria-label="Variables" placeholder="NAME=value, one per line" rows={2} value={variables} onChange={(e) => setVariables(e.target.value)} />
      <button type="submit" className={styles.button} disabled={disabled}>
        Open
      </button>
      {error ? <p className={styles.error} role="alert">{error}</p> : null}
    </form>
  );
}

function Refusal({
  refusal,
  row,
  onStart,
  wallsFix,
  onRetry,
  onDebug,
}: {
  refusal: SandboxShellRefusal;
  row: TerminalTabProps["row"];
  onStart?: () => void;
  wallsFix?: ReactNode;
  onRetry?: () => void;
  onDebug: () => void;
}) {
  if (refusal.reason === "terminals_off") {
    return <p className={styles.message}>{TERMINALS_OFF}</p>;
  }
  const stopped = refusal.reason === "stopped" || (refusal.reason === undefined && row.state === "stopped");
  const noShell = refusal.reason === "no_shell";
  return (
    <div className={styles.refusal} role="alert">
      <p className={styles.error}>{refusal.error}</p>
      {refusal.fix ? <p className={styles.fix}>{refusal.fix}</p> : null}
      {noShell ? <p className={styles.fix}>{DEBUG_NOTE}</p> : null}
      <div className={styles.actions}>
        {stopped && onStart ? (
          <button type="button" className={styles.button} onClick={onStart}>
            Start
          </button>
        ) : null}
        {noShell ? (
          <button type="button" className={styles.button} onClick={onDebug}>
            Open a debug shell
          </button>
        ) : null}
        {refusal.reason === "no_walls" ? wallsFix : null}
        {onRetry ? (
          <button type="button" className={styles.button} onClick={onRetry}>
            Try again
          </button>
        ) : null}
      </div>
    </div>
  );
}

import { lazy, Suspense, useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { useTerminalsSettings } from "../../contexts/TerminalsSettingsContext";
import { getApi } from "../../hooks/usePanelApi";
import type { SandboxRefusal, SandboxRow, SandboxWall } from "../../types/panel";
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
}

/** Why S8.16 refused a shell; `reason` picks the fix the tab offers. */
export type SandboxShellRefusal = SandboxRefusal & {
  reason?: "stopped" | "no_walls" | "terminals_off";
};

export type SandboxShellReply = ({ ok: true; generation?: number } & SandboxShell) | SandboxShellRefusal;
export type OpenSandboxShell = (rowId: string) => Promise<SandboxShellReply>;
export type KillTerminal = (sessionId: string) => Promise<unknown>;

const TERMINALS_OFF = "Terminals are turned off in Settings.";

const defaultOpenShell: OpenSandboxShell = async (rowId) => {
  const api = getApi() as unknown as { sandbox_shell?: OpenSandboxShell } | null;
  if (!api?.sandbox_shell) {
    return { ok: false, code: "unsupported", error: "This Ducky can't open sandbox terminals yet.", fix: "Update Ducky." };
  }
  return api.sandbox_shell(rowId);
};

const defaultKill: KillTerminal = async (sessionId) => getApi()?.terminal_kill(sessionId);

// One shell per row while the Sandbox tab is open: switching Logs/Terminal or rows reuses it.
const shells = new Map<string, SandboxShell>();
const pending = new Map<string, Promise<SandboxShellReply>>();
const closedRows = new Set<string>();

/** The Sandbox tab calls this when it closes. The shells stay alive in the header's terminal list. */
export function forgetSandboxShells(): void {
  shells.clear();
  pending.clear();
  closedRows.clear();
}

function requestShell(rowId: string, open: OpenSandboxShell): Promise<SandboxShellReply> {
  const inFlight = pending.get(rowId);
  if (inFlight) return inFlight;
  const ask: Promise<SandboxShellReply> = Promise.resolve()
    .then(() => open(rowId))
    .catch((err: unknown): SandboxShellReply => ({
      ok: false,
      code: "disconnected",
      error: err instanceof Error ? err.message : String(err),
    }))
    .then((reply) => {
      if (pending.get(rowId) === ask) pending.delete(rowId);
      if (reply.ok) {
        shells.set(rowId, {
          session_id: reply.session_id,
          ws_url: reply.ws_url,
          wall: reply.wall,
          title: reply.title,
        });
      }
      return reply;
    });
  pending.set(rowId, ask);
  return ask;
}

type View =
  | { kind: "idle" }
  | { kind: "loading" }
  | { kind: "ready"; shell: SandboxShell }
  | { kind: "refused"; refusal: SandboxShellRefusal }
  | { kind: "closed" };

function viewFor(rowId: string): View {
  const shell = shells.get(rowId);
  if (shell) return { kind: "ready", shell };
  if (closedRows.has(rowId)) return { kind: "closed" };
  return { kind: "idle" };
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
  killTerminal?: KillTerminal;
}

export function TerminalTab({
  row,
  visible,
  wall,
  onStart,
  wallsFix,
  openShell = defaultOpenShell,
  killTerminal = defaultKill,
}: TerminalTabProps) {
  const { enabled } = useTerminalsSettings();
  const rowId = row.id;
  const [state, setState] = useState<{ rowId: string; view: View }>(() => ({ rowId, view: viewFor(rowId) }));
  const view = state.rowId === rowId ? state.view : viewFor(rowId);
  const latestRow = useRef(rowId);
  latestRow.current = rowId;
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    // Never end the shell here: it stays in the header's terminal list.
    return () => {
      mounted.current = false;
    };
  }, []);

  const show = useCallback((id: string, next: View) => {
    if (mounted.current && latestRow.current === id) setState({ rowId: id, view: next });
  }, []);

  const ask = useCallback(
    async (id: string) => {
      closedRows.delete(id);
      show(id, { kind: "loading" });
      const reply = await requestShell(id, openShell);
      show(id, reply.ok ? viewFor(id) : { kind: "refused", refusal: reply });
    },
    [openShell, show],
  );

  useEffect(() => {
    if (visible && enabled && view.kind === "idle") void ask(rowId);
  }, [visible, enabled, view.kind, rowId, ask]);

  const endShell = useCallback(
    async (id: string) => {
      const shell = shells.get(id);
      shells.delete(id);
      if (shell) {
        try {
          await killTerminal(shell.session_id);
        } catch {
          /* already gone */
        }
      }
    },
    [killTerminal],
  );

  const newTerminal = useCallback(async () => {
    show(rowId, { kind: "loading" });
    await endShell(rowId);
    await ask(rowId);
  }, [rowId, endShell, ask, show]);

  const closeTerminal = useCallback(async () => {
    await endShell(rowId);
    closedRows.add(rowId);
    show(rowId, { kind: "closed" });
  }, [rowId, endShell, show]);

  if (!enabled) {
    return (
      <div className={styles.root}>
        <p className={styles.message}>{TERMINALS_OFF}</p>
      </div>
    );
  }

  const shellWall = view.kind === "ready" ? view.shell.wall ?? wall : wall;
  const title = view.kind === "ready" && view.shell.title ? view.shell.title : row.name;

  return (
    <div className={styles.root}>
      <div className={styles.header}>
        <span className={styles.where}>
          A shell inside {row.kind === "container" || row.kind === "service" ? <>the <b className={styles.title}>{title}</b> container</> : <b className={styles.title}>{title}</b>}
        </span>
        {shellWall === "linux_vm" ? (
          <span className={styles.badge} title="This terminal runs in Ducky's Linux VM">
            Linux
          </span>
        ) : null}
        <span className={styles.spacer} />
        {view.kind === "ready" ? (
          <>
            <button type="button" className={styles.button} onClick={() => void newTerminal()}>
              New terminal
            </button>
            <button type="button" className={styles.button} onClick={() => void closeTerminal()}>
              Close terminal
            </button>
          </>
        ) : null}
      </div>
      <div className={styles.body}>
        {view.kind === "loading" || view.kind === "idle" ? (
          <p className={styles.message}>Opening a terminal…</p>
        ) : null}
        {view.kind === "closed" ? (
          <div className={styles.message}>
            <p>Terminal closed.</p>
            <button type="button" className={styles.button} onClick={() => void ask(rowId)}>
              Open terminal
            </button>
          </div>
        ) : null}
        {view.kind === "refused" ? (
          <Refusal
            refusal={view.refusal}
            row={row}
            onStart={onStart}
            wallsFix={wallsFix}
            onRetry={() => void ask(rowId)}
          />
        ) : null}
        {view.kind === "ready" ? (
          <Suspense fallback={<p className={styles.message}>Opening a terminal…</p>}>
            <TerminalPane key={view.shell.session_id} sessionId={view.shell.session_id} wsUrl={view.shell.ws_url} visible={visible} />
          </Suspense>
        ) : null}
      </div>
    </div>
  );
}

function Refusal({
  refusal,
  row,
  onStart,
  wallsFix,
  onRetry,
}: {
  refusal: SandboxShellRefusal;
  row: TerminalTabProps["row"];
  onStart?: () => void;
  wallsFix?: ReactNode;
  onRetry: () => void;
}) {
  if (refusal.reason === "terminals_off") {
    return <p className={styles.message}>{TERMINALS_OFF}</p>;
  }
  const stopped = refusal.reason === "stopped" || (refusal.reason === undefined && row.state === "stopped");
  return (
    <div className={styles.refusal} role="alert">
      <p className={styles.error}>{refusal.error}</p>
      {refusal.fix ? <p className={styles.fix}>{refusal.fix}</p> : null}
      <div className={styles.actions}>
        {stopped && onStart ? (
          <button type="button" className={styles.button} onClick={onStart}>
            Start
          </button>
        ) : null}
        {refusal.reason === "no_walls" ? wallsFix : null}
        <button type="button" className={styles.button} onClick={onRetry}>
          Try again
        </button>
      </div>
    </div>
  );
}

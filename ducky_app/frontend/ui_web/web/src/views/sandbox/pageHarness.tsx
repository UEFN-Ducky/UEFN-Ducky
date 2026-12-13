// Test harness for sandbox pages: a fake transport and a host that gives a
// page the same props the SandboxView shell will, in empty, 500-row, offline
// and narrow states. Pages test against this until the shell connects them.
import { useCallback, useEffect, useState, type ComponentType } from "react";
import {
  EMPTY_ROW_STATE,
  MIN_WIDTH_PX,
  NARROW_WIDTH_PX,
  SANDBOX_ROOT_CLASS,
  captureFocusReturn,
  pageClass,
  reconcileRowState,
  withPending,
  type LoadState,
  type RowState,
  type SandboxCommand,
  type SandboxPageContext,
  type SandboxPageId,
  type SandboxRow,
  type SandboxTransport,
} from "./pageContract";

export interface FakeRow extends SandboxRow {
  name: string;
}

export function makeRows(count: number, prefix = "row"): FakeRow[] {
  return Array.from({ length: count }, (_, i) => ({ id: `${prefix}-${i}`, name: `${prefix} ${i}` }));
}

export class OfflineError extends Error {
  constructor() {
    super("Sandbox service is offline");
    this.name = "OfflineError";
  }
}

function abortError(): Error {
  const e = new Error("aborted");
  e.name = "AbortError";
  return e;
}

export interface FakeTransportCall {
  kind: "list" | "run";
  page: SandboxPageId;
  commandId?: string;
  rowIds?: readonly string[];
  signal: AbortSignal;
}

export interface FakeTransport extends SandboxTransport<FakeRow> {
  calls: FakeTransportCall[];
  rows: FakeRow[];
  offline: boolean;
  /** Resolve every list/run still waiting (when `manual` is on). */
  flush(): void;
}

/** In-memory transport. `manual` keeps calls waiting until `flush()`, so tests can unmount mid-flight. */
export function createFakeTransport(opts: { rows?: FakeRow[]; offline?: boolean; manual?: boolean } = {}): FakeTransport {
  const waiting: Array<() => void> = [];
  const settle = <T,>(signal: AbortSignal, value: () => T): Promise<T> =>
    new Promise<T>((resolve, reject) => {
      if (signal.aborted) return reject(abortError());
      const done = () => {
        if (signal.aborted) return reject(abortError());
        if (t.offline) return reject(new OfflineError());
        resolve(value());
      };
      signal.addEventListener("abort", () => reject(abortError()), { once: true });
      if (opts.manual) waiting.push(done);
      else queueMicrotask(done);
    });

  const t: FakeTransport = {
    calls: [],
    rows: opts.rows ?? [],
    offline: opts.offline ?? false,
    list(page, signal) {
      t.calls.push({ kind: "list", page, signal });
      return settle(signal, () => t.rows.slice());
    },
    run(page, commandId, rowIds, signal) {
      t.calls.push({ kind: "run", page, commandId, rowIds, signal });
      return settle(signal, () => {
        if (commandId === "delete") t.rows = t.rows.filter((r) => !rowIds.includes(r.id));
      });
    },
    flush() {
      waiting.splice(0).forEach((f) => f());
    },
  };
  return t;
}

export type HarnessStateName = "empty" | "many" | "offline" | "narrow";

export interface HarnessState {
  rows: FakeRow[];
  offline: boolean;
  widthPx: number;
}

export const HARNESS_STATES: Record<HarnessStateName, () => HarnessState> = {
  empty: () => ({ rows: [], offline: false, widthPx: 1024 }),
  many: () => ({ rows: makeRows(500), offline: false, widthPx: 1024 }),
  offline: () => ({ rows: makeRows(3), offline: true, widthPx: 1024 }),
  narrow: () => ({ rows: makeRows(20), offline: false, widthPx: MIN_WIDTH_PX }),
};

export const HARNESS_COMMANDS: readonly SandboxCommand[] = [
  { id: "refresh", label: "Refresh" },
  { id: "delete", label: "Delete", destructive: true, needsSelection: true },
];

export interface PageHarnessProps {
  /** A contract page, or a `definePage(...).load()` result that builds its own API from `transport`. */
  page: ComponentType<SandboxPageContext>;
  transport: SandboxTransport;
  id?: SandboxPageId;
  widthPx?: number;
  commands?: readonly SandboxCommand[];
}

/** Hosts one page like the shell does: loads rows, cancels on unmount, keeps row state keyed by id. */
export function PageHarness({ page: Page, transport, id = "containers", widthPx = 1024, commands = HARNESS_COMMANDS }: PageHarnessProps) {
  const [rows, setRows] = useState<SandboxRow[]>([]);
  const [load, setLoad] = useState<LoadState>("loading");
  const [error, setError] = useState<string>();
  const [rowState, setRowState] = useState<RowState>(EMPTY_ROW_STATE);
  const [gen, setGen] = useState(0);

  useEffect(() => {
    const ac = new AbortController();
    transport.list(id, ac.signal).then(
      (next) => {
        setRows(next);
        setRowState((s) => reconcileRowState(s, next));
        setLoad("ready");
      },
      (e: Error) => {
        if (e.name === "AbortError") return;
        setLoad(e instanceof OfflineError ? "offline" : "error");
        setError(e.message);
      },
    );
    return () => ac.abort();
  }, [transport, id, gen]);

  // ponytail: run commands aren't cancelled on unmount; their result only triggers a reload.
  const runCommand = useCallback(
    async (commandId: string, rowIds: readonly string[]) => {
      setRowState((s) => withPending(s, rowIds, commandId));
      try {
        await transport.run(id, commandId, rowIds, new AbortController().signal);
      } finally {
        setRowState((s) => withPending(s, rowIds, null));
        setGen((g) => g + 1);
      }
    },
    [transport, id],
  );

  const onSelect = useCallback((ids: readonly string[]) => {
    setRowState((s) => ({ selected: new Set(ids), pending: s.pending }));
  }, []);

  const narrow = widthPx < NARROW_WIDTH_PX;
  return (
    <div className={`${SANDBOX_ROOT_CLASS}${narrow ? ` ${SANDBOX_ROOT_CLASS}--narrow` : ""}`} data-width={widthPx}>
      <div className={pageClass(id)}>
        <Page
          id={id}
          rows={rows}
          load={load}
          error={error}
          rowState={rowState}
          onSelect={onSelect}
          commands={commands}
          runCommand={runCommand}
          narrow={narrow}
          captureFocus={captureFocusReturn}
          transport={transport}
        />
      </div>
    </div>
  );
}

/** Harness props for a named state, with its transport. */
export function harnessFor(name: HarnessStateName, page: ComponentType<SandboxPageContext>): PageHarnessProps & { transport: FakeTransport } {
  const s = HARNESS_STATES[name]();
  return { page, transport: createFakeTransport({ rows: s.rows, offline: s.offline }), widthPx: s.widthPx };
}

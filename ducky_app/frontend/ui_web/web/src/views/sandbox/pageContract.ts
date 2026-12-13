// Sandbox view page contract: what a page gets, what it may call, and how the
// shell keeps selection and pending commands tied to row identity. The view
// owner implements the registry, shell and shared styling against these types;
// pages mount independently through `SandboxPageEntry.load`.
import type { ComponentType } from "react";

/** Route slots the SandboxView reserves, in tab order. */
export const SANDBOX_PAGE_SLOTS = [
  "overview",
  "containers",
  "images",
  "stacks",
  "networks",
  "clusters",
  "budgets",
] as const;
export type SandboxPageId = (typeof SANDBOX_PAGE_SLOTS)[number];

/** Every row a page lists has a stable id; a replacement is a new id. */
export interface SandboxRow {
  id: string;
}

export interface SandboxCommand {
  id: string;
  label: string;
  /** Asks before running; the shell shows the confirm modal. */
  destructive?: boolean;
  /** Needs at least one selected row. */
  needsSelection?: boolean;
}

/** What a page talks to. Walled code never reaches a container engine; this goes through the app. */
export interface SandboxTransport<R extends SandboxRow = SandboxRow> {
  list(page: SandboxPageId, signal: AbortSignal): Promise<R[]>;
  run(page: SandboxPageId, commandId: string, rowIds: readonly string[], signal: AbortSignal): Promise<void>;
}

export type LoadState = "loading" | "ready" | "offline" | "error";

/** Selection and pending commands, keyed by row id only. */
export interface RowState {
  selected: ReadonlySet<string>;
  /** row id -> command id waiting on it (e.g. "delete"). */
  pending: ReadonlyMap<string, string>;
}

export interface SandboxPageProps<R extends SandboxRow = SandboxRow> {
  id: SandboxPageId;
  rows: readonly R[];
  load: LoadState;
  error?: string;
  rowState: RowState;
  onSelect(ids: readonly string[]): void;
  commands: readonly SandboxCommand[];
  runCommand(commandId: string, rowIds: readonly string[]): Promise<void>;
  /** Width under NARROW_WIDTH_PX: pages stack columns instead of a table. */
  narrow: boolean;
  /** Call when opening a modal; call the result to put focus back on close. */
  captureFocus(): () => void;
}

export interface SandboxPageEntry {
  id: SandboxPageId;
  title: string;
  /** Lazy: a page module is imported only once it exists and its tab opens. */
  load(): Promise<{ default: ComponentType<SandboxPageProps> }>;
}

export const NARROW_WIDTH_PX = 480;
export const MIN_WIDTH_PX = 360;

/** Styles are scoped under the sandbox root; each page adds its own module class. */
export const SANDBOX_ROOT_CLASS = "sandbox-root";
export function pageClass(id: SandboxPageId): string {
  return `${SANDBOX_ROOT_CLASS}__page ${SANDBOX_ROOT_CLASS}__page--${id}`;
}

export const EMPTY_ROW_STATE: RowState = { selected: new Set(), pending: new Map() };

/** Drop selection and pending commands for ids no longer listed. A row that
 * comes back under a new id starts clean: it can't inherit a pending delete. */
export function reconcileRowState(state: RowState, rows: readonly SandboxRow[]): RowState {
  const live = new Set(rows.map((r) => r.id));
  const selected = new Set([...state.selected].filter((id) => live.has(id)));
  const pending = new Map([...state.pending].filter(([id]) => live.has(id)));
  if (selected.size === state.selected.size && pending.size === state.pending.size) return state;
  return { selected, pending };
}

/** Mark ids as waiting on a command, or clear them with `null`. */
export function withPending(state: RowState, ids: readonly string[], commandId: string | null): RowState {
  const pending = new Map(state.pending);
  for (const id of ids) {
    if (commandId === null) pending.delete(id);
    else pending.set(id, commandId);
  }
  return { selected: state.selected, pending };
}

/** Roving tabindex for the toolbar and tab strip: next index, or null if the key isn't ours. */
export function rovingIndex(key: string, index: number, count: number): number | null {
  if (count <= 0) return null;
  switch (key) {
    case "ArrowRight":
    case "ArrowDown":
      return (index + 1) % count;
    case "ArrowLeft":
    case "ArrowUp":
      return (index - 1 + count) % count;
    case "Home":
      return 0;
    case "End":
      return count - 1;
    default:
      return null;
  }
}

/** Remember the focused element; the returned function puts focus back if it is still mounted. */
export function captureFocusReturn(doc: Document = document): () => void {
  const prev = doc.activeElement as HTMLElement | null;
  return () => {
    if (prev && prev.isConnected && typeof prev.focus === "function") prev.focus();
  };
}

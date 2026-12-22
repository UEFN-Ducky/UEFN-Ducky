/**
 * Open the Sandbox tab — one host-wide view of every chat's sandbox (like Docker Desktop).
 *
 * Same singleton pattern as Workflows, plus an optional target: the Apps menu, chat
 * references, Settings › App data and `ducky_ui_navigate("sandbox", <chat id>)` reach
 * ChatView's opener, and the tab takes the target (`takeSandboxTarget`) on mount or when it
 * hears `ducky:sandbox-select` while already open.
 */
import type { EditorTabKind, SandboxOverview, SandboxRoute, SandboxRow } from "../types/panel";

/** What to show: a chat's sandbox (or one of its rows by name), a row id, a project, or
 *  `pane: "limits"` with no chat for the budgets popover. */
export type SandboxTarget = { conv_id?: string; name?: string; pane?: string; row_id?: string; project?: string };

export const SANDBOX_SELECT_EVENT = "ducky:sandbox-select";
export const SANDBOX_TAB_KIND: EditorTabKind = "sandbox";
/** The pane Settings › App data's 'Sandbox limits…' asks for (LimitsPopover's LIMITS_PANE). */
export const SANDBOX_LIMITS_PANE = "limits";

/** Singleton Sandbox editor tab. */
export function sandboxTabId(): string {
  return "sandbox:main";
}

let openSandboxTabFn: (() => void) | null = null;
let pendingTarget: SandboxTarget | null = null;

export function registerOpenSandboxTab(fn: () => void): () => void {
  openSandboxTabFn = fn;
  return () => {
    if (openSandboxTabFn === fn) openSandboxTabFn = null;
  };
}

/** True when a chat view registered the opener (not in a focus window or a bare test). */
export function canOpenSandboxTab(): boolean {
  return openSandboxTabFn !== null;
}

const hasTarget = (t?: SandboxTarget): t is SandboxTarget =>
  !!t && !!(t.conv_id || t.row_id || t.project || t.pane === SANDBOX_LIMITS_PANE);

export function requestOpenSandboxTab(target?: SandboxTarget): void {
  const keep = hasTarget(target);
  if (keep) pendingTarget = { ...target };
  openSandboxTabFn?.();
  if (keep && typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent(SANDBOX_SELECT_EVENT, { detail: { ...target } }));
  }
}

/** The last requested target, once: the tab selects it when it mounts or hears the event. */
export function takeSandboxTarget(): SandboxTarget | null {
  const target = pendingTarget;
  pendingTarget = null;
  return target;
}

/** A route's item_id: a project deep link (`#/sandbox/stacks?project=<id>`) or a chat id. */
export function sandboxTargetFromItem(item: string): SandboxTarget | undefined {
  const it = item.trim();
  if (!it) return undefined;
  const q = it.indexOf("?");
  if (q >= 0 && it.slice(0, q).endsWith("/sandbox/stacks")) {
    const project = new URLSearchParams(it.slice(q + 1)).get("project");
    return project ? { project } : undefined;
  }
  return { conv_id: it };
}

/** The view's route for a target. A target that isn't listed (closed chat, retired id) stays
 *  selected as missing, so the view says so instead of selecting another project. */
export function resolveSandboxRoute(t: SandboxTarget, rows: readonly SandboxRow[]): SandboxRoute {
  const hit = t.row_id
    ? rows.find((r) => r.id === t.row_id)
    : t.project
      ? rows.find((r) => r.project === t.project && r.kind === "stack") ?? rows.find((r) => r.project === t.project && !r.parent_id)
      : t.conv_id
        ? rows.find((r) => r.conv_id === t.conv_id && (t.name ? r.name === t.name : r.kind === "sandbox"))
        : undefined;
  const missing = t.project ? `project:${t.project}` : `${t.conv_id ?? ""}/${t.name ?? ""}`;
  // `pane` opens that detail tab (Apps › Logs of … lands on Logs, not Details).
  return { tab: "sandboxes", view: "rows", row_id: hit?.id ?? t.row_id ?? `missing:${missing}`, ...(t.pane ? { pane: t.pane } : {}) };
}

/** The budgets popover's info from `sandbox_overview` and the app settings (idle minutes; 10 = the backend's default). */
export function sandboxLimitsInfo(overview: SandboxOverview, settings: unknown) {
  const idle = Number((settings as Record<string, unknown> | null)?.sandbox_idle_stop_minutes);
  return {
    os: overview.os,
    budgets: overview.budgets,
    idle_stop_minutes: Number.isFinite(idle) && idle > 0 ? idle : 10,
    ...(overview.pc_memory_mb ? { pc_memory_mb: overview.pc_memory_mb } : {}),
    ...(overview.linux_ceiling_mb ? { linux_ceiling_mb: overview.linux_ceiling_mb } : {}),
  };
}

/**
 * Open the Sandbox tab — one host-wide view of every chat's sandbox (like Docker Desktop).
 *
 * Same singleton pattern as Workflows, plus an optional target: the Apps menu, chat
 * references and `ducky_ui_navigate("sandbox", <chat id>)` reach ChatView's opener, and
 * the view takes the target (`takeSandboxTarget`) on mount or hears `ducky:sandbox-select`
 * when it is already open.
 */

import type { EditorTabKind } from "../types/panel";

export type SandboxTarget = { conv_id: string; name?: string; pane?: string };

export const SANDBOX_SELECT_EVENT = "ducky:sandbox-select";

/** The Sandbox tab's kind.
 *  ponytail: cast because `EditorTabKind` (types/panel.ts, another lane) doesn't list "sandbox" yet;
 *  harmless once it does, then use the literal. */
export const SANDBOX_TAB_KIND = "sandbox" as string as EditorTabKind;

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

export function requestOpenSandboxTab(target?: SandboxTarget): void {
  if (target?.conv_id) pendingTarget = { ...target };
  openSandboxTabFn?.();
  if (target?.conv_id && typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent(SANDBOX_SELECT_EVENT, { detail: { ...target } }));
  }
}

/** The last requested target, once: the view selects it when it mounts. */
export function takeSandboxTarget(): SandboxTarget | null {
  const target = pendingTarget;
  pendingTarget = null;
  return target;
}

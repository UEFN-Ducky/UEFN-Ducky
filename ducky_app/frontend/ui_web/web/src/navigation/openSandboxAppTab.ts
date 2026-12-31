/**
 * One sandbox app in a tab of its own (or a window of its own), without a browser around it.
 *
 * The tab's id names the app, never its port: a port changes when the app starts again.
 */
import { getApi, isRemote } from "../hooks/usePanelApi";
import type { EditorTab, EditorTabKind } from "../types/panel";

export const SANDBOX_APP_TAB_KIND: EditorTabKind = "sandbox-app";
const PREFIX = "sandbox-app:";

export interface SandboxAppRef {
  conv_id: string;
  /** "app", or the container kind ("container", "stack", "kube", "cluster"). */
  kind: string;
  name: string;
}

export function sandboxAppTabId(app: SandboxAppRef): string {
  return `${PREFIX}${app.conv_id}:${app.kind}:${app.name}`;
}

export function parseSandboxAppTabId(id: string): SandboxAppRef | null {
  if (!id.startsWith(PREFIX)) return null;
  const [conv_id, kind, ...name] = id.slice(PREFIX.length).split(":");
  return conv_id && kind && name.join(":") ? { conv_id, kind, name: name.join(":") } : null;
}

export function sandboxAppTab(app: SandboxAppRef, title: string): EditorTab {
  return { id: sandboxAppTabId(app), kind: SANDBOX_APP_TAB_KIND, name: title || app.name };
}

/** The app's page is somebody else's code. WebView2 hands Ducky's bridge the messages of the top
 *  page only; the web views of macOS and Linux hand it a frame's too, so there the Browser tab,
 *  which has no bridge, stays the place. */
export function canShowSandboxApp(): boolean {
  return !isRemote() && /\bEdg\//.test(navigator.userAgent);
}

let openTabFn: ((tab: EditorTab) => void) | null = null;

export function registerOpenSandboxAppTab(fn: (tab: EditorTab) => void): () => void {
  openTabFn = fn;
  return () => {
    if (openTabFn === fn) openTabFn = null;
  };
}

/** False when this window can't: the caller opens the Browser tab instead. */
export function requestOpenSandboxAppTab(app: SandboxAppRef, title: string): boolean {
  if (!openTabFn || !canShowSandboxApp()) return false;
  openTabFn(sandboxAppTab(app, title));
  return true;
}

export function openSandboxAppWindow(app: SandboxAppRef, title: string): void {
  void getApi()?.open_focus_window(sandboxAppTabId(app), title || app.name, true);
}

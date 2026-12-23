import { useSyncExternalStore } from "react";
import type { ResizeEdge } from "../utils/nativeWindowChrome";

type WebViewHost = { postMessage(message: unknown): void };

/**
 * The window showing another of your UEFN Duckies has no JS bridge (hideDesktopBridge),
 * yet its title bar must still move, resize and close this window. It posts a call as
 * shim.js does, with names the launcher answers itself (shim::native_op): nothing here
 * reaches this Ducky's data.
 */
function post(name: string, args: unknown[]): boolean {
  const host = (window as Window & { chrome?: { webview?: WebViewHost } }).chrome?.webview;
  if (!host) return false;
  host.postMessage(JSON.stringify({ t: "call", id: "js-own-window", name, args }));
  return true;
}

export type WindowChromeOp = "minimize" | "maximize" | "fullscreen" | "fit" | "close";

export const ownWindow = {
  /** While the left button is down: the OS moves the window (and snaps it). */
  move: () => post("begin_native_window_move", []),
  resize: (edge: ResizeEdge, doubleClick = false) => post("begin_native_window_resize", [edge, doubleClick]),
  menu: () => post("uefnNativeWindowMenu", []),
  chrome: (op: WindowChromeOp, ...args: Array<number | boolean>) => post("window_chrome", [op, ...args]),
};

/** True while <html> has ``name`` (the window sets window-maximized / window-fullscreen). */
export function useHtmlClass(name: string): boolean {
  return useSyncExternalStore(
    (onChange) => {
      const watch = new MutationObserver(onChange);
      watch.observe(document.documentElement, { attributes: true, attributeFilter: ["class"] });
      return () => watch.disconnect();
    },
    () => document.documentElement.classList.contains(name),
    () => false,
  );
}

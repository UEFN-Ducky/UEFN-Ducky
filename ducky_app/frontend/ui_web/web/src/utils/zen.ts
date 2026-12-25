import { useSyncExternalStore } from "react";
import { ownWindow } from "../remote/ownWindow";

/** Zen mode of a focus window: it covers its whole monitor, and its row of tabs slides in at the
 *  top. Not kept over a restart. A web page's own full screen is not zen. */
let zen = false;
const listeners = new Set<() => void>();

/** Menus and dialogs: Escape closes these first. A parked dropdown stays in the page, closed. */
const OPEN_LAYER =
  '[role="dialog"],[role="alertdialog"],[role="menu"],.modal-backdrop,.menu-pop:not(.dropdown-panel--parked)';
/** Escape typed here belongs to the box, the editor or the terminal. */
const TYPING = "input, textarea, select, [contenteditable]:not([contenteditable='false']), .monaco-editor, .xterm";

export function getZen(): boolean {
  return zen;
}

/** Called on each change; returns the way to stop. */
export function subscribeZen(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function setZen(on: boolean): void {
  if (on === zen) return;
  zen = on;
  ownWindow.chrome("fullscreen", on);
  for (const listener of [...listeners]) listener();
}

export function useZen(): boolean {
  return useSyncExternalStore(subscribeZen, getZen, () => false);
}

/** F11 switches zen; Escape leaves it when nothing else takes the key. Returns the way to stop. */
export function installZenKeys(): () => void {
  let escapeIsFree = false;
  // Before everything else: by the time the key bubbles up, the menu it closed is gone.
  const onKeyFirst = (e: KeyboardEvent) => {
    if (e.key === "F11" && !e.ctrlKey && !e.shiftKey && !e.altKey && !e.metaKey) {
      e.preventDefault();
      e.stopPropagation();
      if (!e.repeat) setZen(!zen);
      return;
    }
    if (e.key !== "Escape") return;
    const typing = e.target instanceof Element && !!e.target.closest(TYPING);
    escapeIsFree = zen && !typing && !document.querySelector(OPEN_LAYER);
  };
  const onKeyLast = (e: KeyboardEvent) => {
    if (e.key === "Escape" && escapeIsFree && !e.defaultPrevented) setZen(false);
  };
  window.addEventListener("keydown", onKeyFirst, true);
  window.addEventListener("keydown", onKeyLast);
  return () => {
    window.removeEventListener("keydown", onKeyFirst, true);
    window.removeEventListener("keydown", onKeyLast);
  };
}

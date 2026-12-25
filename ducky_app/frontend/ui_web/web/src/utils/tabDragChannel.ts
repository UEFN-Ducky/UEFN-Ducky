import type { EditorTab } from "../types/panel";
import { dragShieldRaised, lowerDragShield, raiseDragShield } from "./dragShield";

/**
 * What Ducky's windows tell each other about a tab drag.
 *
 * Only the window a drag began in knew of it. In the one under the mouse the plugin panels and
 * the Browser's native page took the drag: no squares, no drop. The source says `start` and
 * repeats it, so the others raise their shield and know the tab; `end` lowers it, and silence
 * does when the source is gone. `moved`: a window took the tab, any other copy closes now.
 */
type TabDragWord =
  | { type: "start"; tab: EditorTab; from: string }
  | { type: "end"; from: string }
  | { type: "moved"; tabId: string; to: string };

const CHANNEL = "ducky-tab-drag";
const REPEAT_MS = 1000;
/** This long without a word from the source: its drag is over. */
const SILENCE_MS = 3000;

let channel: BroadcastChannel | null = null;
let repeat: ReturnType<typeof setInterval> | undefined;
let silence: ReturnType<typeof setTimeout> | undefined;
let remoteTab: EditorTab | null = null;
const movedListeners = new Set<(tabId: string) => void>();

function thisWindow(): string {
  const search = typeof window === "undefined" ? "" : window.location?.search ?? "";
  return new URLSearchParams(search).get("wid") || "main";
}

function onWord(word: TabDragWord | undefined): void {
  if (word?.type === "start") {
    remoteTab = word.tab;
    raiseDragShield("remote-tab");
    clearTimeout(silence);
    silence = setTimeout(endRemoteTabDrag, SILENCE_MS);
  } else if (word?.type === "end") {
    endRemoteTabDrag();
  } else if (word?.type === "moved") {
    endRemoteTabDrag();
    for (const fn of [...movedListeners]) fn(word.tabId);
  }
}

/** Hear the other windows. Each window calls it once it can take a tab. */
export function connectTabDragChannel(): void {
  if (channel || typeof BroadcastChannel === "undefined") return;
  channel = new BroadcastChannel(CHANNEL);
  channel.onmessage = (e: MessageEvent) => onWord(e.data as TabDragWord | undefined);
  // Under Node (the tests) an open channel would keep the process alive.
  (channel as { unref?: () => void }).unref?.();
}

function say(word: TabDragWord): void {
  connectTabDragChannel();
  channel?.postMessage(word);
}

/** A drag of `tab` began in this window, its shield is up. A shield that came down without the
 * drag's end (its element was gone) ends the word too. */
export function sendTabDragStart(tab: EditorTab): void {
  clearInterval(repeat);
  const word: TabDragWord = { type: "start", tab, from: thisWindow() };
  say(word);
  repeat = setInterval(() => (dragShieldRaised() ? say(word) : sendTabDragEnd()), REPEAT_MS);
}

/** This window's drag is over; nothing is said when it had none. */
export function sendTabDragEnd(): void {
  if (repeat === undefined) return;
  clearInterval(repeat);
  repeat = undefined;
  say({ type: "end", from: thisWindow() });
}

/** This window took a tab from another one. */
export function sendTabMoved(tabId: string): void {
  say({ type: "moved", tabId, to: thisWindow() });
}

/** Another window took this tab. Returns the way to stop. */
export function onTabMoved(fn: (tabId: string) => void): () => void {
  movedListeners.add(fn);
  return () => {
    movedListeners.delete(fn);
  };
}

/** The tab being dragged in another window right now. */
export function remoteDragTab(): EditorTab | null {
  return remoteTab;
}

/** The other window's drag is over for this one: it ended, or was let go here. */
export function endRemoteTabDrag(): void {
  clearTimeout(silence);
  remoteTab = null;
  lowerDragShield("remote-tab");
}

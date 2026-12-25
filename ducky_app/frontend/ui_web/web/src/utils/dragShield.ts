/**
 * While a tab or a sidebar row is dragged, plugin panels must not take the drag.
 *
 * A plugin panel is an iframe, so its own page got the drag events, and the Browser's page
 * is a native window drawn above the app: the pane under either never saw the drag, so it
 * showed no split squares and the drop did nothing (Oct 31 2026). Shielded, iframes let the
 * pointer through and each native page gives way to its picture until the drag ends. Every
 * plugin tab splits this way; no plugin has to ask for it.
 */

const reasons = new Set<string>();

function apply(on: boolean): void {
  if (typeof document === "undefined") return;
  document.documentElement.classList.toggle("ducky-drag-shield", on);
  window.__duckySetBrowserUiCover?.(on);
}

/** A page gets no pointer events during a drag: a move without a button down says it is over.
 * A drag whose element left the page (its tab moved away) ends without `dragend`. */
function lowerOnMove(e: PointerEvent): void {
  if (!e.buttons) lowerAll();
}

function listen(on: boolean): void {
  if (typeof window === "undefined") return;
  if (on) {
    window.addEventListener("dragend", lowerAll, true);
    window.addEventListener("drop", lowerAll, true);
    window.addEventListener("pointermove", lowerOnMove, true);
  } else {
    window.removeEventListener("dragend", lowerAll, true);
    window.removeEventListener("drop", lowerAll, true);
    window.removeEventListener("pointermove", lowerOnMove, true);
  }
}

/** A drag whose source unmounts mid-drag (its tab moved away) never lowers its reason. */
function lowerAll(): void {
  if (reasons.size === 0) return;
  reasons.clear();
  apply(false);
  listen(false);
}

export function raiseDragShield(reason: string): void {
  if (reasons.has(reason)) return;
  reasons.add(reason);
  if (reasons.size > 1) return;
  apply(true);
  listen(true);
}

export function lowerDragShield(reason: string): void {
  if (!reasons.delete(reason) || reasons.size > 0) return;
  apply(false);
  listen(false);
}

export function dragShieldRaised(): boolean {
  return reasons.size > 0;
}

function dropPictures(): void {
  window.removeEventListener("pointerup", dropPictures, true);
  window.__duckyTakeBrowserPictures?.(false);
}

/** The press on a tab: take the pictures now, so they are there when a drag follows. Let go
 * without a drag, they are dropped (a drag swallows the `pointerup`). */
export function prepareDragPictures(): void {
  window.__duckyTakeBrowserPictures?.(true);
  window.addEventListener("pointerup", dropPictures, true);
}

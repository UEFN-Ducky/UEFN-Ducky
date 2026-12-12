/**
 * No listener for `animationiteration`.
 *
 * React listens at its root for every event it supports, this one included, and nothing in
 * the app handles it. While a listener for it exists the browser wakes the page thread at
 * every loop of every endless animation to send the event, even when the animation itself
 * runs on the compositor. Traced on the real window (Dec 2026): the indicators of ten running
 * chats sent 97 of these events a second and started 26 page-thread frames a second that
 * changed nothing. Without the listener: 4 frames, and the page's CPU down by 40%.
 *
 * `noLoopEvents.test.ts` keeps `animationiteration` out of `src/`, so dropping the listener
 * breaks nothing. Remove this before handling the event anywhere.
 */

const LOOP_EVENT = "animationiteration";

let uninstall: (() => void) | null = null;

/** Starts dropping the listener (once, before React mounts); the returned function stops it. */
export function installNoLoopEvents(): () => void {
  if (uninstall || typeof EventTarget === "undefined") return uninstall ?? (() => {});
  const add = EventTarget.prototype.addEventListener;
  EventTarget.prototype.addEventListener = function (
    this: EventTarget,
    type: string,
    callback: EventListenerOrEventListenerObject | null,
    options?: AddEventListenerOptions | boolean,
  ): void {
    if (type === LOOP_EVENT) return;
    add.call(this, type, callback, options);
  };
  uninstall = () => {
    EventTarget.prototype.addEventListener = add;
    uninstall = null;
  };
  return uninstall;
}

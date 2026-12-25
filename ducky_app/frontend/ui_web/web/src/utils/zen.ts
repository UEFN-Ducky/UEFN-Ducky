import { ownWindow } from "../remote/ownWindow";

/** Zen mode of a focus window: it covers its whole monitor, and its row of tabs slides in at the
 *  top. Not kept over a restart. A web page's own full screen is not zen. */
let zen = false;
const listeners = new Set<() => void>();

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

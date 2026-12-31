import { useSyncExternalStore } from "react";
import { plainName } from "../views/sandbox/plainName";

/** The sandbox apps a Stop is under way for. A container may take many seconds to end and is
 *  listed as running until then: the Apps menu, the Sandbox tab and the app's own tab all say
 *  "stopping" from the click on, whichever of them was clicked. */
let stopping: ReadonlySet<string> = new Set();
const listeners = new Set<() => void>();

function change(next: ReadonlySet<string>): void {
  stopping = next;
  for (const listener of [...listeners]) listener();
}

/** One app, whether it is named by its chat or by the engine (`ducky-<chat>-` in front). */
export const stopKey = (convId: string, name: string): string => `${convId}:${plainName(name, convId)}`;

/** Marks the apps as stopping until `work` ends, however it ends. */
export async function whileStopping<T>(keys: readonly string[], work: () => Promise<T>): Promise<T> {
  change(new Set([...stopping, ...keys]));
  try {
    return await work();
  } finally {
    change(new Set([...stopping].filter((key) => !keys.includes(key))));
  }
}

const subscribe = (listener: () => void) => {
  listeners.add(listener);
  return () => void listeners.delete(listener);
};

export const useStopping = (): ReadonlySet<string> => useSyncExternalStore(subscribe, () => stopping);

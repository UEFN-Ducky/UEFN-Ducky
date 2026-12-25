/** Tests only: the launcher's end of `chrome.webview`. */
import { act } from "@testing-library/react";

export interface FakeHost {
  /** Everything the page posted, sizes left out. */
  answers: () => Record<string, unknown>[];
  sizes: () => number[][];
  ask: (message: object | string) => void;
}

export function fakeHost(): FakeHost {
  const sent: Record<string, unknown>[] = [];
  const listeners = new Set<(ev: { data: unknown }) => void>();
  Object.assign(window, {
    chrome: {
      webview: {
        postMessage: (message: string) => sent.push(JSON.parse(message)),
        addEventListener: (_: string, cb: (ev: { data: unknown }) => void) => listeners.add(cb),
      },
    },
  });
  return {
    answers: () => sent.filter((m) => !("size" in m)),
    sizes: () => sent.filter((m) => "size" in m).map((m) => m.size as number[]),
    ask: (message) => act(() => listeners.forEach((cb) => cb({ data: message }))),
  };
}

/** Cards leave at once. */
export function noMotion(): void {
  window.matchMedia = ((query: string) => ({ matches: query.includes("reduced-motion") })) as unknown as typeof window.matchMedia;
}

import { expect, it, vi } from "vitest";
import { AGAIN_AFTER_MS, installChunkReload } from "./chunkReload";

it("a missing chunk reloads the page once, and a second miss soon after shows the error", () => {
  const reload = vi.fn();
  const win = Object.assign(new EventTarget(), { location: { reload } }) as unknown as Window;
  const kept = new Map<string, string>();
  const store = { getItem: (key: string) => kept.get(key) ?? null, setItem: (key: string, value: string) => void kept.set(key, value) } as unknown as Storage;
  let clock = 1_000_000;
  installChunkReload(win, store, () => clock);
  const miss = () => {
    const event = new Event("vite:preloadError", { cancelable: true });
    win.dispatchEvent(event);
    return event;
  };

  expect(miss().defaultPrevented).toBe(true);
  expect(reload).toHaveBeenCalledTimes(1);
  clock += 5_000;
  expect(miss().defaultPrevented).toBe(false);
  expect(reload).toHaveBeenCalledTimes(1);
  clock += AGAIN_AFTER_MS;
  miss();
  expect(reload).toHaveBeenCalledTimes(2);
});

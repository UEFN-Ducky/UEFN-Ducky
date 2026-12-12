// A lazy chunk the page asked for is missing: an update moved the UI folder under an open
// window, and its index.html names chunks the server no longer has. Without this the view
// showed "App hit an error" (1.2.534: Settings and the Plans tab, PlansTab-*.css 404 from
// the launcher's UI server). Reload once to get the page of the build that runs now; at most
// once a minute, so a chunk gone for good shows the error instead of a reload loop.

const KEY = "ducky.chunkReloadAt";
export const AGAIN_AFTER_MS = 60_000;

export function installChunkReload(win: Window = window, store: Storage = sessionStorage, now: () => number = Date.now): void {
  win.addEventListener("vite:preloadError", (event) => {
    const last = Number(store.getItem(KEY) || 0);
    if (now() - last < AGAIN_AFTER_MS) return;
    store.setItem(KEY, String(now()));
    event.preventDefault();
    win.location.reload();
  });
}

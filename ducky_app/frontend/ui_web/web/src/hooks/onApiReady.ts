import { isRemoteDuckyWindow } from "../remote/directTransport";
import { getApi } from "./usePanelApi";

/**
 * The desktop window before pywebview has injected its bridge. pywebview only does that
 * once the page has finished loading, long after the app's first effects ran; until then
 * getApi() answers over HTTP. A phone or tunnel browser has no `window.chrome.webview`.
 * The window showing another of your UEFN Duckies has one but never gets the bridge
 * (hideDesktopBridge): waiting there left every caller dead, the dock's AppData load
 * among them, so the header's sidebar buttons never opened a rail.
 */
function awaitingDesktopBridge(): boolean {
  if (typeof window === "undefined" || window.pywebview) return false;
  // Same as !isRemote() here, read from directTransport so a test's usePanelApi mock can't break it.
  return !!(window as Window & { chrome?: { webview?: unknown } }).chrome?.webview && !isRemoteDuckyWindow();
}

type Api = NonNullable<ReturnType<typeof getApi>>;
let _lateApi: Api | null = null;

/**
 * The desktop window before pywebview: every call goes to whatever getApi() is at that
 * moment, HTTP now and the bridge once it is injected. Callers keep the API they are
 * handed (the listener and project polls), so this one never strands them on HTTP.
 */
function lateBoundApi(): Api {
  return (_lateApi ??= new Proxy({} as Api, {
    get(_target, prop) {
      if (typeof prop !== "string" || prop === "then") return undefined;
      return (...args: unknown[]) => {
        const fn = (getApi() as unknown as Record<string, unknown> | null)?.[prop];
        return typeof fn === "function" ? fn(...args) : Promise.resolve(undefined);
      };
    },
  }));
}

/**
 * Run callback once the panel API answers (immediately, or once pywebview binds it).
 *
 * The desktop window does not wait for pywebview: it is injected only when the page has
 * finished loading, which took ~30 s at start-up while the sidebar, project, header and
 * plugins sat empty. Until then the callback gets lateBoundApi(), already answering over
 * the same local server's `/__panel_api`.
 */
export function onApiReady(cb: (api: Api) => void): () => void {
  const readyApi = () => {
    const api = getApi();
    return api && awaitingDesktopBridge() ? lateBoundApi() : api;
  };
  const existing = readyApi();
  if (existing) {
    cb(existing);
    return () => {};
  }

  let done = false;
  let intervalId: number | undefined;

  const stop = () => {
    window.removeEventListener("pywebviewready", tryReady);
    if (intervalId !== undefined) {
      window.clearInterval(intervalId);
      intervalId = undefined;
    }
  };

  const fire = (api: NonNullable<ReturnType<typeof getApi>>) => {
    if (done) return;
    done = true;
    stop();
    cb(api);
  };

  const tryReady = () => {
    const api = readyApi();
    if (api) fire(api);
  };

  window.addEventListener("pywebviewready", tryReady);
  intervalId = window.setInterval(tryReady, 100);

  return stop;
}

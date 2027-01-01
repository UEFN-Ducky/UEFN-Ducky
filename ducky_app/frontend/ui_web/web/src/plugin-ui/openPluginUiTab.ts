// Open a plugin webview editor tab. Header buttons with action `panel:<id>`
// call requestOpenPluginUiTab(pluginId, panelId); ChatView registers the opener.

export type OpenPluginUiTabOptions = {
  /** An agent's open: add the tab behind the one the person is on (nothing moves when it is
   *  already open anywhere) and load it hidden so its panel runs. */
  background?: boolean;
  /** One more tab of the same panel, `plugin:<id>:<panel>~<instance>` (the Browser's windows):
   *  focused when open, opened again under the same id when not. Letters and digits only. */
  instance?: string;
};

const INSTANCE = /^[a-z0-9]{1,12}$/;

/** The instance asked for, when it is a valid one (else "": the panel's own tab). */
export function pluginUiInstance(options?: OpenPluginUiTabOptions): string {
  const v = String(options?.instance ?? "").trim().toLowerCase();
  return INSTANCE.test(v) ? v : "";
}

type Opener = (pluginId: string, panelId: string, title?: string, options?: OpenPluginUiTabOptions) => void;

let opener: Opener | null = null;
let lastKey = "";
let lastAt = 0;
/** Plugin tabs opened in the background: mounted hidden, never shown until the person picks them. */
const backgroundMounts = new Set<string>();

export function registerOpenPluginUiTab(fn: Opener): () => void {
  opener = fn;
  return () => {
    if (opener === fn) opener = null;
  };
}

/** This window can open plugin tabs (the main window registers the opener). */
export function hasPluginUiTabOpener(): boolean {
  return opener !== null;
}

export function requestOpenPluginUiTab(
  pluginId: string,
  panelId: string,
  title?: string,
  options?: OpenPluginUiTabOptions,
): void {
  const pid = pluginId.trim().toLowerCase();
  const panel = panelId.trim().toLowerCase();
  if (!pid || !panel) return;
  const key = `${pid}:${panel}:${pluginUiInstance(options)}:${options?.background ? "bg" : ""}`;
  const now = Date.now();
  if (key === lastKey && now - lastAt < 400) return;
  lastKey = key;
  lastAt = now;
  opener?.(pid, panel, title, options);
}

/** Tabs an agent opened, or turned to another page, since the person last pressed anything in this
 * window: what shows in them doesn't take the keyboard. */
const agentsTabs = new Set<string>();

/** The tab of each panel (`plugin:<id>:<panel>`) an agent last worked in. */
const lastWorked = new Map<string, string>();

export function noteAgentsTab(tabId: string): void {
  agentsTabs.add(tabId);
  lastWorked.set(tabId.split("~")[0], tabId);
}

/** Where an agent last worked in this panel ("" when none did since Ducky started). */
export function lastAgentsTab(pluginId: string, panelId: string): string {
  return lastWorked.get(`plugin:${pluginId}:${panelId}`) ?? "";
}

export function isAgentsTab(tabId: string): boolean {
  return agentsTabs.has(tabId);
}

const mountListeners = new Set<() => void>();
let mountVersion = 0;

/** Load this tab hidden (also one restored at startup and never shown yet). */
export function markBackgroundMount(tabId: string): void {
  noteAgentsTab(tabId);
  if (backgroundMounts.has(tabId)) return;
  backgroundMounts.add(tabId);
  mountVersion += 1;
  for (const fn of mountListeners) fn();
}

/** The editor keeps this tab mounted (hidden) though it was never shown. */
export function wantsBackgroundMount(tabId: string): boolean {
  return backgroundMounts.has(tabId);
}

export function subscribeBackgroundMounts(fn: () => void): () => void {
  mountListeners.add(fn);
  return () => {
    mountListeners.delete(fn);
  };
}

export function backgroundMountVersion(): number {
  return mountVersion;
}

declare global {
  interface Window {
    /** shell.boot helpers (Browser "+ New browser" when no tab exists yet). */
    __duckyOpenPluginUiTab?: typeof requestOpenPluginUiTab;
  }
}

if (typeof window !== "undefined") {
  window.__duckyOpenPluginUiTab = requestOpenPluginUiTab;
  window.addEventListener("pointerdown", () => agentsTabs.clear(), true);
}

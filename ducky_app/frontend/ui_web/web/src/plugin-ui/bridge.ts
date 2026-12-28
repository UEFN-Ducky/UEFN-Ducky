import { alertFromHost, confirmFromHost } from "../contexts/ConfirmModalContext";
import { pickModelFromHost } from "./PluginModelPickerHost";
import { pluginLlmCompleteAsync } from "./pluginLlmAsync";
/**
 * Host ↔ plugin iframe postMessage bridge.
 *
 * To add a method: put one entry in BRIDGE_HANDLERS. No other file needs changing.
 */

import { BRIDGE_CHANNEL, PANEL_ACTION_PREFIX } from "./constants";
import { requestOpenSettings } from "../navigation/openSettingsTab";
import type { SettingsTab } from "../views/SettingsView";
import { isTextEditingContext } from "../navigation/useUndoShortcuts";
import { isAgentsTab, requestOpenPluginUiTab } from "./openPluginUiTab";
import { requestPanelItem } from "./panelOpenItem";
import { setPanelMemory, setPanelRestorable } from "./panelMemory";
import { getApi, isRemote } from "../hooks/usePanelApi";
import { getDirectTransport } from "../remote/directTransport";
import { pluginPrefsKey } from "../hooks/pluginPrefsStorage";
import { pluginPrefsReady } from "../hooks/usePluginUiPrefs";
import { getPluginThemeVars } from "./pluginTheme";
import { alertRefusedWrite, refusedFromResult } from "./scopeAlerts";
import { pluginUiTabId, type BridgeRequest, type BridgeResponse } from "./types";
import { closeDock, dockSnapshot, getDock, offsetOf, openDock, sanitizeChoices, sanitizeTheme, setDock, type DockState } from "./pluginChatDockStore";
import { enqueueComposerDraft } from "../hooks/chatComposerCache";
import { getZen, setZen } from "../utils/zen";

export type BridgeContext = {
  pluginId: string;
  panelId: string;
  /** Full editor tab id — pane identity; differs from pluginUiTabId for instance tabs. */
  tabId?: string;
  version?: number;
  /** Project-relative path when this iframe is a file editor (PluginFilePane). */
  filePath?: string;
  /** The hosting iframe — used to translate in-iframe rects to app-page coords. */
  iframe?: HTMLIFrameElement | null;
  /** Set when the page is a title-bar `header.menus` dropdown (PluginHeaderMenu). */
  headerMenu?: HeaderMenuHost;
};

export type HeaderMenuDot = "error" | "warn" | "ok" | "local" | "";
export type HeaderMenuBadge = { dot: HeaderMenuDot; count: number };
/** What a header.menus page can do to its title-bar button. */
export type HeaderMenuHost = {
  badge: (badge: HeaderMenuBadge) => void;
  close: () => void;
  /** The page's content height in CSS px; the dropdown sizes to it (clamped). */
  size?: (height: number) => void;
};

function headerMenuHost(ctx: BridgeContext, method: string): HeaderMenuHost {
  if (!ctx.headerMenu) throw new Error(`${method}: only a header.menus page has a title-bar button`);
  return ctx.headerMenu;
}

type BridgeHandler = (
  ctx: BridgeContext,
  params: Record<string, unknown>,
) => unknown | Promise<unknown>;

/** Same per-account localStorage bag as usePluginUiPrefs. */
function readPluginPrefs(pluginId: string): Record<string, unknown> {
  try {
    const raw = localStorage.getItem(pluginPrefsKey());
    if (!raw) return {};
    const all = JSON.parse(raw) as Record<string, Record<string, unknown>>;
    const slot = all[pluginId];
    return slot && typeof slot === "object" && !Array.isArray(slot) ? { ...slot } : {};
  } catch {
    return {};
  }
}

/** One write at a time per plugin, so two quick saves never drop each other's key. */
const prefWrites = new Map<string, Promise<void>>();

/** Save one key into the app's copy of the plugin's prefs. Ducky writes some keys itself
 * (the Browser's agentSites, from the person's answer in a chat): sending the page's whole
 * local copy wiped them on its next save (every page the Browser loaded). */
function savePrefOnDisk(pluginId: string, id: string, value: unknown): void {
  const api = getApi();
  if (!api?.plugin_prefs_set) return;
  const run = (prefWrites.get(pluginId) ?? Promise.resolve()).then(async () => {
    let disk: Record<string, unknown> | null = null;
    try {
      const all = await api.plugin_prefs_get_all?.();
      if (all?.ok) disk = { ...(all.prefs?.[pluginId] ?? {}) };
    } catch {
      /* fall back to the page's copy */
    }
    const slot = disk ?? readPluginPrefs(pluginId);
    if (value === undefined) delete slot[id];
    else slot[id] = value;
    await api.plugin_prefs_set!(pluginId, slot).catch(() => undefined);
    if (!disk) return;
    try {  // the page's copy catches up with what Ducky wrote
      const raw = localStorage.getItem(pluginPrefsKey());
      const all = raw ? (JSON.parse(raw) as Record<string, Record<string, unknown>>) : {};
      localStorage.setItem(pluginPrefsKey(), JSON.stringify({ ...all, [pluginId]: slot }));
    } catch {
      /* the next hydrate brings it */
    }
  });
  prefWrites.set(pluginId, run.catch(() => undefined));
}

function writePluginPref(pluginId: string, id: string, value: unknown): void {
  try {
    const key = pluginPrefsKey();
    const raw = localStorage.getItem(key);
    const all = raw ? (JSON.parse(raw) as Record<string, Record<string, unknown>>) : {};
    const base = all && typeof all === "object" && !Array.isArray(all) ? all : {};
    const slot = { ...(base[pluginId] ?? {}) };
    if (
      typeof value === "boolean" ||
      typeof value === "string" ||
      typeof value === "number"
    ) {
      slot[id] = value;
    } else if (value === null) {
      delete slot[id];
    } else {
      throw new Error("prefs.set value must be boolean | string | number | null");
    }
    const next = { ...base, [pluginId]: slot };
    localStorage.setItem(key, JSON.stringify(next));
    savePrefOnDisk(pluginId, id, slot[id]);
    window.dispatchEvent(
      new CustomEvent("uefn-plugin-prefs", { detail: { pluginId } }),
    );
  } catch (err) {
    throw err instanceof Error ? err : new Error(String(err));
  }
}

/** A private window of the Browser (`…~private`, `…~private2`): its pages never keep a login,
 * whatever the settings say. */
const PRIVATE_WINDOW = /~private[a-z0-9]{0,5}$/;

/** How the launcher keeps a page's logins: `keep`, `lock` or `private`, with `lasting` when
 * cookies that have no end date must not outlive Ducky (`keepSession: false`). */
export function browserLoginWords(prefs: Record<string, unknown>, windowIds: string[]): string {
  if (prefs.logins === "private" || windowIds.some((id) => PRIVATE_WINDOW.test(id))) return "private";
  const base = prefs.logins === "lock" ? "lock" : "keep";
  return prefs.keepSession === false ? `${base} lasting` : base;
}

export const BROWSER_PLUGIN_ID = "browser";
/** What a Browser page may do to its locked logins; setting the lock up, locking and forgetting
 * them stay in Ducky's own settings. */
const PAGE_LOGIN_ACTIONS = new Set(["state", "unlock", "fresh"]);

const PAGE_TAB = /^[A-Za-z0-9_-]{1,24}$/;

/** Pane identity is ALWAYS under the plugin tab id — a plugin can only drive its own panes.
 * `params.tab` picks one of the page tabs inside it: `<tab id>::<page tab>`. */
function browserPaneId(ctx: BridgeContext, params?: Record<string, unknown>): string {
  const base = ctx.tabId || pluginUiTabId(ctx.pluginId, ctx.panelId);
  const tab = typeof params?.tab === "string" ? params.tab : "";
  return PAGE_TAB.test(tab) ? `${base}::${tab}` : base;
}

/** The editor tab's own panes: its id, or its page tabs `<tab id>::<page tab>`. */
export function ownsBrowserPane(tabId: string, paneId: string): boolean {
  return paneId === tabId || paneId.startsWith(`${tabId}::`);
}

/** "Open in new tab": ChatView stashes the popup URL for the freshly opened
 * instance tab; that tab's `browser.open` consumes it instead of its default. */
const paneInitialUrls = new Map<string, string>();

export function setBrowserPaneInitialUrl(tabId: string, url: string): void {
  paneInitialUrls.set(tabId, url);
}

function takeBrowserPaneInitialUrl(tabId: string): string {
  const url = paneInitialUrls.get(tabId) ?? "";
  paneInitialUrls.delete(tabId);
  return url;
}

/** Focus windows carry ?wid=… — the native pane must attach to the hosting OS window. */
function hostWindowWid(): string {
  try {
    return new URLSearchParams(window.location.search).get("wid") ?? "";
  } catch {
    return "";
  }
}

/** This window as panes name it in their `wid`. */
function thisWindow(): string {
  return hostWindowWid() || "main";
}

/** `panel.window`: whether the panel sits in a focus window, and whether that is in zen. */
export function panelWindow(): { focus: boolean; zen: boolean } {
  return { focus: document.body.classList.contains("focus-window"), zen: getZen() };
}

/** The window that last said it shows a pane (`browser_pane_state`, the answer to an open). */
const paneWindows = new Map<string, string>();

export function noteBrowserPaneWindow(paneId: string, wid: unknown): void {
  if (typeof wid === "string" && wid) paneWindows.set(paneId, wid);
}

/** The tab left this page or came back to it: where its panes were says nothing any more. */
export function forgetBrowserPaneWindows(tabId: string): void {
  for (const id of [...paneWindows.keys()]) if (ownsBrowserPane(tabId, id)) paneWindows.delete(id);
}

/** The pane's tab moved to another window: it is that window's to place and hide. */
function paneWentElsewhere(paneId: string): boolean {
  const wid = paneWindows.get(paneId);
  return !!wid && wid !== thisWindow();
}

function asFiniteNumber(v: unknown): number {
  const n = typeof v === "number" ? v : Number(v);
  return Number.isFinite(n) ? n : 0;
}

/**
 * Native-pane bounds tracking. The plugin reports its content rect once per
 * layout change; we remember it as INSET MARGINS from the iframe edges so the
 * host can re-derive the absolute rect every frame from the live iframe rect —
 * window resizes and layout shifts track at rAF speed with no bridge round-trip.
 */
type PaneInset = { left: number; top: number; right: number; bottom: number; visible: boolean };
/** x, y, width, height in CSS px. */
type Hole = [number, number, number, number];
/** `holes`: the panel's own popups over its page (its address bar's list), in iframe px. */
const paneInsets = new Map<string, { iframe: HTMLIFrameElement; inset: PaneInset; holes?: Hole[] }>();
/** What went to the launcher last per pane: its rounded numbers, why it hides, and whether it showed. */
type SentBounds = { nums: number[]; why: string; at: number; shown: boolean };
const lastSentBounds = new Map<string, SentBounds>();

function sameBounds(last: SentBounds | undefined, nums: number[], why: string): boolean {
  if (!last || last.why !== why || last.nums.length !== nums.length) return false;
  for (let i = 0; i < nums.length; i++) if (last.nums[i] !== nums[i]) return false;
  return true;
}

/** The frame's rect and inner size, read once per tick for all the panes in it. */
type FrameBox = { el: HTMLIFrameElement; rect: DOMRect; iw: number; ih: number };

function measureFrame(el: HTMLIFrameElement): FrameBox {
  const rect = el.getBoundingClientRect();
  return { el, rect, iw: el.clientWidth || rect.width, ih: el.clientHeight || rect.height };
}

/** Panes a panel opened or pinned (`browser.open` / `browser.bounds`): only an editor tab
 * that owns one runs the per-frame re-pin loop (PluginWebviewPane). */
const usedPanes = new Set<string>();
const usedPaneListeners = new Set<() => void>();

function setPaneUsed(paneId: string, used: boolean): void {
  if (usedPanes.has(paneId) === used) return;
  if (used) usedPanes.add(paneId);
  else usedPanes.delete(paneId);
  for (const fn of usedPaneListeners) fn();
}

/** True once this editor tab's panel opened or pinned a native browser pane that is still open. */
export function hasOwnBrowserPane(tabId: string): boolean {
  for (const id of usedPanes) if (ownsBrowserPane(tabId, id)) return true;
  return false;
}

export function subscribeBrowserPaneUse(fn: () => void): () => void {
  usedPaneListeners.add(fn);
  return () => usedPaneListeners.delete(fn);
}

/** Resend an unchanged rect once a minute (self-heals native drift, missed messages).
 * A rect changed by >= 1 px sends at once; tab mounts clear the dedupe. */
const BOUNDS_HEARTBEAT_MS = 60_000;

/**
 * When > 0, native WebView2 panes stay hidden so HTML modals / autocomplete
 * (main window or plugin iframe) paint above the OS-level browser control.
 */
let browserUiCoverDepth = 0;

/** Hide this window's panes, but for those `keep` names. The list holds the panes of every
 * window: hiding another one's left its page blank, for it never knew. A launcher that doesn't
 * say whose a pane is (`wid`): only panes this page placed itself. */
function hideOwnPanes(why: string, keep: (paneId: string) => boolean): void {
  const api = getApi();
  if (!api?.browser_pane_list) return;
  void api.browser_pane_list().then((res) => {
    for (const p of (res?.panes ?? []) as { pane_id?: string; wid?: string }[]) {
      const id = p.pane_id;
      if (!id || keep(id) || !(p.wid ? p.wid === thisWindow() : paneInsets.has(id))) continue;
      void api.browser_pane_set_bounds?.(id, 0, 0, 0, 0, 0, 0, false, why);
    }
  }).catch(() => undefined);
}

/** Hide/show this window's browser panes under HTML chrome (settings, address suggestions, a
 * tab drag). Each one's picture stands in for it. */
export function setBrowserUiCover(cover: boolean): void {
  browserUiCoverDepth += cover ? 1 : -1;
  if (browserUiCoverDepth < 0) browserUiCoverDepth = 0;
  if (isRemote()) return;
  for (const tabId of paneInsets.keys()) {
    lastSentBounds.delete(tabId);
    pushBrowserPaneBounds(tabId);
  }
  // Also hide panes that have no inset yet (boot.js settings over any tab).
  if (browserUiCoverDepth > 0) hideOwnPanes("ui_cover", (id) => browserUiCoverDepth === 0 || paneInsets.has(id));
}

/**
 * Escape hatch when shell.boot / browser overlays steal all clicks (left dock
 * locked, black content). Remove overlays, clear cover, hide stray panes, then
 * re-pin only panes that still have a mounted iframe inset.
 */
export function scrubPluginShellInterference(): void {
  try {
    document
      .querySelectorAll(".browser-settings-overlay, .browser-header-menu")
      .forEach((el) => el.remove());
  } catch {
    /* ignore */
  }
  browserUiCoverDepth = 0;
  if (isRemote()) return;
  // Bury this window's stray native panes so a mis-sized WebView cannot sit on the dock.
  hideOwnPanes("", (id) => {
    const entry = paneInsets.get(id);
    return !!entry?.iframe?.isConnected && entry.inset.visible;
  });
  // Re-pin only panes whose iframe is still mounted AND marked visible.
  for (const [tabId, entry] of paneInsets) {
    if (!entry.iframe?.isConnected || !entry.inset.visible) continue;
    lastSentBounds.delete(tabId);
    pushBrowserPaneBounds(tabId);
  }
}

declare global {
  interface Window {
    __duckySetBrowserUiCover?: (cover: boolean) => void;
    __duckyTakeBrowserPictures?: (on: boolean) => void;
    __duckyScrubPluginShell?: () => void;
  }
}

if (typeof window !== "undefined") {
  window.__duckySetBrowserUiCover = setBrowserUiCover;
  window.__duckyTakeBrowserPictures = takeBrowserPictures;
  window.__duckyScrubPluginShell = scrubPluginShellInterference;
}

/** Anything of Ducky's own UI drawn over a pane (a dialog and its dim layer, a menu, a
 * tooltip or hover card): the native pane can't go under HTML, so it hides while a
 * snapshot of the page stands in for it. */
const FLOATING_SELECTOR =
  '[role="dialog"],[role="alertdialog"],[role="tooltip"],[role="menu"],[role="listbox"],' +
  '[aria-modal="true"],[data-radix-popper-content-wrapper],.modal-backdrop,' +
  // Title-bar dropdowns (Apps, Terminals…) carry no role: only the strip a sample point hit was
  // cut out, so their list stayed under the Browser page (Dec 11 2026).
  '.menu-pop';
const COVER_CHECK_MS = 120;
/** How long the live page may stay up while its snapshot is on the way. */
const SNAPSHOT_WAIT_MS = 300;

/** `forced`: a cover over everything (`setBrowserUiCover`), not something found over the pane. */
type CoverState = { covered: boolean; forced: boolean; checkedAt: number; since: number; shot: "none" | "pending" | "shown" | "failed"; by: string; holes: Hole[] };
const coverStates = new Map<string, CoverState>();

type PaneShot = Promise<{ ok?: boolean; data?: string }>;
/** Pictures taken at the press on a tab, so a drag that follows has them at once. */
const earlyShots = new Map<string, PaneShot>();
let earlyShotsTimer: ReturnType<typeof setTimeout> | undefined;
/** An older picture would show a page that has gone on since. */
const EARLY_SHOT_MS = 3000;

/** Take a picture of each page on screen, or (`on` false) drop what was taken. */
export function takeBrowserPictures(on: boolean): void {
  clearTimeout(earlyShotsTimer);
  earlyShots.clear();
  if (!on || isRemote()) return;
  for (const [id, entry] of paneInsets) {
    if (!entry.inset.visible || !entry.iframe.isConnected || !lastSentBounds.get(id)?.shown) continue;
    const shot = getApi()?.browser_pane_snapshot?.(id);
    if (shot) earlyShots.set(id, shot.catch(() => ({ ok: false })));
  }
  if (earlyShots.size) earlyShotsTimer = setTimeout(() => earlyShots.clear(), EARLY_SHOT_MS);
}

export function paneCoveredByHtml(
  iframe: HTMLIFrameElement, x: number, y: number, w: number, h: number,
): boolean {
  return paneCoverer(iframe, x, y, w, h) !== "";
}

/** `tag#id.class[role]` of an element, for browser_status's hidden_why. */
function coverName(el: Element): string {
  const cls = typeof el.className === "string" ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 3) : [];
  const role = el.getAttribute("role");
  return `${el.tagName.toLowerCase()}${el.id ? `#${el.id}` : ""}${cls.map((c) => `.${c}`).join("")}${role ? `[role=${role}]` : ""}`;
}

/** Painted on screen: not faded out or hidden through an ancestor either. A popup kept in the
 * page at opacity 0 by its parent (a chat hover card beside an agent's Browser column) counted
 * as covering the pane, which then hid for good (Nov 1 2026). */
function painted(el: Element): boolean {
  const check = (el as Element & { checkVisibility?: (o: object) => boolean }).checkVisibility;
  return typeof check !== "function" || check.call(el, { opacityProperty: true, visibilityProperty: true });
}

/** The element of Ducky's own page over the pane's rect, named, or "" when nothing covers it. */
export function paneCoverer(
  iframe: HTMLIFrameElement, x: number, y: number, w: number, h: number,
): string {
  if (w < 8 || h < 8) return "";
  for (const px of [x + 3, x + w * 0.25, x + w / 2, x + w * 0.75, x + w - 3]) {
    for (const py of [y + 3, y + h / 2, y + h - 3]) {
      const hit = document.elementFromPoint(px, py);
      // A split line's grab strip reaches 4 px over the pane's edge: grabbing it hid the pane
      // (black) for the whole drag (Nov 7 2026). It draws nothing over the page.
      if (hit?.closest('[role="separator"]')) continue;
      if (hit && hit !== iframe && !hit.contains(iframe) && painted(hit)) return coverName(hit);
    }
  }
  for (const el of document.querySelectorAll<HTMLElement>(FLOATING_SELECTOR)) {
    if (el.contains(iframe)) continue;
    const r = el.getBoundingClientRect();
    if (r.width < 2 || r.height < 2 || r.right <= x || r.left >= x + w || r.bottom <= y || r.top >= y + h) continue;
    const st = getComputedStyle(el);
    if (st.visibility === "hidden" || st.display === "none" || Number(st.opacity) < 0.05 || !painted(el)) continue;
    return coverName(el);
  }
  return "";
}

/** A layer over this share of the pane is a cover (a dialog's dim layer), not a hole. */
const FULL_COVER = 0.9;

/** Ducky's own UI over the pane as rects cut out of the native page (CSS px on the app page),
 * so a menu, the tour card or a tooltip shows and the page around it stays live. A layer over
 * (nearly) the whole pane counts by its children (the tour's card, a dialog's box); null when
 * even those cover it all: then the page hides and its snapshot stands in, as before. */
export function paneHoles(iframe: HTMLIFrameElement, x: number, y: number, w: number, h: number): Hole[] | null {
  const holes: Hole[] = [];
  const seen = new Set<Element>();
  let full = false;
  const add = (el: Element, depth: number): void => {
    if (seen.has(el) || el.contains(iframe) || !painted(el)) return;
    seen.add(el);
    const r = el.getBoundingClientRect();
    const left = Math.max(r.left, x);
    const top = Math.max(r.top, y);
    const right = Math.min(r.right, x + w);
    const bottom = Math.min(r.bottom, y + h);
    if (right - left < 2 || bottom - top < 2) return;
    if ((right - left) * (bottom - top) < FULL_COVER * w * h) {
      holes.push([left, top, right - left, bottom - top]);
    } else if (depth < 2 && el.children.length) {
      for (const child of el.children) add(child, depth + 1);
    } else if (el.children.length) {
      full = true;
    } // ponytail: an empty full-pane layer is a dim or a click shield: the page shows through it.
  };
  for (const px of [x + 3, x + w * 0.25, x + w / 2, x + w * 0.75, x + w - 3]) {
    for (const py of [y + 3, y + h / 2, y + h - 3]) {
      const hit = document.elementFromPoint(px, py);
      if (!hit || hit === iframe || hit.contains(iframe) || hit.closest('[role="separator"]')) continue;
      add(hit.closest(FLOATING_SELECTOR) ?? hit, 0);
    }
  }
  for (const el of document.querySelectorAll(FLOATING_SELECTOR)) add(el, 0);
  return holes.length ? holes.slice(0, 16) : full ? null : [];
}

/** A box in a panel's own coordinates moved onto the app page (the iframe's offset added). */
export function panelBoxOnPage(iframe: HTMLIFrameElement | null | undefined, box: unknown): Record<string, number> | null {
  const b = (box && typeof box === "object" ? box : null) as Record<string, unknown> | null;
  if (!b || !iframe) return null;
  const frame = iframe.getBoundingClientRect();
  return { left: frame.left + Number(b.left), top: frame.top + Number(b.top), width: Number(b.width), height: Number(b.height) };
}

function postPaneSnapshot(iframe: HTMLIFrameElement, paneId: string, data: string): void {
  iframe.contentWindow?.postMessage(
    { channel: BRIDGE_CHANNEL, event: { type: "browser_pane_snapshot", pane_id: paneId, data } }, "*");
}

/** False while HTML covers the pane and its snapshot is up (or took too long). */
function showPaneUncovered(paneId: string, iframe: HTMLIFrameElement, x: number, y: number, w: number, h: number): boolean {
  const now = Date.now();
  const forced = browserUiCoverDepth > 0;
  let st = coverStates.get(paneId);
  if (!st) {
    st = { covered: false, forced: false, checkedAt: 0, since: 0, shot: "none", by: "", holes: [] };
    coverStates.set(paneId, st);
  }
  if (now - st.checkedAt >= COVER_CHECK_MS || st.forced !== forced) {
    st.checkedAt = now;
    st.forced = forced;
    st.by = forced ? "" : paneCoverer(iframe, x, y, w, h);
    // Popups over part of the page are cut out of it (holes); only a cover of it all hides it.
    const holes = st.by ? paneHoles(iframe, x, y, w, h) : [];
    st.holes = holes ?? [];
    const covered = forced || (st.by !== "" && holes === null);
    if (covered && !st.covered) {
      st.since = now;
      st.shot = "pending";
      const state = st;
      const shot: PaneShot | undefined = earlyShots.get(paneId) ?? getApi()?.browser_pane_snapshot?.(paneId);
      earlyShots.delete(paneId);
      void shot
        ?.then((res) => {
          if (state.covered && res?.ok && res.data) {
            postPaneSnapshot(iframe, paneId, res.data);
            state.shot = "shown";
          } else if (state.covered) {
            state.shot = "failed";
          }
          lastSentBounds.delete(paneId);
        })
        .catch(() => {
          if (state.covered) state.shot = "failed";
          lastSentBounds.delete(paneId);
        });
    } else if (!covered && st.covered) {
      if (st.shot === "shown") setTimeout(() => postPaneSnapshot(iframe, paneId, ""), 80);
      st.shot = "none";
    }
    st.covered = covered;
  }
  if (!st.covered) return true;
  // No picture to stand in: the live page stays up (over the HTML) rather than a blank pane.
  // Under a tab drag it hides all the same: the live page would swallow the drag.
  if (st.shot === "failed") return !forced;
  return st.shot === "pending" && now - st.since < SNAPSHOT_WAIT_MS;
}

/** Instead of a reason to hide, for a page that is shown (the launcher's word). */
const KEYBOARD_STAYS = "keyboard_stays";

/** A page that comes on screen takes the keyboard, as in any browser: but not out of a field of
 * Ducky's the person types in, and not because an agent opened it. */
function keyboardStays(paneId: string, iframe: HTMLIFrameElement): boolean {
  const at = document.hasFocus() ? document.activeElement : null;
  if (at === iframe) return false; // the person is in this very panel
  return isTextEditingContext(at) || isAgentsTab(paneId.split("::")[0]);
}

/** Re-pin every pane this editor tab owns (its page tabs, or its one pane), each frame. A page
 * tab that is hidden and was already told so is skipped: ten open tabs cost one layout read. */
export function pushOwnBrowserPanes(tabId: string, iframe?: HTMLIFrameElement | null): void {
  let box: FrameBox | undefined;
  let any = false;
  for (const [id, entry] of paneInsets) {
    if (id === tabId || !ownsBrowserPane(tabId, id)) continue;
    any = true;
    // Its next own browser.bounds (or a mount, a cover change) tells the launcher again.
    if (!entry.inset.visible && lastSentBounds.get(id)?.shown === false) continue;
    const el = iframe && iframe.isConnected ? iframe : entry.iframe;
    if (!el?.isConnected) continue;
    if (box?.el !== el) box = measureFrame(el);
    pushBrowserPaneBounds(id, el, box);
  }
  if (!any) pushBrowserPaneBounds(tabId, iframe);
}

/** Re-pin the native pane from the current iframe rect + last reported inset. `box`: the frame
 * already measured this tick. */
export function pushBrowserPaneBounds(tabId: string, iframe?: HTMLIFrameElement | null, box?: FrameBox): void {
  if (isRemote() || paneWentElsewhere(tabId)) return;
  const el = iframe && iframe.isConnected ? iframe : paneInsets.get(tabId)?.iframe;
  if (!el || !el.isConnected) return;
  // If the plugin's first browser.bounds failed, still pin to the full iframe —
  // otherwise rAF silently no-ops forever (URL updates, content stays black).
  let entry = paneInsets.get(tabId);
  if (!entry) {
    entry = {
      iframe: el,
      inset: { left: 0, top: 0, right: 0, bottom: 0, visible: true },
    };
    paneInsets.set(tabId, entry);
  }
  // Insets survive tab switches; rebind them to the freshly mounted iframe.
  if (el !== entry.iframe) entry.iframe = el;
  const api = getApi();
  if (!api?.browser_pane_set_bounds) return;
  const { rect, iw, ih } = box?.el === el ? box : measureFrame(el);
  if (iw < 4 || ih < 4) return;
  const { left, top, right, bottom, visible: insetVisible } = entry.inset;
  const x = rect.x + left;
  const y = rect.y + top;
  const w = Math.max(iw - left - right, 0);
  const h = Math.max(ih - top - bottom, 0);
  const visible = insetVisible && showPaneUncovered(tabId, el, x, y, w, h);
  const last = lastSentBounds.get(tabId);
  // Why a pane on screen stays hidden, for browser_status (Nov 1 2026: an agent-opened
  // localhost page stayed blank on screen with nothing saying why).
  const why = visible ? (last?.shown ? last.why : keyboardStays(tabId, el) ? KEYBOARD_STAYS : "")
    : browserUiCoverDepth > 0 ? `ui_cover ${browserUiCoverDepth}`
    : !insetVisible ? "panel_hidden"
    : `covered_by ${coverStates.get(tabId)?.by || "?"}`;
  const holes: Hole[] = !visible ? [] : [
    ...(coverStates.get(tabId)?.holes ?? []),
    ...(entry.holes ?? []).map(([hx, hy, hw, hh]): Hole => [rect.x + hx, rect.y + hy, hw, hh]),
  ];
  const vw = window.innerWidth;
  const vh = window.innerHeight;
  const nums = [x, y, w, h, vw, vh, visible ? 1 : 0, ...holes.flat()].map((n) => Math.round(Number(n)));
  const now = Date.now();
  if (sameBounds(last, nums, why) && now - last!.at < BOUNDS_HEARTBEAT_MS) return;
  lastSentBounds.set(tabId, { nums, why, at: now, shown: visible });
  void api
    .browser_pane_set_bounds(tabId, x, y, w, h, vw, vh, visible, why, holes)
    .then((res) => {
      // Remote deny / missing method → undefined. Do not retry every frame.
      if (res === undefined) return;
      // "pane not open" is an answer, not a hiccup: a plugin tab with no browser pane
      // retried it every frame (~7 bridge calls/s, the app's main UI lag). It waits for the
      // heartbeat; browser.open clears the dedupe once the pane exists.
      if (res?.error === "pane not open") return;
      if (!res || res.ok === false) lastSentBounds.delete(tabId);
    })
    .catch(() => lastSentBounds.delete(tabId));
}

/** Mount generation — hides scheduled on unmount must not win over a remount. */
const paneMountGen = new Map<string, number>();

/** Plugin tabs on screen right now (two groups side by side, a title-bar plugin menu open over
 * a tab): their panes are theirs to place, never another tab's to hide. */
const tabsOnScreen = new Set<string>();

/** Tab became active again: bump gen, force visible, clear dedupe. */
export function beginBrowserPaneMount(tabId: string): void {
  tabsOnScreen.add(tabId);
  forgetBrowserPaneWindows(tabId);
  paneMountGen.set(tabId, (paneMountGen.get(tabId) ?? 0) + 1);
  const entry = paneInsets.get(tabId);
  if (entry) entry.inset.visible = true;
  lastSentBounds.delete(tabId);
  // Stuck cover depth from address-bar autocomplete left every pane black.
  browserUiCoverDepth = 0;
  if (isRemote()) return;
  // Immediately hide this window's native panes of tabs that are off screen so a stale YouTube
  // layer cannot sit on top of this tab's toolbar while we wait for the first bounds tick. A tab
  // that is on screen keeps its page: every plugin panel runs this when it shows, and until
  // Dec 10 2026 opening a title-bar plugin menu (or a plugin tab in another group) hid the
  // Browser tab's page beside it, which came back only with the once-a-minute re-pin.
  // Page tabs that were on screen when this tab was left come back on screen.
  for (const id of shownBeforeUnmount.get(tabId) ?? []) {
    const own = paneInsets.get(id);
    if (own) own.inset.visible = true;
    lastSentBounds.delete(id);
  }
  shownBeforeUnmount.delete(tabId);
  hideOwnPanes("tab_off_screen", (id) => [...tabsOnScreen].some((shown) => ownsBrowserPane(shown, id)));
}

/** Page tabs (`<tab>::<page tab>`) that were visible when their editor tab was left. */
const shownBeforeUnmount = new Map<string, string[]>();

/** Unmount (tab switch): hide native pane, but ignore the hide if we remounted. A pane whose tab
 * moved to another window is on screen there: nothing is sent for it. */
export function hideBrowserPaneOnUnmount(tabId: string): void {
  tabsOnScreen.delete(tabId);
  const hideGen = paneMountGen.get(tabId) ?? 0;
  const subs = [...paneInsets.keys()].filter((id) => id !== tabId && ownsBrowserPane(tabId, id));
  shownBeforeUnmount.set(tabId, subs.filter((id) => paneInsets.get(id)?.inset.visible));
  for (const id of [tabId, ...subs]) {
    lastSentBounds.delete(id);
    const entry = paneInsets.get(id);
    if (entry) entry.inset.visible = false;
  }
  if (isRemote()) return;
  for (const id of [tabId, ...subs]) {
    if (paneWentElsewhere(id)) continue;
    void getApi()
      ?.browser_pane_set_bounds?.(id, 0, 0, 0, 0, 0, 0, false, "tab_off_screen")
      ?.finally(() => {
        // Late hide after remount would leave a blank/brown pane — re-pin.
        if ((paneMountGen.get(tabId) ?? 0) !== hideGen) {
          pushBrowserPaneBounds(id);
        }
      });
  }
}

/** Forget all tracking state (tab actually closed). */
export function clearBrowserPaneBounds(tabId: string): void {
  for (const id of [...paneInsets.keys(), ...coverStates.keys()]) {
    if (!ownsBrowserPane(tabId, id)) continue;
    paneInsets.delete(id);
    lastSentBounds.delete(id);
    coverStates.delete(id);
  }
  for (const id of [...usedPanes]) if (ownsBrowserPane(tabId, id)) setPaneUsed(id, false);
  lastSentBounds.delete(tabId);
  paneMountGen.delete(tabId);
  shownBeforeUnmount.delete(tabId);
}

/** tabId → push subscription for plugin iframes */
export const pluginPushSubscriptions = new Map<
  string,
  { pluginId: string; types: Set<string> }
>();

/** Events the host tells panels itself, in their documented shape: the scope bar sends
 * `plugin_scope_changed` with `reason` and `keys`. The raw app push of that name (every
 * sync round, lock and mode change, other plugins' too) carries no `reason`, so a panel
 * that subscribed to it read each one as a switch and started over. Live messages, peers,
 * holds, groupmates' live states and the group's shared values reach only their own
 * plugin's panels (`live.message`, `live.peers`, `live.holds`, `live.memberState`,
 * `live.shared`), and the peer
 * connections' commands (`rtc_cmd`: offers and sealed bytes) never reach a panel. */
const HOST_TOLD_EVENTS = new Set(["plugin_scope_changed", "live_message", "live_peers", "live_holds",
  "live_member_state", "live_shared", "rtc_cmd"]);

export function shouldForwardPluginPush(
  tabId: string,
  pluginId: string,
  eventType: string,
): boolean {
  if (HOST_TOLD_EVENTS.has(eventType)) return false;
  const sub = pluginPushSubscriptions.get(tabId);
  if (!sub || sub.pluginId !== pluginId) return false;
  if (sub.types.size === 0) return true;
  return sub.types.has(eventType);
}

const viewId = (v: unknown) => (typeof v === "string" ? v.replace(/[^A-Za-z0-9._:-]/g, "").slice(0, 64) : "");

/** A pointer, selection, view or tab click from the host script, sent to teammates live in
 * the group: where it is (an anchor selector), a pointer's point as fractions of that
 * element, a view's id, the plugin's name for its screen (`at`) and scroll positions.
 * Pointers, selections and the leader's views may drop (the next replaces them); tab clicks
 * and a member's own moves go reliably. A member's own move asks the leader (`ask`, to its
 * device `to`); `o` names the page that did it first. */
function liveHost(ctx: BridgeContext, topic: "ducky.pointer" | "ducky.select" | "ducky.view" | "ducky.nav",
  params: Record<string, unknown>) {
  const anchor = typeof params.anchor === "string" ? params.anchor.slice(0, 400) : "";
  const frac = (v: unknown) => (typeof v === "number" && Number.isFinite(v) ? Math.max(0, Math.min(1, v)) : 0);
  const o = typeof params.o === "string" ? params.o.replace(/[^A-Za-z0-9:]/g, "").slice(0, 40) : "";
  const ask = params.ask ? { ask: 1 } : {};
  const to = params.ask && typeof params.to === "string" ? params.to.slice(0, 80) : "";
  const v = params.v === undefined ? {} : { v: viewId(params.v) };
  let data: Record<string, unknown>;
  if (topic === "ducky.view") {
    const scroll = Array.isArray(params.scroll) ? params.scroll.slice(0, 8).flatMap((s) => {
      const row = s as { anchor?: unknown; top?: unknown; left?: unknown };
      return typeof row?.anchor === "string" && typeof row.top === "number" && typeof row.left === "number"
        ? [{ anchor: row.anchor.slice(0, 400), top: Math.round(row.top), left: Math.round(row.left) }] : [];
    }) : [];
    const at = typeof params.at === "string" ? params.at.slice(0, 400) : "";
    data = { v: viewId(params.v), ...(at ? { at } : {}), scroll, ...ask };
  } else {
    if (!anchor) return { ok: false };
    data = topic === "ducky.pointer" ? { anchor, fx: frac(params.fx), fy: frac(params.fy), v: viewId(params.v) }
      : topic === "ducky.nav" ? { anchor, ...v, ...(o ? { o } : {}), ...ask } : { anchor };
  }
  const fast = (topic === "ducky.pointer" || topic === "ducky.select" || topic === "ducky.view") && !params.ask;
  void getApi()?.plugin_live_send?.(ctx.pluginId, topic, data, to, fast)?.catch(() => {});
  return { ok: true };
}

/**
 * Host data service (docs + files in the active scope, Personal or a shared space).
 * One panel API dispatcher; the host always uses the iframe's own plugin id.
 */
export const HOST_DATA_OPS = [
  "scope.get",
  "data.get",
  "data.put",
  "data.list",
  "data.delete",
  "files.put",
  "files.get",
  "files.list",
  "files.delete",
] as const;

function hostDataHandler(op: string): BridgeHandler {
  return async (ctx, params) => {
    const api = getApi();
    if (!api?.plugin_data) throw new Error("plugin data unavailable");
    const out = await api.plugin_data(ctx.pluginId, op, params);
    const refused = refusedFromResult(ctx.pluginId, out);
    if (refused) alertRefusedWrite(refused);
    if (out?.ok === false && out.error) throw new Error(String(out.error));
    return out;
  };
}

/** The only plugin whose pages may call the team API, and the methods (panel_api_store.py). */
const TEAM_PLUGIN_ID = "account";
export const TEAM_API_METHODS = new Set([
  "live_overview", "live_team_join", "live_team_invite", "live_team_leave", "plugin_team_overview",
  "plugin_scope_status", "plugin_scope_choices", "plugin_scope_set_all", "plugin_scope_set",
  "plugin_scope_sync", "plugin_scope_retry", "plugin_scope_drop", "plugin_scope_activity",
  "plugin_scope_lock", "plugin_scope_unlock", "plugin_scope_break", "plugin_scope_ask",
  "plugin_scope_resolve", "plugin_scope_restore", "plugin_scope_history", "plugin_scope_mode",
  "plugin_scope_push", "plugin_scope_pull", "plugin_scope_save_unsent",
]);

/**
 * Allowlisted bridge methods. Add new capabilities here only.
 * Keys are what the plugin calls via `postMessage({ method: "…" })`.
 */
export const BRIDGE_HANDLERS: Record<string, BridgeHandler> = {
  /** header.menus page: the dot (`error`/`warn`/`ok`/`local`, "" = none) and count on its button. */
  header_menu_badge: (ctx, params) => {
    const dot = ["error", "warn", "ok", "local"].includes(String(params.dot)) ? (params.dot as HeaderMenuDot) : "";
    const n = Number(params.count);
    headerMenuHost(ctx, "header_menu_badge").badge({ dot, count: Number.isFinite(n) && n > 0 ? Math.floor(n) : 0 });
    return { ok: true };
  },
  /** header.menus page: its content height in CSS px, so the dropdown fits it (no fixed box). */
  header_menu_size: (ctx, params) => {
    const n = Number(params.height);
    if (!Number.isFinite(n) || n <= 0) return { ok: false };
    headerMenuHost(ctx, "header_menu_size").size?.(Math.ceil(n));
    return { ok: true };
  },
  /** header.menus page: close its dropdown (a menu item that opened a tab). */
  header_menu_close: (ctx) => {
    headerMenuHost(ctx, "header_menu_close").close();
    return { ok: true };
  },
  /** Open or focus one of this plugin's own panels (`panel:<panelId>`) or a Settings tab
   * (`settings:<Tab>`). `item` is a section the panel gets as bridge event `panel.open_item`
   * (also sent as `panel.item`). From a header menu, the menu closes after. */
  "panel.open": (ctx, params) => {
    const action = typeof params.action === "string" ? params.action.trim() : "";
    const item = params.item == null ? "" : typeof params.item === "string" ? params.item.trim() : null;
    if (item === null || item.length > 64) throw new Error("panel.open: item must be a short string");
    if (action.startsWith(PANEL_ACTION_PREFIX)) {
      const panelId = action.slice(PANEL_ACTION_PREFIX.length).trim().toLowerCase();
      // A bare id only: `plugin:other/panel` or `other:panel` would name another plugin's panel.
      if (!/^[a-z0-9][a-z0-9._-]{0,63}$/.test(panelId)) {
        throw new Error(`panel.open: not one of this plugin's panels: ${panelId}`);
      }
      const pid = ctx.pluginId.trim().toLowerCase();
      if (item) requestPanelItem(pid, panelId, item);
      requestOpenPluginUiTab(pid, panelId);
    } else if (action.startsWith("settings:")) {
      const tab = action.slice("settings:".length).trim();
      if (!/^[A-Za-z0-9][A-Za-z0-9 &._-]{0,39}$/.test(tab)) throw new Error(`panel.open: bad Settings tab: ${tab}`);
      requestOpenSettings(tab as SettingsTab);
    } else {
      throw new Error(`panel.open: unknown action: ${action}`);
    }
    ctx.headerMenu?.close();
    return { ok: true };
  },
  "plugin.info": (ctx) => ({
    pluginId: ctx.pluginId,
    panelId: ctx.panelId,
    version: ctx.version ?? null,
    filePath: ctx.filePath ?? null,
  }),
  /** The window the panel sits in: `{focus, zen}`. Changes come as the event `panel.window`. */
  "window.get": () => panelWindow(),
  /** Zen mode of the focus window the panel sits in (`on`); answers as `window.get`. */
  "window.zen": (_ctx, params) => {
    if (!panelWindow().focus) throw new Error("window.zen: only in a window of its own");
    setZen(params.on === true);
    return panelWindow();
  },
  /** The page saves what it shows and opens there again, so Ducky may unload it while its tab
   * is hidden (`on: false` takes that back). Asked for on each load; see event `panel.sleep`. */
  "panel.restorable": (ctx, params) => {
    setPanelRestorable(paneKey(ctx), params.on !== false);
    return { ok: true };
  },
  /** The MB of shapes, pictures and buffers the page holds now, for Ducky's memory report. */
  "panel.memory": (ctx, params) => {
    const mb = Number(params.mb);
    if (!Number.isFinite(mb) || mb < 0) throw new Error("panel.memory: mb must be a number of MB");
    setPanelMemory(paneKey(ctx), Math.min(mb, 65536));
    return { ok: true };
  },
  /** Appearance CSS custom properties (no leading --). Live updates: appearance_theme push. */
  "theme.get": () => ({ vars: getPluginThemeVars() }),
  /** One of this plugin's own files (or the UI kit's) from the desktop, for a page the
   * phone panel built over the PC link: its later fetches and media (public/plugin-frame.js). */
  "desktop.file": async (ctx, params) => {
    const path = new URL(String(params.path || ""), "https://desktop.invalid").pathname;
    const query = String(params.path || "").split("?")[1];
    // A signed page's loads carry its folder token (`/plugin-ui/~<token>/<plugin>/…`); the
    // plugin is checked without it, and the desktop checks the token is that plugin's.
    const plain = path.replace(/^\/plugin-ui\/~[0-9a-f]{32}\//, "/plugin-ui/");
    if (!plain.startsWith(`/plugin-ui/${ctx.pluginId}/`) && !plain.startsWith("/plugin-ui/_kit/")) {
      throw new Error("not one of this plugin's files");
    }
    const transport = getDirectTransport();
    if (!transport) throw new Error("no PC link");
    const res = await transport.fetchBlob(query ? `${path}?${query}` : path);
    return { status: res.status, type: res.headers.get("Content-Type") || "", body: await res.arrayBuffer() };
  },
  /** Sent by the error reporter the host puts in every panel page: uncaught errors,
   * rejected promises and console.error, kept per plugin for ducky_plugin_errors. */
  "panel.error": async (ctx, params) => {
    const text = (v: unknown, max: number) => String(v ?? "").slice(0, max);
    await getApi()?.plugin_panel_error?.(
      ctx.pluginId,
      ctx.panelId,
      text(params.kind, 16),
      text(params.message, 1000),
      text(params.stack, 4000),
    );
    return { ok: true };
  },
  // Native WebView2 browser pane (backend browser_overlay). Real Chromium pinned
  // over the panel's reported rect — no X-Frame-Options limits, and no pywebview
  // JS bridge is injected into the visited page.
  "browser.open": async (ctx, params) => {
    const api = getApi();
    if (!api?.browser_pane_open) throw new Error("browser panes unavailable");
    const paneId = browserPaneId(ctx, params);
    // The page of a tab that just left for another window must not fetch its pane back.
    if (paneWentElsewhere(paneId)) return { ok: false, error: "shown in another window" };
    // Read too early, someone's "private" would be missed and their logins kept.
    await pluginPrefsReady();
    // `keepLogins` (until Dec 2026) doesn't count: Save wrote false for everyone, chosen or not.
    const tab = ctx.tabId || pluginUiTabId(ctx.pluginId, ctx.panelId);
    const logins = browserLoginWords(readPluginPrefs(BROWSER_PLUGIN_ID), [tab, hostWindowWid()]);
    // A pending "open in new tab" URL wins over the plugin's own start URL.
    const url = takeBrowserPaneInitialUrl(paneId) || (typeof params.url === "string" ? params.url : "");
    lastSentBounds.delete(paneId);
    const opened = await api.browser_pane_open(paneId, url, hostWindowWid(), logins);
    // A frame that pinned while the pane was still opening got "pane not open": pin again now.
    lastSentBounds.delete(paneId);
    noteBrowserPaneWindow(paneId, (opened as { wid?: unknown } | undefined)?.wid);
    setPaneUsed(paneId, true);
    return opened;
  },
  "browser.bounds": (ctx, params) => {
    // Params are CSS px in the IFRAME's coordinate space. Store as edge insets so
    // pushBrowserPaneBounds can re-derive the absolute rect every frame.
    const tabId = browserPaneId(ctx, params);
    const iframe = ctx.iframe;
    if (!iframe) throw new Error("browser panes unavailable");
    const x = asFiniteNumber(params.x);
    const y = asFiniteNumber(params.y);
    const w = asFiniteNumber(params.width);
    const h = asFiniteNumber(params.height);
    const iw = iframe.clientWidth;
    const ih = iframe.clientHeight;
    // The panel's own popups over its page ({x, y, width, height} in iframe px): cut out of it.
    const holes = (Array.isArray(params.holes) ? params.holes : [])
      .map((r: Record<string, unknown>): Hole => [asFiniteNumber(r?.x), asFiniteNumber(r?.y), asFiniteNumber(r?.width), asFiniteNumber(r?.height)])
      .filter(([, , hw, hh]: Hole) => hw > 0 && hh > 0)
      .slice(0, 8);
    paneInsets.set(tabId, {
      iframe,
      inset: {
        left: x,
        top: y,
        right: Math.max(iw - (x + w), 0),
        bottom: Math.max(ih - (y + h), 0),
        visible: params.visible !== false,
      },
      holes,
    });
    setPaneUsed(tabId, true);
    pushBrowserPaneBounds(tabId, iframe);
    // holes: this app cuts popups out of the page, so the panel keeps its page up under them.
    return { ok: true, holes: true };
  },
  "browser.navigate": async (ctx, params) => {
    const api = getApi();
    if (!api?.browser_pane_navigate) throw new Error("browser panes unavailable");
    const url = typeof params.url === "string" ? params.url : "";
    if (!url) throw new Error("browser.navigate requires url");
    return await api.browser_pane_navigate(browserPaneId(ctx, params), url);
  },
  "browser.command": async (ctx, params) => {
    const api = getApi();
    if (!api?.browser_pane_command) throw new Error("browser panes unavailable");
    const command = typeof params.command === "string" ? params.command : "";
    // Warming a browser up is the app's own business: a page asking for it could keep one running.
    if (command === "warm") throw new Error("browser.command: warm is not for pages");
    // Only `shield` (the sites the ad/tracker blocker is off for) takes an argument: no other
    // command, DevTools least of all, gets one from a plugin.
    if (command === "shield") {
      const off = (Array.isArray(params.off) ? params.off : []).filter((h): h is string => typeof h === "string");
      return await api.browser_pane_command(browserPaneId(ctx, params), command, { off: off.slice(0, 500) });
    }
    return await api.browser_pane_command(browserPaneId(ctx, params), command);
  },
  "browser.state": async (ctx, params) => {
    const api = getApi();
    if (!api?.browser_pane_state) throw new Error("browser panes unavailable");
    return await api.browser_pane_state(browserPaneId(ctx, params));
  },
  /** The Browser's locked logins: `{action: "state" | "unlock" | "fresh"}`. Other plugins never
   * learn whether someone keeps logins here. */
  "browser.logins": async (ctx, params) => {
    if (ctx.pluginId !== BROWSER_PLUGIN_ID) throw new Error("browser.logins: only the Browser's own pages");
    const action = typeof params.action === "string" ? params.action : "";
    if (!PAGE_LOGIN_ACTIONS.has(action)) throw new Error(`browser.logins: unknown action: ${action || "(none)"}`);
    const api = getApi();
    if (!api?.browser_pane_logins) return { ok: false, error: "unknown" };
    return await api.browser_pane_logins(action);
  },
  /** This tab's open page tabs (after a reload the page reattaches to them). */
  "browser.tabs": async (ctx) => {
    const api = getApi();
    if (!api?.browser_pane_list) throw new Error("browser panes unavailable");
    const base = browserPaneId(ctx);
    const res = await api.browser_pane_list();
    // `tab`: this editor tab's own id, so a page can find what it saved under it.
    return { ok: true, tab: base, panes: (res?.panes ?? []).filter((p) => p.pane_id && ownsBrowserPane(base, p.pane_id)) };
  },
  "browser.close": async (ctx, params) => {
    const api = getApi();
    if (!api?.browser_pane_close) throw new Error("browser panes unavailable");
    const paneId = browserPaneId(ctx, params);
    clearBrowserPaneBounds(paneId);
    return await api.browser_pane_close(paneId);
  },
  /** Hide native panes under HTML overlays (autocomplete / nested dialogs). */
  "browser.ui_cover": (_ctx, params) => {
    setBrowserUiCover(params.cover !== false && params.cover !== 0);
    return { ok: true, covered: browserUiCoverDepth > 0 };
  },
  /** Open Browser settings modal (shell.boot) above the OS WebView2 layer. */
  "browser.open_settings": () => {
    window.dispatchEvent(new CustomEvent("ducky:browser-settings"));
    return { ok: true };
  },
  "browser.runtime_info": async () => {
    const api = getApi();
    if (!api?.browser_runtime_info) throw new Error("browser_runtime_info unavailable");
    return await api.browser_runtime_info();
  },
  "browser.site_security": async (ctx, params) => {
    const api = getApi();
    if (!api?.browser_site_security) throw new Error("browser_site_security unavailable");
    return await api.browser_site_security(browserPaneId(ctx, params));
  },
  "prefs.get": (ctx, params) => {
    const prefs = readPluginPrefs(ctx.pluginId);
    const id = typeof params.id === "string" ? params.id : "";
    if (!id) return { prefs };
    return { id, value: prefs[id] ?? null };
  },
  "prefs.set": (ctx, params) => {
    const id = typeof params.id === "string" ? params.id : "";
    if (!id) throw new Error("prefs.set requires id");
    writePluginPref(ctx.pluginId, id, params.value ?? null);
    return { ok: true };
  },
  "ui.confirm": async (ctx, params) => {
    // A plugin's "are you sure?" is Ducky's own confirm modal, not a bar inside the panel.
    const message = typeof params.message === "string" ? params.message.trim() : "";
    if (!message) throw new Error("ui.confirm requires message");
    const result = await confirmFromHost({
      title: typeof params.title === "string" && params.title.trim() ? params.title.trim() : ctx.pluginId,
      message,
      confirmLabel: typeof params.confirm === "string" && params.confirm.trim() ? params.confirm.trim() : undefined,
      cancelLabel: typeof params.cancel === "string" && params.cancel.trim() ? params.cancel.trim() : undefined,
      danger: params.danger === true,
    });
    return { confirmed: result === true };
  },
  "ui.alert": async (ctx, params) => {
    const message = typeof params.message === "string" ? params.message.trim() : "";
    if (!message) throw new Error("ui.alert requires message");
    await alertFromHost({
      title: typeof params.title === "string" && params.title.trim() ? params.title.trim() : ctx.pluginId,
      message,
      okLabel: typeof params.ok === "string" && params.ok.trim() ? params.ok.trim() : undefined,
    });
    return { ok: true };
  },
  /** Ducky's own model picker: ``{purpose?: "video"|"chat", current?, title?, extra?: [{id, name, group, note?, vision?}], anchor?: {left, top, width, height}}`` → ``{model, name}`` or ``{model: ""}`` when cancelled. With ``anchor`` (a box in the panel) it drops down from there instead of opening a dialog. */
  "ui.pickModel": async (ctx, params) => {
    if (isRemote()) throw new Error("Pick models on the PC that runs Ducky.");
    const picked = await pickModelFromHost({
      purpose: typeof params.purpose === "string" ? params.purpose : "chat",
      current: typeof params.current === "string" ? params.current : "",
      title: typeof params.title === "string" ? params.title : "",
      extra: params.extra,
      hide: params.hide,
      anchor: panelBoxOnPage(ctx.iframe, params.anchor),
      effort: params.effort,
    });
    return picked ?? { model: "", name: "" };
  },
  /** Record from the microphone in the host window (panels have no microphone access). */
  "audio.recordStart": async (ctx) => {
    if (isRemote()) throw new Error("Record on the PC that runs Ducky.");
    const { startRecording } = await import("./hostRecorder");
    return await startRecording(ctx.pluginId);
  },
  "audio.recordStop": async (ctx, params) => {
    const { stopRecording } = await import("./hostRecorder");
    return await stopRecording(ctx.pluginId, typeof params.id === "string" ? params.id : "");
  },
  "audio.recordCancel": async (ctx, params) => {
    const { cancelRecording } = await import("./hostRecorder");
    return cancelRecording(ctx.pluginId, typeof params.id === "string" ? params.id : "");
  },
  "models.list": async () => {
    // The chat models the person can pick, so a plugin can offer the same choice its
    // llm.complete call accepts (ids only; keys and prices stay with the app).
    const api = getApi();
    if (!api?.get_models_catalog) throw new Error("get_models_catalog unavailable");
    const catalog = await api.get_models_catalog(false);
    return {
      default_model: catalog?.agent_model || catalog?.default_model || "",
      models: (catalog?.models || []).map((m) => ({
        id: m.id,
        name: m.name,
        provider: m.provider,
        provider_key: m.provider_key || "",
        is_local: !!m.is_local,
        supports_vision: !!m.supports_vision,
      })),
    };
  },
  "llm.complete": async (ctx, params) => {
    const system = typeof params.system === "string" ? params.system : "";
    const user = typeof params.user === "string" ? params.user : "";
    const model = typeof params.model === "string" ? params.model : "";
    if (!user.trim()) throw new Error("llm.complete requires user");
    return await pluginLlmCompleteAsync(ctx.pluginId, system, user, model);
  },
  "cache.get": async (ctx, params) => {
    const api = getApi();
    if (!api?.plugin_cache_get) throw new Error("plugin_cache_get unavailable");
    const key = typeof params.key === "string" ? params.key : "";
    if (!key) throw new Error("cache.get requires key");
    return await api.plugin_cache_get(ctx.pluginId, key);
  },
  "cache.set": async (ctx, params) => {
    const api = getApi();
    if (!api?.plugin_cache_set) throw new Error("plugin_cache_set unavailable");
    const key = typeof params.key === "string" ? params.key : "";
    if (!key) throw new Error("cache.set requires key");
    const data =
      params.data && typeof params.data === "object" && !Array.isArray(params.data)
        ? (params.data as Record<string, unknown>)
        : {};
    return await api.plugin_cache_set(ctx.pluginId, key, data);
  },
  "cache.clear": async (ctx, params) => {
    const api = getApi();
    if (!api?.plugin_cache_clear) throw new Error("plugin_cache_clear unavailable");
    const key = typeof params.key === "string" ? params.key : "";
    return await api.plugin_cache_clear(ctx.pluginId, key);
  },
  ...Object.fromEntries(HOST_DATA_OPS.map((op) => [op, hostDataHandler(op)])),
  /**
   * The PC's file picker: ``{accept?: "video"|"audio"|"image"|"any", multiple?}`` →
   * ``{files: [{path, name, kind, url}]}``. A big video stays where it is: the panel passes
   * ``path`` to its backend and plays ``url`` (streamed, seekable). Uploading a 7 GB video
   * through ``plugin.call`` in chunks froze the app; nothing is copied this way.
   */
  "files.pick": async (_ctx, params) => {
    if (isRemote()) throw new Error("Pick files on the PC that runs Ducky.");
    const api = getApi();
    if (!api?.pick_workflow_files) throw new Error("file picker unavailable");
    const accept = typeof params.accept === "string" ? params.accept : "any";
    const res = await api.pick_workflow_files(accept, params.multiple === true);
    if (!res?.ok) throw new Error(res?.error || "The file picker could not open.");
    return { files: res.files ?? [] };
  },
  /** Windows folder picker (e.g. where a panel saves its exports): ``{}`` → ``{folder}`` ("" when cancelled). */
  "files.pickFolder": async () => {
    if (isRemote()) throw new Error("Pick folders on the PC that runs Ducky.");
    const api = getApi();
    if (!api?.pick_workflow_folder) throw new Error("folder picker unavailable");
    const res = await api.pick_workflow_folder();
    if (!res?.ok) throw new Error(res?.error || "The folder picker could not open.");
    return { folder: res.folder ?? "" };
  },
  /**
   * Real paths of files the person just dropped from Explorer onto this panel:
   * ``{names?: string[]}`` → ``{files: [{path, name, kind, url}]}``. The panel's own
   * DOM ``drop`` only sees names; the host saw the native drop and holds the paths.
   */
  "files.dropped": async (_ctx, params) => {
    if (isRemote()) return { files: [] };
    const api = getApi();
    if (!api?.consume_dropped_file_paths) return { files: [] };
    const raw = params.names;
    const names = Array.isArray(raw) ? raw.filter((n): n is string => typeof n === "string") : [];
    const res = await api.consume_dropped_file_paths(names);
    return { files: res?.files ?? [] };
  },
  /** Call a panel RPC registered by the plugin via ``api.register_panel_rpc``. */
  "plugin.call": async (ctx, params) => {
    const api = getApi();
    if (!api?.plugin_call) throw new Error("plugin_call unavailable");
    const method = typeof params.method === "string" ? params.method : "";
    if (!method) throw new Error("plugin.call requires method");
    const callParams =
      params.params && typeof params.params === "object" && !Array.isArray(params.params)
        ? (params.params as Record<string, unknown>)
        : {};
    return await api.plugin_call(ctx.pluginId, method, callParams);
  },
  /** Team screens in the `account` plugin: the host's team API, same arguments, result unchanged.
   * Any other plugin is refused, as it has no way to these methods today. */
  "team.call": async (ctx, params) => {
    const method = typeof params.method === "string" ? params.method : "";
    if (ctx.pluginId !== TEAM_PLUGIN_ID || !TEAM_API_METHODS.has(method)) {
      throw new Error(`team.call: ${method || "(none)"} not allowed`);
    }
    const fn = (getApi() as unknown as Record<string, ((...a: unknown[]) => unknown) | undefined>)?.[method];
    if (typeof fn !== "function") throw new Error(`${method} unavailable`);
    return await fn(...(Array.isArray(params.args) ? params.args : []));
  },
  /** Live editing on a team copy (backend/uefn_plugins/live.py): go live in a room (no room:
   * host this PC's own group), leave, and short messages to the teammates live there. */
  "live.join": async (ctx, params) =>
    (await getApi()?.plugin_live_join?.(ctx.pluginId, typeof params.room === "string" ? params.room : "")) ?? {
      ok: false,
      error: "live editing unavailable",
    },
  "live.leave": async (ctx) => (await getApi()?.plugin_live_leave?.(ctx.pluginId)) ?? { ok: true },
  "live.state": async (ctx) => (await getApi()?.plugin_live_status?.(ctx.pluginId)) ?? { supported: false, on: false },
  "live.send": async (ctx, params) => {
    const topic = typeof params.topic === "string" ? params.topic : "";
    if (topic.startsWith("ducky.")) throw new Error("ducky.* topics are the host's");
    const to = typeof params.to === "string" ? params.to : "";
    return (await getApi()?.plugin_live_send?.(ctx.pluginId, topic, params.data ?? null, to, false)) ?? {
      ok: false,
      error: "live editing unavailable",
    };
  },
  // The host's live script in every panel page: fire and forget, so pointers stay quick.
  "live.pointer": (ctx, params) => liveHost(ctx, "ducky.pointer", params),
  "live.select": (ctx, params) => liveHost(ctx, "ducky.select", params),
  "live.view": (ctx, params) => liveHost(ctx, "ducky.view", params),
  "live.nav": (ctx, params) => liveHost(ctx, "ducky.nav", params),
  /** A control pressed or let go of: the group at once, every teammate through presence. */
  "live.hold": (ctx, params) => {
    const anchor = typeof params.anchor === "string" ? params.anchor.slice(0, 400) : "";
    if (!anchor) return { ok: false };
    void getApi()?.plugin_live_hold?.(ctx.pluginId, anchor, params.on !== false,
      typeof params.t === "number" ? params.t : 0, viewId(params.v))?.catch(() => {});
    return { ok: true };
  },
  /** What teammates hold now (the page just loaded); later changes come as `live.holds`. */
  "live.holds": async (ctx) => (await getApi()?.plugin_live_holds?.(ctx.pluginId)) ?? { ok: true, holds: [] },
  /** This PC's own live state in the plugin (a camera, the tool in hand; a JSON object up
   * to 4 KB, null clears it): every groupmate's panels get it as `live.memberState`. Latest
   * wins, so call it as often as it changes (up to 25 a second go out). */
  "live.setMyState": async (ctx, params) => {
    const state = params.state ?? null;
    if (state !== null && (typeof state !== "object" || Array.isArray(state))) throw new Error("state must be an object or null");
    return (await getApi()?.plugin_live_set_my_state?.(ctx.pluginId, state as Record<string, unknown> | null))
      ?? { ok: false, error: "live editing unavailable" };
  },
  /** The group's value of one of the plugin's components (`{key, value}`: a player playing,
   * the picked clip; null drops it), through the group's leader so everyone ends on the same
   * one; it shows here at once. Every page gets `live.shared {key, value, by}`. */
  "live.share": async (ctx, params) => {
    const key = typeof params.key === "string" ? params.key : "";
    return (await getApi()?.plugin_live_share?.(ctx.pluginId, key, params.value ?? null))
      ?? { ok: false, error: "live editing unavailable" };
  },
  /** The group's values now (the page just loaded): `{values: {key: {value, by}}}`. */
  "live.shared": async (ctx) => (await getApi()?.plugin_live_shared?.(ctx.pluginId)) ?? { ok: true, values: {} },
  /** Every groupmate's live state now (the page just loaded): `{states: [{from, state}]}`. */
  "live.memberStates": async (ctx) => (await getApi()?.plugin_live_member_states?.(ctx.pluginId)) ?? { ok: true, states: [] },
  /**
   * Subscribe this pane to host push events (e.g. discord_message).
   * Events are forwarded as ``{ channel, event }`` postMessages (same as browser_pane_state).
   */
  "plugin.subscribe": (ctx, params) => {
    const tabKey = ctx.tabId || `${ctx.pluginId}:${ctx.panelId}`;
    const raw = params.types;
    const types = Array.isArray(raw)
      ? raw.filter((t): t is string => typeof t === "string" && t.trim().length > 0)
      : [];
    pluginPushSubscriptions.set(tabKey, {
      pluginId: ctx.pluginId,
      types: new Set(types),
    });
    return { ok: true, types };
  },
  /**
   * Ducky's own chat docked in this panel, focused on the plugin:
   * ``{key?, title?, brief?, conv_id?, place?: "bottom"|"right"|"float", size?, expanded?, theme?: {"--var": value},
   * offset?, choices?: [{id, title}]}`` (float: a card over the panel, `offset` px up from its bottom, that
   * pops in and out; `choices` fill its header's chat picker; `draft` is put in the chat's typing box for the
   * person to finish and send: never sent by itself)
   * → ``{open, expanded, place, size, conv_id, running}``. `key` picks the conversation (one per key,
   * remembered); `brief` is what the agent is told about the plugin; `conv_id` binds an existing chat.
   * Changes come back as the event ``chat.state``.
   */
  "chat.open": async (ctx, params) => {
    const dock = await openDock(paneKey(ctx), ctx.pluginId, params);
    const draft = typeof params.draft === "string" ? params.draft.trim().slice(0, 8000) : "";
    if (draft) enqueueComposerDraft(dock.convId, draft);
    return dockSnapshot(dock);
  },
  /** Change the open dock: ``{expanded?, place?, size?, theme?, open?, offset?, choices?}``. */
  "chat.set": (ctx, params) => {
    const patch: Partial<DockState> = {};
    if (typeof params.expanded === "boolean") patch.expanded = params.expanded;
    if (params.open === false) {  // a floating card plays its close animation first
      closeDock(paneKey(ctx));
      return dockSnapshot(getDock(paneKey(ctx)));
    }
    if (params.open === true) patch.open = true;
    if (params.place === "bottom" || params.place === "right" || params.place === "float") patch.place = params.place;
    if (typeof params.size === "number") patch.size = params.size;
    if (params.theme !== undefined) patch.theme = sanitizeTheme(params.theme);
    if (params.offset !== undefined) patch.offset = offsetOf(params.offset);
    if (params.choices !== undefined) patch.choices = sanitizeChoices(params.choices);
    if (patch.place === "float") patch.expanded = true;
    const next = setDock(paneKey(ctx), patch);
    if (!next) throw new Error("chat.set: call chat.open first");
    return dockSnapshot(next);
  },
  "chat.close": (ctx) => {
    closeDock(paneKey(ctx));
    return dockSnapshot(getDock(paneKey(ctx)));
  },
  "chat.state": (ctx) => dockSnapshot(getDock(paneKey(ctx))),
};

/** The dock belongs to the pane that asked (instance tabs have their own). */
function paneKey(ctx: BridgeContext): string {
  return ctx.tabId || pluginUiTabId(ctx.pluginId, ctx.panelId);
}

/** Methods that must not hang the plugin iframe forever (UI-thread risk). `browser.logins` has
 * none: its unlock waits for the person to answer Windows Hello. */
const BRIDGE_FAST_TIMEOUT_MS: Record<string, number> = {
  "browser.site_security": 2500,
  "browser.runtime_info": 2500,
  "browser.state": 2500,
  "browser.tabs": 2500,
  "browser.ui_cover": 1000,
};

export async function handleBridgeRequest(
  ctx: BridgeContext,
  req: BridgeRequest,
): Promise<BridgeResponse> {
  const handler = BRIDGE_HANDLERS[req.method];
  if (!handler) {
    return { channel: BRIDGE_CHANNEL, id: req.id, ok: false, error: `unknown method: ${req.method}` };
  }
  try {
    const params =
      req.params && typeof req.params === "object" && !Array.isArray(req.params)
        ? req.params
        : {};
    const timeoutMs = BRIDGE_FAST_TIMEOUT_MS[req.method];
    const work = Promise.resolve(handler(ctx, params));
    const result =
      timeoutMs == null
        ? await work
        : await Promise.race([
            work,
            new Promise<never>((_, reject) => {
              window.setTimeout(
                () => reject(new Error(`bridge handler timeout: ${req.method}`)),
                timeoutMs,
              );
            }),
          ]);
    return { channel: BRIDGE_CHANNEL, id: req.id, ok: true, result };
  } catch (err) {
    return {
      channel: BRIDGE_CHANNEL,
      id: req.id,
      ok: false,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

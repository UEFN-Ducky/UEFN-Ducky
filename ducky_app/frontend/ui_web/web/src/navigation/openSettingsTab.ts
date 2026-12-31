import type { SettingsTab } from "../views/SettingsView";
import { emitAppHook } from "../sfx/appHooks";

const LAST_TAB_KEY = "uefn-panel-settings-active-tab";
const LAST_SECTION_KEY = "uefn-panel-settings-sections";

/** Last Settings sidebar tab — survives unmount when switching editor tabs. */
export function readLastSettingsTab(): SettingsTab | null {
  try {
    const raw = (localStorage.getItem(LAST_TAB_KEY) || "").trim();
    if (!raw) return null;
    const tab = normalizeSettingsTab(raw);
    // Migrated from former LLMs → Plans header nesting.
    if (tab === "LLMs" && readLastSettingsSections().llms === "plans") {
      rememberSettingsSections({ llms: "llms" });
      return "Plans";
    }
    return tab;
  } catch {
    return null;
  }
}

export function rememberSettingsTab(tab: SettingsTab): void {
  try {
    localStorage.setItem(LAST_TAB_KEY, normalizeSettingsTab(tab));
  } catch {
    /* ignore quota / private mode */
  }
}

type SettingsSections = {
  /** LLMs header section: llms | skills | mcps | memory */
  llms?: string;
  /** @deprecated migrated into `llms` */
  skillsMcp?: string;
  /** General header section: general | app_data | log_errors */
  general?: string;
  /** Log | Errors leaf under General → Log & Errors */
  logErrors?: string;
  /** Templates | Project Plans under Settings → Plans */
  plans?: string;
  /** Entries | Context leaf under LLMs → Memory */
  memory?: string;
  audio?: string;
  /** Discord header section: bots | commands */
  discord?: string;
};

/** Sidebar tabs removed when nested under another Settings tab. */
export function normalizeSettingsTab(tab: SettingsTab): SettingsTab {
  if (tab === "Skills & MCP" || tab === "Memory") return "LLMs";
  if (tab === "Log & Errors") return "General";
  return tab;
}

export function readLastSettingsSections(): SettingsSections {
  try {
    const raw = localStorage.getItem(LAST_SECTION_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as SettingsSections;
    return parsed && typeof parsed === "object" ? parsed : {};
  } catch {
    return {};
  }
}

export function rememberSettingsSections(patch: SettingsSections): void {
  try {
    const next = { ...readLastSettingsSections(), ...patch };
    localStorage.setItem(LAST_SECTION_KEY, JSON.stringify(next));
  } catch {
    /* ignore */
  }
}

/** Settings' own tabs by every name people and agents use for them. */
const CORE_TAB_NAMES: Record<string, SettingsTab> = {
  store: "Store",
  plugins: "Store",
  installed: "Store",
  general: "General",
  duckies: "Duckies",
  plans: "Plans",
  llms: "LLMs",
  models: "LLMs",
  appearance: "Appearance",
  audio: "Audio",
  voice: "Audio",
  videos: "Videos",
  feedback: "Support",
  support: "Support",
};

/**
 * The Settings tab `name` means: a plugin's tab by its id, label or plugin id, else one of
 * Settings' own, in any letter case. Null when no tab is called that. A name that only differed
 * in its case ("discord" for "Discord") used to open the Store instead.
 */
export function resolveSettingsTab(
  name: string,
  pluginTabs: Array<{ id: string; label?: string; plugin_id?: string }>,
): SettingsTab | null {
  const want = name.trim().toLowerCase();
  if (!want) return null;
  const exact = pluginTabs.find((t) => t.id === name.trim());
  if (exact) return exact.id;
  if (CORE_TAB_NAMES[want]) return CORE_TAB_NAMES[want];
  for (const key of ["id", "label", "plugin_id"] as const) {
    const tab = pluginTabs.find((t) => (t[key] || "").trim().toLowerCase() === want);
    if (tab) return tab.id;
  }
  return null;
}

let pendingSection: { tab: string; section: string; at: number } | null = null;
/** Settings loads its code the first time it opens; an older request is not this opening's. */
const SECTION_WAIT_MS = 15_000;

// Everyone asks for a section with this event. While Settings was closed nobody heard it, so
// Settings came up on the section used last: keep it until SettingsView takes it.
if (typeof window !== "undefined") {
  window.addEventListener("ducky:settings-section", (event) => {
    const detail = (event as CustomEvent<{ tab?: string; section?: string }>).detail;
    if (detail?.section) pendingSection = { tab: detail.tab || "", section: detail.section, at: Date.now() };
  });
}

/** The section asked for while SettingsView was not there to hear it, once. */
export function takePendingSettingsSection(): { tab: string; section: string } | null {
  const found = pendingSection;
  pendingSection = null;
  return found && Date.now() - found.at < SECTION_WAIT_MS ? { tab: found.tab, section: found.section } : null;
}

let pendingTab: SettingsTab | null = null;
let pendingDuckyProfileId: string | null = null;
let pendingNewDucky = false;
let duckyDeepLinkEpoch = 0;
/** ChatView: VS Code–style singleton Settings editor tab. Settings is only ever this tab. */
let openSettingsEditorTab: (() => void) | null = null;
/** Settings asked for before ChatView mounted (startup Store/Account jumps, deep links). */
let pendingEditorOpen = false;
const tabConsumers = new Set<(tab: SettingsTab) => void>();
const duckyDeepLinkConsumers = new Set<(epoch: number) => void>();
let lastRequestAt = 0;
let lastRequestKey = "";

function flushPendingTab(): void {
  const tab = pendingTab;
  if (!tab || tabConsumers.size === 0) return;
  pendingTab = null;
  for (const consumer of tabConsumers) consumer(tab);
}

function flushDuckyDeepLink(): void {
  if (duckyDeepLinkConsumers.size === 0) return;
  for (const consumer of duckyDeepLinkConsumers) consumer(duckyDeepLinkEpoch);
}

/** ChatView: open/focus the Settings editor tab, with or without a project. */
export function registerOpenSettingsEditorTab(fn: () => void): () => void {
  openSettingsEditorTab = fn;
  if (pendingEditorOpen) {
    pendingEditorOpen = false;
    fn();
  }
  return () => {
    if (openSettingsEditorTab === fn) openSettingsEditorTab = null;
  };
}

/** SettingsView: apply a pending tab once mounted (or immediately if already open). */
export function registerSettingsTabConsumer(fn: (tab: SettingsTab) => void): () => void {
  tabConsumers.add(fn);
  flushPendingTab();
  return () => tabConsumers.delete(fn);
}

/** DuckiesTab: react when a create-flow deep-link targets a profile. */
export function registerDuckyProfileDeepLink(fn: (epoch: number) => void): () => void {
  duckyDeepLinkConsumers.add(fn);
  if (pendingDuckyProfileId) fn(duckyDeepLinkEpoch);
  return () => duckyDeepLinkConsumers.delete(fn);
}

/** Same key as deepLinks.STORE_INSTALL_KEY — inlined to avoid an import cycle. */
const STORE_HANDSHAKE_KEY = "uefn-store-install";

function hasPendingStoreHandshake(): boolean {
  try {
    return Boolean(sessionStorage.getItem(STORE_HANDSHAKE_KEY)?.trim());
  } catch {
    return false;
  }
}

export function requestOpenSettings(
  tab?: SettingsTab,
  opts?: { duckyProfileId?: string; newDucky?: boolean; storeSlug?: string },
): void {
  // uefn-ducky://store|<plugin>/<slug> wins over Account/plugin-tab steals.
  let nextTab = tab ? normalizeSettingsTab(tab) : undefined;
  if (nextTab && nextTab !== "Store" && (opts?.storeSlug || hasPendingStoreHandshake())) {
    nextTab = "Store";
  }
  const now = Date.now();
  const key = [
    nextTab || "",
    opts?.storeSlug || "",
    opts?.duckyProfileId || "",
    opts?.newDucky ? "1" : "",
  ].join(":");
  // Drop only identical repeats. A Store slug or tab change within 500ms must land.
  if (key === lastRequestKey && now - lastRequestAt < 500) return;
  lastRequestAt = now;
  lastRequestKey = key;

  if (nextTab) {
    pendingTab = nextTab;
    // Legacy sidebar tabs → nested header section (UiRpcBridge may also fire a finer section).
    if (tab === "Skills & MCP") {
      const section = readLastSettingsSections().llms === "mcps" || readLastSettingsSections().skillsMcp === "mcps"
        ? "mcps"
        : "skills";
      queueMicrotask(() =>
        window.dispatchEvent(
          new CustomEvent("ducky:settings-section", { detail: { tab: "LLMs", section } }),
        ),
      );
    } else if (tab === "Log & Errors") {
      const section = readLastSettingsSections().logErrors === "errors" ? "errors" : "log";
      queueMicrotask(() =>
        window.dispatchEvent(
          new CustomEvent("ducky:settings-section", { detail: { tab: "General", section } }),
        ),
      );
    } else if (tab === "Memory") {
      const section = readLastSettingsSections().memory === "context" ? "context" : "entries";
      queueMicrotask(() =>
        window.dispatchEvent(
          new CustomEvent("ducky:settings-section", { detail: { tab: "LLMs", section } }),
        ),
      );
    }
  }
  if (opts?.duckyProfileId) {
    pendingDuckyProfileId = opts.duckyProfileId;
    duckyDeepLinkEpoch += 1;
  }
  if (opts?.newDucky) {
    pendingNewDucky = true;
    duckyDeepLinkEpoch += 1;
  }
  // Always the editor tab. A whole-window Settings page used to open when ChatView had not
  // mounted yet (startup Store/Account jumps, deep links) and then kept every later open.
  if (openSettingsEditorTab) {
    openSettingsEditorTab();
  } else {
    pendingEditorOpen = true;
  }
  flushPendingTab();
  if (opts?.duckyProfileId || opts?.newDucky) flushDuckyDeepLink();
  emitAppHook("settings.opened", nextTab ? { tab: nextTab } : undefined);
}

let pendingLlmsProviderId: string | null = null;
/** Stays set until the destination provider slide is recorded (not consumed on the list). */
let llmsShortcutJumpId: string | null = null;

export const HIGHLIGHT_DEFAULT_MODEL_EVENT = "ducky:highlight-default-model";

let pendingHighlightDefaultModel = false;

/** True once when Settings → LLMs opens from the chat "set a Default Model" button. */
export function consumeDefaultModelHighlight(): boolean {
  const pending = pendingHighlightDefaultModel;
  pendingHighlightDefaultModel = false;
  return pending;
}

/** Settings → LLMs, list view, with the Default Model card pulsed. */
export function openDefaultModelSettings(): void {
  pendingHighlightDefaultModel = true;
  requestOpenSettings("LLMs");
  queueMicrotask(() => {
    window.dispatchEvent(
      new CustomEvent("ducky:settings-section", { detail: { tab: "LLMs", section: "llms" } }),
    );
    window.dispatchEvent(new CustomEvent("ducky:llms-select-provider", { detail: { id: null } }));
    window.dispatchEvent(new CustomEvent(HIGHLIGHT_DEFAULT_MODEL_EVENT));
  });
}

/** Settings → LLMs → that provider slide. Opens Settings if needed; navigates if already open. */
export function openLlmsProviderSettings(providerId?: string): void {
  const id = (providerId || "").trim().toLowerCase();
  pendingLlmsProviderId = id || null;
  llmsShortcutJumpId = id;
  requestOpenSettings("LLMs");
  queueMicrotask(() => {
    window.dispatchEvent(
      new CustomEvent("ducky:settings-section", { detail: { tab: "LLMs", section: "llms" } }),
    );
    window.dispatchEvent(new CustomEvent("ducky:llms-select-provider", { detail: { id: id || null } }));
  });
}

/** AgentTab: apply a picker/login deep-link once Settings mounts. */
export function takePendingLlmsProvider(): string | null {
  const id = pendingLlmsProviderId;
  pendingLlmsProviderId = null;
  return id;
}

export function peekLlmsShortcutJump(): string | null {
  return llmsShortcutJumpId;
}

export function clearLlmsShortcutJump(): void {
  llmsShortcutJumpId = null;
}

export type LlmsJumpLoc = {
  drill?: { type?: string; providerId?: string | null } | null;
};

/** Skip the LLMs-list record while a picker/login jump is in flight. */
export function llmsJumpRecordAction(
  jumpId: string | null,
  loc: LlmsJumpLoc,
  currentIsLlmsSettings: boolean,
): "skip" | "replace" | "record" {
  if (jumpId == null) return "record";
  const dest = !jumpId
    ? !loc.drill
    : loc.drill?.type === "llms" && (loc.drill.providerId || "").toLowerCase() === jumpId;
  if (!dest) return "skip";
  return currentIsLlmsSettings ? "replace" : "record";
}

/** DuckiesTab: consume a deep-link profile id once (clears after read). */
export function takePendingDuckyProfileId(): string | null {
  const id = pendingDuckyProfileId;
  pendingDuckyProfileId = null;
  return id;
}

/** DuckiesTab: open New Ducky modal once (clears after read). */
export function takePendingNewDucky(): boolean {
  const open = pendingNewDucky;
  pendingNewDucky = false;
  return open;
}

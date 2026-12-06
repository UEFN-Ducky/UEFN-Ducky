import { getApi } from "../hooks/usePanelApi";
import { pluginPrefsKey } from "../hooks/pluginPrefsStorage";

export const HEADER_VISIBILITY_KEY = "uefn-header-visibility";
export const HEADER_VISIBILITY_EVENT = "uefn-header-visibility";

export type HeaderButtonGroup = "builtin" | "plugin";
export type HeaderButtonSection = "navigation" | "toolbar" | "plugin";

export type HeaderCatalogEntry = {
  id: string;
  label: string;
  group: HeaderButtonGroup;
  section?: HeaderButtonSection;
  description?: string;
};

// The sidebar rows only hide the header button; Appearance → Sidebar has the switch
// that turns a sidebar itself off, so the two must not read the same.
export const BUILTIN_HEADER_BUTTONS: HeaderCatalogEntry[] = [
  { id: "nav", label: "Back and forward", group: "builtin", section: "navigation" },
  {
    id: "leftSidebar",
    label: "Left sidebar button",
    group: "builtin",
    section: "navigation",
    description: "Only the header button. To turn the left sidebar itself off, use Sidebar below.",
  },
  {
    id: "rightSidebar",
    label: "Right sidebar button",
    group: "builtin",
    section: "navigation",
    description: "Only the header button. To turn the right sidebar itself off, use Sidebar below.",
  },
  { id: "search", label: "Search", group: "builtin", section: "navigation" },
  { id: "problems", label: "Problems", group: "builtin", section: "toolbar" },
  { id: "terminal", label: "Terminals", group: "builtin", section: "toolbar" },
  { id: "sandbox", label: "Sandbox apps", group: "builtin", section: "toolbar" },
  { id: "workflows", label: "Workflows", group: "builtin", section: "toolbar" },
  { id: "ledger", label: "Ledger", group: "builtin", section: "toolbar" },
  { id: "activity", label: "Background activity", group: "builtin", section: "toolbar" },
];

export type HeaderVisibilitySnapshot = {
  hidden: string[];
  /** Default-hidden ids already applied once: turned back on, they stay on. */
  applied?: string[];
};

/** Hidden until turned on (the composer's right-click menu): Context, Changes (the ledger) and Snip. */
export const DEFAULT_HIDDEN = ["composer:context", "composer:changes", "composer:snip"];

export function pluginHeaderButtonId(pluginId: string, buttonId: string): string {
  return `plugin:${(pluginId || buttonId).trim().toLowerCase()}:${buttonId}`;
}

export function pluginHeaderMenuId(pluginId: string, menuId: string): string {
  return `plugin-menu:${(pluginId || menuId).trim().toLowerCase()}:${menuId}`;
}

/** Show me / tour target id of a plugin's header button: `header.button.<plugin>.<button>`
 *  (a plugin's own walkthrough may write just `header.button.<button>`). */
export function pluginHeaderTargetId(pluginId: string, buttonId: string): string {
  return `header.button.${(pluginId || buttonId).trim().toLowerCase()}.${buttonId}`;
}

export function discordHeaderButtonId(): string {
  return pluginHeaderButtonId("discord", "discord");
}

function uniqueIds(raw: unknown): string[] {
  if (!Array.isArray(raw)) return [];
  const out: string[] = [];
  for (const item of raw) {
    const id = String(item || "").trim();
    if (id && !out.includes(id)) out.push(id);
  }
  return out;
}

function readDiscordShowInHeader(): boolean {
  try {
    const raw = localStorage.getItem(pluginPrefsKey());
    const all = raw ? (JSON.parse(raw) as Record<string, Record<string, unknown>>) : {};
    const discord = all.discord && typeof all.discord === "object" ? all.discord : {};
    return discord.showInHeader === true;
  } catch {
    return false;
  }
}

function defaultSnapshot(): HeaderVisibilitySnapshot {
  return {
    hidden: [...(readDiscordShowInHeader() ? [] : [discordHeaderButtonId()]), ...DEFAULT_HIDDEN],
    applied: [...DEFAULT_HIDDEN],
  };
}

/** A saved snapshot gets each default it hasn't had yet, once (so a later default reaches existing installs). */
function withDefaults(snapshot: HeaderVisibilitySnapshot): HeaderVisibilitySnapshot {
  const applied = snapshot.applied ?? [];
  const fresh = DEFAULT_HIDDEN.filter((id) => !applied.includes(id));
  if (!fresh.length) return snapshot;
  return {
    hidden: [...snapshot.hidden, ...fresh.filter((id) => !snapshot.hidden.includes(id))],
    applied: [...applied, ...fresh],
  };
}

export function normalizeHeaderVisibility(raw: unknown): HeaderVisibilitySnapshot {
  if (!raw || typeof raw !== "object") return defaultSnapshot();
  const data = raw as { hidden?: unknown; applied?: unknown };
  if (!("hidden" in data)) return defaultSnapshot();
  return withDefaults({ hidden: uniqueIds(data.hidden), applied: uniqueIds(data.applied) });
}

export function persistHeaderVisibility(snapshot: HeaderVisibilitySnapshot): void {
  writeHeaderVisibility(snapshot);
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent(HEADER_VISIBILITY_EVENT));
  }
  try {
    void getApi()?.save_header_visibility?.({ hidden: snapshot.hidden, applied: snapshot.applied ?? [] });
  } catch {
    /* bridge not ready */
  }
}

export function syncLocalHeaderVisibility(snapshot: HeaderVisibilitySnapshot): void {
  writeHeaderVisibility(snapshot);
  if (typeof window !== "undefined") {
    window.dispatchEvent(new CustomEvent(HEADER_VISIBILITY_EVENT));
  }
}

function writeHeaderVisibility(snapshot: HeaderVisibilitySnapshot): void {
  try {
    localStorage.setItem(HEADER_VISIBILITY_KEY, JSON.stringify(snapshot));
  } catch {
    /* ignore quota */
  }
}

export function readHeaderVisibility(): HeaderVisibilitySnapshot {
  try {
    const raw = localStorage.getItem(HEADER_VISIBILITY_KEY);
    if (raw) return normalizeHeaderVisibility(JSON.parse(raw));
  } catch {
    /* ignore */
  }
  const snapshot = defaultSnapshot();
  writeHeaderVisibility(snapshot);
  return snapshot;
}

export function isHeaderButtonVisible(snapshot: HeaderVisibilitySnapshot, id: string): boolean {
  return !snapshot.hidden.includes(id);
}

export function withHeaderButtonVisible(
  snapshot: HeaderVisibilitySnapshot,
  id: string,
  visible: boolean,
): HeaderVisibilitySnapshot {
  const hidden = snapshot.hidden.filter((item) => item !== id);
  if (!visible) hidden.push(id);
  return { ...snapshot, hidden };
}

export function headerButtonCatalog(
  pluginButtons: Array<{ id: string; title?: string; plugin_id?: string }>,
  pluginMenus: Array<{ id: string; title?: string; plugin_id?: string }> = [],
): HeaderCatalogEntry[] {
  const plugins: HeaderCatalogEntry[] = pluginButtons.map((btn) => ({
    id: pluginHeaderButtonId(btn.plugin_id || btn.id, btn.id),
    label: (btn.title || btn.id).trim() || btn.id,
    group: "plugin",
    section: "plugin",
  }));
  const menus: HeaderCatalogEntry[] = pluginMenus.map((menu) => ({
    id: pluginHeaderMenuId(menu.plugin_id || menu.id, menu.id),
    label: (menu.title || menu.id).trim() || menu.id,
    group: "plugin",
    section: "plugin",
  }));
  return [...BUILTIN_HEADER_BUTTONS, ...plugins, ...menus];
}

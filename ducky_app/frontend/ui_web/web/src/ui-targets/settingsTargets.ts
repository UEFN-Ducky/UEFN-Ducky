/**
 * Take someone to one setting: which page a target is on, whether that page is open yet, and
 * the setting's own row there (`settingsCatalog.ts` knows them all).
 */
import { readPluginContributions } from "../hooks/usePluginContributions";
import type { RouteResult } from "../navigation/openPanelRoute";
import { publishSettingsDrillApply } from "../navigation/settingsHistory";
import { registerTargetResolver, seenPart } from "./resolve";
import { pluginSettings, searchSettings, settingById, settingNamed, SETTING_PREFIX, SETTINGS_CATALOG, type SettingEntry } from "./settingsCatalog";

/** The part of Settings a setting is in: not its side list, whose names are the pages'. */
export const SETTINGS_PAGE = ".settings-view-main";

function plugins(): SettingEntry[] {
  const { settings_sections, settings_tabs } = readPluginContributions();
  return pluginSettings(settings_sections, settings_tabs);
}

export const findSetting = (id: string) => settingById(id, plugins());
export const findSettingNamed = (name: string, route = "") => settingNamed(name, route, plugins());
export const findSettings = (query: string, limit?: number) => searchSettings(query, plugins(), limit);

/** Settings on one page (`settings.audio`), in the page's order. */
export const settingsOn = (route: string) => [...SETTINGS_CATALOG, ...plugins()].filter((e) => e.route === route);

// --------------------------------------------------------------------------- the page

/** The page each family of target ids is on. The first that fits counts. */
const PAGE_OF: Array<[prefix: string, route: string]> = [
  ["settings.general.app_data", "settings.app_data"],
  ["settings.general.ai_ignore", "settings.permissions"],
  ["settings.general.", "settings.general"],
  ["settings.log.", "settings.log_errors"],
  ["settings.audio.", "settings.audio"],
  ["settings.llms.", "settings.llms"],
  ["settings.mcp.", "settings.mcp"],
  ["settings.skills.", "settings.skills"],
  ["settings.memory.", "settings.memory"],
  ["settings.duckies.", "settings.duckies"],
  ["settings.plans.", "settings.plans"],
  ["settings.languages.", "settings.languages"],
  ["settings.store.", "settings.store"],
  ["workflows.", "workflows"],
];

/** Where a target id can be found: its page, whatever page was asked for with it. */
export function pageOfTarget(id: string): { route: string; item_id?: string } | null {
  const setting = id.startsWith(SETTING_PREFIX) ? findSetting(id) : null;
  if (setting) return { route: setting.route, ...(setting.item_id ? { item_id: setting.item_id } : {}) };
  if (id.startsWith("settings.tab.")) return { route: "settings.tab", item_id: id.slice("settings.tab.".length).replace(/-/g, " ") };
  const found = PAGE_OF.find(([prefix]) => id.startsWith(prefix));
  return found ? { route: found[1] } : null;
}

/** SettingsView says which page it shows (`data-settings-tab`, `data-settings-section`). */
function pageOpen(opened: RouteResult): boolean {
  const tab = (opened.tab || "").trim().toLowerCase();
  const section = opened.section || "";
  return Array.from(document.querySelectorAll<HTMLElement>(".settings-view[data-settings-tab]")).some((view) => {
    if (view.closest("[inert]")) return false;
    const now = view.dataset.settingsSection || "";
    const right = !section || now === section || (section === "memory" && (now === "entries" || now === "context")) || (section === "log_errors" && (now === "log" || now === "errors"));
    return right && (!tab || (view.dataset.settingsTab || "").split("|").includes(tab));
  });
}

export const settingsShown = () => !!document.querySelector(".settings-view[data-settings-tab]");

/** Wait until Settings shows the page `opened` asked for: its controls are the page before's until then. */
export async function waitForSettingsPage(opened: RouteResult, timeoutMs: number): Promise<boolean> {
  const end = Date.now() + timeoutMs;
  while (!pageOpen(opened)) {
    if (Date.now() >= end) return false;
    await new Promise((r) => globalThis.setTimeout(r, 50));
  }
  return true;
}

/** Leave the one provider, ducky or plan open on a page for the page's list. */
export function backToSettingsList(opened: RouteResult): void {
  const tab = opened.tab || "";
  if (tab === "LLMs" && (opened.section || "llms") === "llms") {
    window.dispatchEvent(new CustomEvent("ducky:llms-select-provider", { detail: { id: null } }));
  } else if (tab === "Duckies" || tab === "Plans" || tab === "LLMs") {
    publishSettingsDrillApply({ kind: "settings", tab, sectionTab: opened.section, name: tab });
  }
}

/** App Data keeps some of its rows under tabs of its own: switch to the setting's. */
export function openInnerTab(setting: SettingEntry): boolean {
  if (!setting.inner) return false;
  const tabs = Array.from(document.querySelectorAll<HTMLElement>('[aria-label="App Data sections"] button'));
  const tab = tabs.find((el) => (el.textContent || "").trim() === setting.inner);
  if (!tab || tab.classList.contains("is-active") || tab.getAttribute("aria-selected") === "true") return false;
  tab.click();
  return true;
}

// --------------------------------------------------------------------------- the row

/** What is ringed: the whole row a control belongs to, so its name is inside the ring. */
const ROW = [
  ".general-tab-toggle-row", ".appearance-adv-item", ".appearance-card", ".appearance-sounds-row", ".appearance-layout-control",
  ".appearance-status-card", ".llms-defaults-row", ".voice-settings-row", ".memory-tab-field",
].join(", ");

const words = (el: Element) => (el.textContent || "").replace(/\s+/g, " ").trim().toLowerCase();

function foldOf(page: ParentNode, title: string, nth = 0): HTMLDetailsElement | null {
  const folds = Array.from(page.querySelectorAll<HTMLElement>("details > summary .appearance-tab-details-title"))
    .filter((el) => words(el) === title.toLowerCase())
    .map((el) => el.closest("details"))
    .filter((el): el is HTMLDetailsElement => !!el);
  return folds[nth] ?? null;
}

/** The control called exactly this: a label, button or heading before the same words elsewhere. */
function byWords(scope: ParentNode, text: string): HTMLElement | null {
  const want = text.toLowerCase();
  const hits = Array.from(scope.querySelectorAll<HTMLElement>("*")).filter(
    (el) => !el.closest(".settings-view-header-tabs, .showme-overlay") && words(el) === want && !Array.from(el.children).some((child) => words(child) === want),
  );
  return hits.find((el) => el.closest("label, button, h2, h3, h4, summary")) ?? hits[0] ?? scope.querySelector<HTMLElement>(`[aria-label="${text.replace(/["\\]/g, "\\$&")}"]`);
}

/** The setting's row on the open page; null when that page is not open or it isn't there now. */
export function settingElement(setting: SettingEntry): HTMLElement | null {
  for (const page of Array.from(document.querySelectorAll<HTMLElement>(SETTINGS_PAGE)).reverse()) {
    if (page.closest("[inert]")) continue;
    const fold = setting.fold ? foldOf(page, setting.fold.title, setting.fold.nth) : null;
    if (setting.fold && !fold) continue;
    if (!setting.css && !setting.text) {
      const title = fold?.querySelector<HTMLElement>(":scope > summary");
      if (title) return title;
      continue;
    }
    const scope: ParentNode = fold ?? page;
    const el = setting.css ? scope.querySelector<HTMLElement>(setting.css) : byWords(scope, setting.text!);
    if (el) return el.closest<HTMLElement>(ROW) ?? seenPart(el);
  }
  return null;
}

registerTargetResolver(SETTING_PREFIX, {
  find: (id) => {
    const setting = findSetting(id);
    return setting ? settingElement(setting) : null;
  },
});

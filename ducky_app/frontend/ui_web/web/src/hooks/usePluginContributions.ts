import { useSyncExternalStore } from "react";
import { onApiReady } from "./onApiReady";
import { getApi } from "./usePanelApi";
import { installPanelPushBus, subscribePanelPush } from "./usePanelPushBus";
import { setGatewayBilling } from "../utils/billing";

export type PluginSettingsTab = {
  id: string;
  label?: string;
  icon?: string;
  ui?: string;
  plugin_id?: string;
};

export type PluginDockPanel = {
  id: string;
  title?: string;
  /** The panel's own icon, else its plugin's (data URL or emoji). */
  icon?: string;
  defaultSide?: string;
  ui?: string;
  css?: string;
  plugin_id?: string;
};

export type PluginEditorKind = {
  kind: string;
  title?: string;
  /** Phase-2 panel reference, e.g. ``panel:asset``. */
  ui?: string;
  plugin_id?: string;
  /** Optional exact extensions (``.uasset``, ``.fbx``). When set, match these over ``kind``. */
  suffixes?: string[];
};

export type PluginHeaderButton = {
  id: string;
  title?: string;
  icon?: string;
  /** Builtin action id, e.g. `builtin:open-discord` (wired in pluginHeaderActions.ts). */
  action: string;
  order?: number;
  plugin_id?: string;
};

/** `contributes.header.menus[]`: a title-bar button whose dropdown is the plugin's own page. */
export type PluginHeaderMenu = {
  id: string;
  title?: string;
  icon?: string;
  /** `panel:<ui.panels id>` of the same plugin. */
  ui: string;
  width?: number;
  order?: number;
  plugin_id?: string;
};

export type PluginUiPanel = {
  id: string;
  title?: string;
  icon?: string;
  entry: string;
  plugin_id?: string;
  version?: number;
  /** The install these files came from; a new one reloads an open page. */
  build?: string;
};

export type PluginSettingsProperty = {
  id: string;
  /** "boolean" (default) | "secret" | "string" | "select" | "action" | "model" (the chat's model picker; saves "backend:model", "" = the plugin's own default). */
  type?: string;
  default?: boolean | string | number;
  label?: string;
  description?: string;
  placeholder?: string;
  /** Choices for a "select" property. */
  options?: Array<{ value: string; label?: string }>;
  /** "select": a coding agent's id; its live models (exact ids) are listed before `options`. */
  options_agent?: string;
  /** Show a Test button for secret fields (plugin registers api.register_secret_test). */
  testable?: boolean;
  /** "action": panel RPC the button calls (plugin api.register_panel_rpc). Returns { ok, connected, detail }. */
  rpc?: string;
  /** "action": panel RPC read on mount for the status line. */
  status_rpc?: string;
  /** "action": button label once the status says connected. */
  connected_label?: string;
  /** "model": gateway ids left out of the picker (e.g. the plugin's own router gateway). */
  hide_providers?: string[];
  /** "model": also list logins (Claude Code, Codex…) with the Faster / Smarter slider; the effort is saved as `<id>_effort`. */
  logins?: boolean;
  /** "action": panel RPC the button calls once connected. */
  connected_rpc?: string;
};

export type PluginSettingsSection = {
  id: string;
  tab: string;
  title?: string;
  description?: string;
  order?: number;
  /** Render as a closed accordion (optional / advanced settings). */
  collapsed?: boolean;
  properties: PluginSettingsProperty[];
  plugin_id?: string;
};

export type PluginShellBoot = {
  plugin_id: string;
  entry: string;
  /** Plugin version; a new one reloads the script. */
  version?: string;
};

export type PluginAppearanceProfile = {
  id: string;
  name: string;
  plugin_id: string;
  foundation?: Record<string, string>;
  overrides?: Record<string, string>;
  status_overrides?: Record<string, Partial<Record<"bg" | "border" | "text" | "dim", string>>>;
};

export type PluginAppearanceCss = {
  plugin_id: string;
  entry: string;
};

export type PluginAppearanceEffect = {
  id: string;
  label: string;
  plugin_id: string;
  entry: string;
};

export type PluginAppearanceSkin = {
  id: string;
  label: string;
  plugin_id: string;
  entry: string;
  css?: string;
};

export type PluginSound = {
  id: string;
  label?: string;
  file: string;
  plugin_id: string;
};

export type PluginHook = {
  id: string;
  label?: string;
  plugin_id: string;
};

/** Verse New-file scaffold from `contributes.verse.templates`. */
export type PluginVerseTemplate = {
  id: string;
  name: string;
  icon: string;
  description?: string;
  content: string;
  order?: number;
  file?: string;
  folder?: string;
  files?: Array<{ path: string; content: string }>;
  connects?: string[];
  plugin_id: string;
};

export type PluginTtsVoice = {
  id: string;
  label?: string;
  plugin_id: string;
};

/** LLM gateway row contributed into Settings → LLMs → Providers. */
export type PluginLlmProvider = {
  id: string;
  label: string;
  kind: "secret" | "url";
  secret_key: string;
  default_url?: string;
  order?: number;
  plugin_id: string;
  shows_thinking_effort?: boolean;
  key_optional?: boolean;
  /** Where to get an API key (https only); the API keys table links it. */
  key_url?: string;
  /** Setup's Connect AI shows the API key before the plan sign-in (the plugin says the key is the way that works). */
  key_first?: boolean;
  icon_data_url?: string;
  /** False keeps the row on Settings → LLMs and out of the chat model picker. */
  chat?: boolean;
  /** How the gateway's turns are paid, from its plugin (e.g. "account"). */
  billing?: string;
  /** Its plugin's ui.panels id, embedded on the gateway's Settings → LLMs page. */
  settings_panel?: string;
};

/** A gateway's panel already shows on its Settings → LLMs page: its plugin's settings tab for the
 *  same panel is left out, so the settings live in one place (older apps still get the tab). */
export function withoutEmbeddedTabs(tabs: PluginSettingsTab[], providers: unknown): PluginSettingsTab[] {
  const embedded = new Set(
    (Array.isArray(providers) ? providers : [])
      .filter((p) => p && typeof p.settings_panel === "string" && p.settings_panel)
      .map((p) => `${String(p.plugin_id || "").toLowerCase()}/panel:${String(p.settings_panel).toLowerCase()}`),
  );
  if (!embedded.size) return tabs;
  return tabs.filter(
    (t) => !embedded.has(`${String(t.plugin_id || "").toLowerCase()}/${String(t.ui || "").toLowerCase()}`),
  );
}

export type PluginContributions = {
  settings_tabs: PluginSettingsTab[];
  settings_sections: PluginSettingsSection[];
  dock_panels: PluginDockPanel[];
  editor_kinds: PluginEditorKind[];
  header_buttons: PluginHeaderButton[];
  header_menus: PluginHeaderMenu[];
  ui_panels: PluginUiPanel[];
  /** Rows from contributes.chat.references and api.chat_reference(). */
  chat_references: Array<{
    trigger: "@" | "/" | string;
    id: string;
    label: string;
    group?: string;
    description?: string;
    href: string;
    plugin_id?: string;
  }>;
  shell_boots: PluginShellBoot[];
  appearance_profiles: PluginAppearanceProfile[];
  appearance_css: PluginAppearanceCss[];
  appearance_effects: PluginAppearanceEffect[];
  appearance_skins: PluginAppearanceSkin[];
  sounds: PluginSound[];
  hooks: PluginHook[];
  verse_templates: PluginVerseTemplate[];
  tts_voices: PluginTtsVoice[];
  /** Enabled plugin ids that expose dynamic (runtime-fetched) TTS voices. */
  tts_voice_plugins: string[];
  /** Enabled gateway providers (OpenAI, Ollama, …) shown under LLMs → Providers. */
  llm_providers: PluginLlmProvider[];
  /** Enabled gateway coding agents (e.g. Codex via OpenAI plugin). */
  llm_coding_agents: Array<{
    id: string;
    label: string;
    order?: number;
    plugin_id: string;
    shows_thinking_effort?: boolean;
  }>;
  /** IDE MCP/skills Apply targets owned by enabled gateway plugins. */
  ide_hookups: Array<{ kind: string; label?: string; plugin_id: string }>;
  /** Product walkthroughs from `contributes.walkthrough`. */
  walkthroughs: Array<{
    id: string;
    title?: string;
    auto_start?: string;
    settings_tab?: string;
    provider_id?: string;
    steps: Array<{
      target: string;
      title: string;
      body: string;
      advance?: string;
      mode?: string;
    }>;
    plugin_id?: string;
  }>;
  enabled_ids: string[];
  /** True after the first contributions fetch finishes (success or empty). */
  ready: boolean;
};

const EMPTY: PluginContributions = {
  settings_tabs: [],
  settings_sections: [],
  dock_panels: [],
  editor_kinds: [],
  header_buttons: [],
  header_menus: [],
  ui_panels: [],
  chat_references: [],
  shell_boots: [],
  appearance_profiles: [],
  appearance_css: [],
  appearance_effects: [],
  appearance_skins: [],
  sounds: [],
  hooks: [],
  verse_templates: [],
  tts_voices: [],
  tts_voice_plugins: [],
  llm_providers: [],
  llm_coding_agents: [],
  ide_hookups: [],
  walkthroughs: [],
  enabled_ids: [],
  ready: false,
};

let _contrib: PluginContributions = EMPTY;
let _contribSignature = "";
const _listeners = new Set<() => void>();
let _started = false;
let _pollId: number | undefined;
let _pollMs = 400;

function _emit() {
  for (const listener of _listeners) listener();
}

function _setContrib(next: PluginContributions) {
  if (next === _contrib) return;
  _contrib = next;
  setGatewayBilling(next.llm_providers || []);
  if (next.ready) _stopPoll();
  _emit();
}

function _stopPoll() {
  if (_pollId === undefined) return;
  window.clearTimeout(_pollId);
  _pollId = undefined;
}

async function refresh() {
  const api = getApi();
  // Focus windows boot before pywebview injects the API. Reporting ready with
  // no enabled ids here made them close every plugin tab — and then themselves.
  if (!api) return;
  if (typeof api.get_uefn_plugin_contributions !== "function") {
    if (!_contrib.ready) _setContrib({ ..._contrib, ready: true });
    return;
  }
  try {
    const next = await api.get_uefn_plugin_contributions();
    // Failed fetch: leave ready=false so AppearanceContext does not wipe a
    // saved plugin theme against an empty enabled_ids list.
    if (!next || next.ok === false) {
      _pollMs = Math.min(_pollMs + 400, 4000);
      return;
    }
    _pollMs = 400;
    const settingsTabs = withoutEmbeddedTabs(
      Array.isArray(next.settings_tabs) ? next.settings_tabs : [],
      (next as { llm_providers?: unknown }).llm_providers,
    );
    // Skip no-op refreshes — uefn_plugins_changed used to rebuild the Plugins
    // sidebar on every identical payload (felt like a constant reload).
    const nextWalkthroughs = Array.isArray((next as { walkthroughs?: unknown }).walkthroughs)
      ? (
          (next as { walkthroughs: PluginContributions["walkthroughs"] }).walkthroughs || []
        ).filter(
          (w) =>
            !!w && typeof w.id === "string" && Array.isArray(w.steps) && w.steps.length > 0,
        )
      : [];
    // Panel entries, UI routes and asset versions can change while tab labels
    // and enabled IDs stay identical. Compare the complete payload so a Store
    // update (including a late-arriving panel) cannot leave a stale registry.
    const signature = JSON.stringify(next);
    if (_contrib.ready && signature === _contribSignature) return;
    _setContrib({
      settings_tabs: settingsTabs,
      settings_sections: Array.isArray(next.settings_sections)
        ? next.settings_sections
            .filter(
              (s): s is PluginSettingsSection =>
                !!s &&
                typeof s.id === "string" &&
                typeof s.tab === "string" &&
                Array.isArray(s.properties),
            )
            .map((s) => ({
              ...s,
              properties: s.properties.filter((p) => p && typeof p.id === "string"),
            }))
        : [],
      dock_panels: Array.isArray(next.dock_panels) ? next.dock_panels : [],
      editor_kinds: Array.isArray(next.editor_kinds) ? next.editor_kinds : [],
      header_buttons: Array.isArray(next.header_buttons)
        ? next.header_buttons.filter(
            (b): b is PluginHeaderButton =>
              !!b && typeof b.id === "string" && typeof b.action === "string",
          )
        : [],
      header_menus: Array.isArray((next as { header_menus?: unknown }).header_menus)
        ? ((next as { header_menus: PluginHeaderMenu[] }).header_menus || []).filter(
            (m): m is PluginHeaderMenu =>
              !!m &&
              typeof m.id === "string" &&
              typeof m.plugin_id === "string" &&
              typeof m.ui === "string" &&
              m.ui.startsWith("panel:"),
          )
        : [],
      ui_panels: Array.isArray(next.ui_panels)
        ? next.ui_panels.filter(
            (p): p is PluginUiPanel =>
              !!p &&
              typeof p.id === "string" &&
              typeof p.entry === "string" &&
              typeof p.plugin_id === "string",
          )
        : [],
      chat_references: Array.isArray(next.chat_references)
        ? next.chat_references.filter(
            (row) =>
              !!row &&
              (row.trigger === "@" || row.trigger === "/") &&
              typeof row.id === "string" &&
              typeof row.label === "string" &&
              typeof row.href === "string",
          )
        : [],
      shell_boots: Array.isArray((next as { shell_boots?: unknown }).shell_boots)
        ? ((next as { shell_boots: PluginShellBoot[] }).shell_boots || []).filter(
            (b): b is PluginShellBoot =>
              !!b && typeof b.plugin_id === "string" && typeof b.entry === "string",
          )
        : [],
      appearance_profiles: Array.isArray(
        (next as { appearance_profiles?: unknown }).appearance_profiles,
      )
        ? (
            (next as { appearance_profiles: PluginAppearanceProfile[] }).appearance_profiles || []
          ).filter(
            (p): p is PluginAppearanceProfile =>
              !!p &&
              typeof p.id === "string" &&
              typeof p.name === "string" &&
              typeof p.plugin_id === "string",
          )
        : [],
      appearance_css: Array.isArray((next as { appearance_css?: unknown }).appearance_css)
        ? ((next as { appearance_css: PluginAppearanceCss[] }).appearance_css || []).filter(
            (c): c is PluginAppearanceCss =>
              !!c && typeof c.plugin_id === "string" && typeof c.entry === "string",
          )
        : [],
      appearance_effects: Array.isArray(
        (next as { appearance_effects?: unknown }).appearance_effects,
      )
        ? (
            (next as { appearance_effects: PluginAppearanceEffect[] }).appearance_effects || []
          ).filter(
            (e): e is PluginAppearanceEffect =>
              !!e &&
              typeof e.id === "string" &&
              typeof e.label === "string" &&
              typeof e.plugin_id === "string" &&
              typeof e.entry === "string",
          )
        : [],
      appearance_skins: Array.isArray((next as { appearance_skins?: unknown }).appearance_skins)
        ? ((next as { appearance_skins: PluginAppearanceSkin[] }).appearance_skins || []).filter(
            (s): s is PluginAppearanceSkin =>
              !!s &&
              typeof s.id === "string" &&
              typeof s.label === "string" &&
              typeof s.plugin_id === "string" &&
              typeof s.entry === "string",
          )
        : [],
      sounds: Array.isArray((next as { sounds?: unknown }).sounds)
        ? ((next as { sounds: PluginSound[] }).sounds || []).filter(
            (s): s is PluginSound =>
              !!s &&
              typeof s.id === "string" &&
              typeof s.file === "string" &&
              typeof s.plugin_id === "string",
          )
        : [],
      hooks: Array.isArray((next as { hooks?: unknown }).hooks)
        ? ((next as { hooks: PluginHook[] }).hooks || []).filter(
            (h): h is PluginHook =>
              !!h && typeof h.id === "string" && typeof h.plugin_id === "string",
          )
        : [],
      verse_templates: Array.isArray((next as { verse_templates?: unknown }).verse_templates)
        ? ((next as { verse_templates: PluginVerseTemplate[] }).verse_templates || [])
            .filter(
              (t): t is PluginVerseTemplate =>
                !!t &&
                typeof t.id === "string" &&
                typeof t.name === "string" &&
                typeof t.icon === "string" &&
                typeof t.content === "string" &&
                typeof t.plugin_id === "string",
            )
            .map((t) => ({
              ...t,
              files: Array.isArray(t.files)
                ? t.files.filter(
                    (f): f is { path: string; content: string } =>
                      !!f && typeof f.path === "string" && typeof f.content === "string",
                  )
                : undefined,
              connects: Array.isArray(t.connects)
                ? t.connects.filter((c): c is string => typeof c === "string" && c.length > 0)
                : undefined,
            }))
            .slice()
            .sort((a, b) => (a.order ?? 100) - (b.order ?? 100) || a.name.localeCompare(b.name))
        : [],
      tts_voices: Array.isArray((next as { tts_voices?: unknown }).tts_voices)
        ? ((next as { tts_voices: PluginTtsVoice[] }).tts_voices || []).filter(
            (v): v is PluginTtsVoice =>
              !!v && typeof v.id === "string" && typeof v.plugin_id === "string",
          )
        : [],
      tts_voice_plugins: Array.isArray((next as { tts_voice_plugins?: unknown }).tts_voice_plugins)
        ? ((next as { tts_voice_plugins: string[] }).tts_voice_plugins || []).filter(
            (p): p is string => typeof p === "string" && p.length > 0,
          )
        : [],
      llm_providers: Array.isArray((next as { llm_providers?: unknown }).llm_providers)
        ? ((next as { llm_providers: PluginLlmProvider[] }).llm_providers || [])
            .filter(
              (p): p is PluginLlmProvider =>
                !!p &&
                typeof p.id === "string" &&
                typeof p.label === "string" &&
                typeof p.plugin_id === "string" &&
                (p.kind === "secret" || p.kind === "url") &&
                typeof p.secret_key === "string",
            )
            .slice()
            .sort((a, b) => (a.order ?? 100) - (b.order ?? 100))
        : [],
      llm_coding_agents: Array.isArray((next as { llm_coding_agents?: unknown }).llm_coding_agents)
        ? (
            (next as {
              llm_coding_agents: Array<{
                id: string;
                label: string;
                order?: number;
                plugin_id: string;
                shows_thinking_effort?: boolean;
              }>;
            }).llm_coding_agents || []
          )
            .filter(
              (a) =>
                !!a &&
                typeof a.id === "string" &&
                typeof a.label === "string" &&
                typeof a.plugin_id === "string",
            )
            .slice()
            .sort((a, b) => (a.order ?? 100) - (b.order ?? 100))
        : [],
      ide_hookups: Array.isArray((next as { ide_hookups?: unknown }).ide_hookups)
        ? (
            (next as {
              ide_hookups: Array<{ kind: string; label?: string; plugin_id: string }>;
            }).ide_hookups || []
          ).filter(
            (h) =>
              !!h &&
              typeof h.kind === "string" &&
              typeof h.plugin_id === "string",
          )
        : [],
      walkthroughs: nextWalkthroughs,
      enabled_ids: Array.isArray(next.enabled_ids) ? next.enabled_ids : [],
      ready: true,
    });
    _contribSignature = signature;
  } catch {
    _pollMs = Math.min(_pollMs * 2, 8000);
  }
}

function _ensureStarted() {
  if (_started) return;
  _started = true;
  onApiReady(() => {
    void refresh();
  });
  installPanelPushBus();
  subscribePanelPush((event) => {
    if (event.type === "uefn_plugins_changed") void refresh();
  });
  // Missed uefn_plugins_changed (push before bus / no window) left Installed empty
  // forever — poll until the first successful contributions snapshot lands.
  const tick = () => {
    // A timer that outlives its page (a test's torn-down jsdom) has no window left.
    if (typeof window === "undefined") {
      _pollId = undefined;
      return;
    }
    if (_contrib.ready) {
      _stopPoll();
      return;
    }
    void refresh().finally(() => {
      if (typeof window === "undefined") {
        _pollId = undefined;
        return;
      }
      if (_contrib.ready) {
        _stopPoll();
        return;
      }
      _pollId = window.setTimeout(tick, _pollMs);
    });
  };
  _pollId = window.setTimeout(tick, _pollMs);
}

function subscribe(listener: () => void) {
  _listeners.add(listener);
  _ensureStarted();
  return () => {
    _listeners.delete(listener);
  };
}

function getSnapshot() {
  return _contrib;
}

/** What the plugins contribute right now, outside React (Show me looks their settings up). */
export function readPluginContributions(): PluginContributions {
  return _contrib;
}

/** Live contribution registry from enabled UEFN plugins (Store / local). */
export function usePluginContributions(): PluginContributions {
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}

export function pluginContributesSettingsTab(contrib: PluginContributions, tabId: string): boolean {
  return contrib.settings_tabs.some((t) => t.id === tabId);
}

export function pluginContributesDockPanel(contrib: PluginContributions, panelId: string): boolean {
  return contrib.dock_panels.some((p) => p.id === panelId);
}

/** Resolve ``ui: "panel:<panelId>"`` on a dock contribution (Phase-2 plugin HTML). */
export function dockPanelPluginUi(
  contrib: PluginContributions,
  dockPanelId: string,
): { pluginId: string; uiPanelId: string } | null {
  const row = contrib.dock_panels.find((p) => p.id === dockPanelId);
  if (!row) return null;
  const ui = String(row.ui || "").trim();
  if (!ui.startsWith("panel:")) return null;
  const uiPanelId = ui.slice("panel:".length).trim().toLowerCase();
  const pluginId = String(row.plugin_id || "").trim().toLowerCase();
  if (!uiPanelId || !pluginId) return null;
  return { pluginId, uiPanelId };
}

/** Resolve a plugin UI panel that claims this file path (suffixes first, then kind). */
export function resolvePluginEditorForFile(
  contrib: PluginContributions,
  relativePath: string,
  fileKind: string,
): { pluginId: string; panelId: string } | null {
  const lower = (relativePath || "").toLowerCase().replace(/\\/g, "/");
  const dot = lower.lastIndexOf(".");
  const suffix = dot >= 0 ? lower.slice(dot) : "";

  let byKind: PluginEditorKind | undefined;
  for (const row of contrib.editor_kinds) {
    const pluginId = String(row.plugin_id || "").trim().toLowerCase();
    const ui = String(row.ui || "").trim();
    if (!pluginId || !ui.startsWith("panel:")) continue;
    const suffixes = Array.isArray(row.suffixes)
      ? row.suffixes.map((s) => String(s || "").toLowerCase())
      : [];
    if (suffix && suffixes.includes(suffix)) {
      return { pluginId, panelId: ui.slice("panel:".length).trim().toLowerCase() };
    }
    if (!byKind && row.kind === fileKind) {
      byKind = row;
    }
  }
  if (!byKind) return null;
  const pluginId = String(byKind.plugin_id || "").trim().toLowerCase();
  const ui = String(byKind.ui || "").trim();
  if (!pluginId || !ui.startsWith("panel:")) return null;
  return { pluginId, panelId: ui.slice("panel:".length).trim().toLowerCase() };
}

export function pluginSettingsSectionsForTab(
  contrib: PluginContributions,
  tabId: string,
): PluginSettingsSection[] {
  return contrib.settings_sections
    .filter((s) => s.tab === tabId)
    .sort((a, b) => {
      const ao = typeof a.order === "number" ? a.order : 100;
      const bo = typeof b.order === "number" ? b.order : 100;
      if (ao !== bo) return ao - bo;
      return String(a.id).localeCompare(String(b.id));
    });
}

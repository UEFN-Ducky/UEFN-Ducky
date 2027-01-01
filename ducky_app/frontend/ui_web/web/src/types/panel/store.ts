// The Store, release notes, and what an installed plugin adds to the window.

export type DuckyOSStoreItemState = "available" | "installed" | "update" | "unsupported";

export interface DuckyOSStoreItemDto {
  slug?: string;
  /** Install package type (plugin zip vs skill pack) — not a browse filter. */
  kind?: string;
  /** Legacy install bucket: plugins | skills */
  category?: string;
  /** Browse categories (multi): plugins, skills, themes, … */
  categories?: string[];
  tags?: string[];
  name?: string;
  description?: string;
  /** Optional public repository URL from the Store catalog. */
  repo_url?: string;
  latest_version?: string;
  pack_version?: number;
  /** Display version on disk ("1.0.11" or 37) — never compare, rank with pack_version. */
  installed_version?: number | string | null;
  state?: DuckyOSStoreItemState | string;
  enabled?: boolean | null;
  source?: string | null;
  install_count?: number | null;
  has_icon?: boolean;
  icon_mime?: string | null;
  icon_data_url?: string | null;
  /** Private items are listed only to their audience. */
  visibility?: "public" | "private";
  audience_id?: string | null;
  audience_label?: string;
  /** "Windows only" when this machine can't load the plugin's build (loader_platform.card_badge). */
  platform_badge?: string;
  /** The `os-arch` builds the Store has (`windows-x86_64`, `macos-arm64`…); none = a source plugin. */
  platforms?: string[];
  /** This machine's `os-arch` key (`macos-aarch64`), same spelling as `platforms`. */
  host_platform?: string;
  /** Shared with the signed-in account (Shared category). */
  mine?: boolean;
  /** Content summary when a plugin bundles skills/themes/etc. */
  contributes_summary?: string[];
}

export interface DuckyOSStoreAudienceNote {
  id: string;
  label: string;
  note: string;
}

export interface DuckyOSStoreCatalog {
  ok?: boolean;
  error?: string;
  code?: string;
  /** Version token of this catalog; pass it back to get `unchanged` instead of the whole catalog. */
  etag?: string;
  /** The copy whose etag was passed is still current (no items in this reply). */
  unchanged?: boolean;
  /** Account this catalog was fetched as ("" signed out) — caches are keyed by it. */
  account?: string;
  /** The account has private audiences (the Shared category shows); missing = false. */
  audiences?: boolean;
  /** Notes per audience (only with `audiences`), e.g. why its private items are hidden. */
  audienceNotes?: DuckyOSStoreAudienceNote[];
  /** What the Shared category is called (the provider's word for it). */
  audienceCategoryLabel?: string;
  /** What the empty Shared category says, and where its link goes. */
  audienceEmpty?: { text?: string; actionLabel?: string; path?: string } | null;
  items?: DuckyOSStoreItemDto[];
}

export interface DuckyOSStorePatchNote {
  version?: string;
  changelog?: string;
  created_at?: string | null;
  /** App versions only: the one-line changes the What's new window lists. */
  items?: WhatsNewItem[];
}

export type WhatsNewKind = "new" | "improved" | "fix";

export interface WhatsNewItem {
  kind: WhatsNewKind;
  text: string;
}

export interface WhatsNewVersion {
  version: string;
  created_at?: string | null;
  items: WhatsNewItem[];
}

export interface WhatsNewStatus {
  /** The running version. */
  current: string;
  last_seen?: string | null;
  /** When the Store released the running version. */
  released_at?: string | null;
  /** Open the window now with `versions`. */
  show: boolean;
  /** The versions not seen yet, newest first. */
  versions: WhatsNewVersion[];
  /** The latest versions with changes, newest first (Settings reopens these). */
  recent: WhatsNewVersion[];
  error?: string | null;
}

export interface DuckyOSStoreVersions {
  ok?: boolean;
  error?: string;
  code?: string;
  slug?: string;
  versions?: DuckyOSStorePatchNote[];
}

export interface DuckyOSStoreInstallResult {
  ok?: boolean;
  error?: string;
  code?: string;
  slug?: string;
  kind?: string;
  version?: string;
  pack_version?: number;
  import?: { ok?: boolean; error?: string; pack_id?: string; id?: string };
}

export interface UefnPluginContributionsDto {
  ok?: boolean;
  error?: string;
  settings_tabs?: Array<{ id: string; label?: string; icon?: string; ui?: string; plugin_id?: string }>;
  settings_sections?: Array<{
    id: string;
    tab: string;
    title?: string;
    description?: string;
    order?: number;
    plugin_id?: string;
    properties: Array<{
      id: string;
      type?: string;
      default?: boolean | string | number;
      label?: string;
      description?: string;
      placeholder?: string;
      options?: Array<{ value: string; label?: string }>;
    }>;
  }>;
  dock_panels?: Array<{
    id: string;
    title?: string;
    defaultSide?: string;
    ui?: string;
    css?: string;
    plugin_id?: string;
  }>;
  editor_kinds?: Array<{ kind: string; title?: string; ui?: string; plugin_id?: string }>;
  header_buttons?: Array<{
    id: string;
    title?: string;
    icon?: string;
    action: string;
    order?: number;
    plugin_id?: string;
  }>;
  ui_panels?: Array<{
    id: string;
    title?: string;
    icon?: string;
    entry: string;
    plugin_id?: string;
    version?: number | string;
  }>;
  chat_references?: Array<{
    trigger: "@" | "/" | string;
    id: string;
    label: string;
    group?: string;
    description?: string;
    href: string;
    plugin_id?: string;
  }>;
  shell_boots?: Array<{ plugin_id: string; entry: string }>;
  appearance_profiles?: Array<{
    id: string;
    name: string;
    plugin_id: string;
    foundation?: Record<string, string>;
    overrides?: Record<string, string>;
    status_overrides?: Record<string, Partial<Record<"bg" | "border" | "text" | "dim", string>>>;
  }>;
  appearance_css?: Array<{ plugin_id: string; entry: string }>;
  appearance_effects?: Array<{
    id: string;
    label: string;
    plugin_id: string;
    entry: string;
  }>;
  appearance_skins?: Array<{
    id: string;
    label: string;
    plugin_id: string;
    entry: string;
    css?: string;
  }>;
  sounds?: Array<{ id: string; label?: string; file: string; plugin_id: string }>;
  hooks?: Array<{ id: string; label?: string; plugin_id: string }>;
  automations_nodes?: Array<{
    id: string;
    label?: string;
    group?: string;
    description?: string;
    plugin_id: string;
  }>;
  automations_triggers?: Array<{
    id: string;
    label?: string;
    group?: string;
    description?: string;
    plugin_id: string;
  }>;
  /** New-file Verse scaffolds from `contributes.verse.templates`. */
  verse_templates?: Array<{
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
  }>;
  tts_voices?: Array<{ id: string; label?: string; plugin_id: string }>;
  /** Enabled plugin ids that expose dynamic (runtime-fetched) TTS voices. */
  tts_voice_plugins?: string[];
  /** Gateway providers for Settings → LLMs (e.g. OpenAI / Ollama Store plugins). */
  llm_providers?: Array<{
    id: string;
    label: string;
    kind: "secret" | "url";
    secret_key: string;
    default_url?: string;
    order?: number;
    plugin_id: string;
    icon_data_url?: string;
    chat?: boolean;
  }>;
  /** Gateway coding agents (e.g. Codex via OpenAI plugin). */
  llm_coding_agents?: Array<{
    id: string;
    label: string;
    order?: number;
    plugin_id: string;
  }>;
  agent_tools?: Record<string, { category?: string; tools?: string[] }>;
  enabled_ids?: string[];
}

export interface UefnPluginDto {
  id: string;
  label?: string;
  description?: string;
  version?: number | string;
  kind?: string;
  source?: string;
  enabled?: boolean;
  local_trusted?: boolean;
  path?: string;
  /** Raw plugin.json contributes (settings.tabs, llm.providers, walkthrough, …). */
  contributes?: Record<string, unknown>;
  default_enabled?: boolean;
}

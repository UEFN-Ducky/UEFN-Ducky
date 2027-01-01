// Settings: appearance, the panel's own settings, memory, the account and remote access.

export interface AppearanceSoundsDto {
  enabled?: boolean;
  volume?: number;
  /** hookId → soundRef (builtin:… | plugin:… | file:…). */
  mapping?: Record<string, string>;
}

export interface AppearanceDto {
  foundation: Record<string, string>;
  overrides: Record<string, string>;
  status_overrides: Record<string, Partial<Record<"bg" | "border" | "text" | "dim", string>>>;
  profiles?: AppearanceProfileDto[];
  active_profile_id?: string;
  /** Empty = none; ``matrix`` = built-in; ``plugin:<pluginId>:<effectId>`` from plugins. */
  effect_id?: string;
  /** When false, keep effect_id but do not mount the background animation. */
  effects_enabled?: boolean;
  /** Empty = none; ``plugin:<pluginId>:<skinId>`` full chrome skin. */
  skin_id?: string;
  /** Per plugin-profile customizations keyed by ``plugin:<pluginId>:<localId>``. */
  profile_patches?: Record<string, AppearanceProfilePatchDto>;
  /** Global sound-effect settings (not per-profile). */
  sounds?: AppearanceSoundsDto;
}

export interface AppearanceProfilePatchDto {
  foundation?: Record<string, string>;
  overrides?: Record<string, string>;
  status_overrides?: Record<string, Partial<Record<"bg" | "border" | "text" | "dim", string>>>;
  effect_id?: string;
  effects_enabled?: boolean;
  skin_id?: string;
}

export interface AppearanceProfileDto {
  id: string;
  name: string;
  foundation: Record<string, string>;
  overrides: Record<string, string>;
  status_overrides: Record<string, Partial<Record<"bg" | "border" | "text" | "dim", string>>>;
}

export interface PanelSettingsDto {
  agent_provider: string;
  agent_model: string;
  /** Qualified "backend:model_id" used when a Ducky/chat has no model of its own. */
  default_model?: string;
  /** Providers whose API key agents may start chats on (billed per token). */
  agent_api_keys?: string[];
  uefn_project_root: string;
  antigravity_config_path: string;
  verse_diagnostics_cache_enabled?: boolean;
  verse_diagnostics_auto_check?: boolean;
  ai_ignore_patterns?: string[];
  ai_ignore_strict?: boolean;
  allow_settings_write?: boolean;
  allow_agent_clicks?: boolean;
  /** Every chat runs as Allow everything: no permission cards, questions still come. */
  allow_everything_all_chats?: boolean;
  allow_see_uefn?: boolean;
  allow_see_other_programs?: boolean;
  show_hidden_project_files?: boolean;
  terminals_enabled?: boolean;
  usage_stats?: boolean;
  prompt_caching_enabled?: boolean;
  freeze_prompt_prefix?: boolean;
  anthropic_extended_cache_ttl?: boolean;
  default_coding_agent?: string;
  duckyos_base_url?: string;
  remote_access?: boolean;
  voice_enabled?: boolean;
  voice_spoken_style?: string;
  voice_summary_model?: string;
  voice_default_voice?: string;
  voice_default_speed?: number;
  voice_live_auto_send?: boolean;
  /** 0–1: how much live voice narrates tools/thinking. */
  voice_process_talk?: number;
  /** empty = system/browser speech; openai = Whisper/Realtime. */
  voice_stt_provider?: string;
  mic_permission?: "ask" | "allow" | "block" | string;
  mic_device_id?: string;
  output_device_id?: string;
  tts_volume?: number;
  audio_muted?: boolean;
  memory_auto_compress?: boolean;
  prompt_dedupe_exact_blocks?: boolean;
  memory_keep_last_messages?: number;
  memory_compress_messages?: number;
  memory_compress_tokens?: number;
  memory_index_max_chars?: number;
  memory_summary_model?: string;
  /** Rename a new ducky after the role its first message asks for. */
  chat_auto_title?: boolean;
  /** Composer @ menu. Missing key stays on. */
  chat_mentions_enabled?: boolean;
  /** Composer / reference rows under the command list. Missing key stays on. */
  chat_slash_references_enabled?: boolean;
  /** Cheap model that refines the auto role title (empty = keyword names only). */
  chat_title_model?: string;
  /** Plugin id that makes pictures / 3D models when nothing else is picked (empty = first one set up). */
  default_image_provider?: string;
  default_mesh_provider?: string;
  /** Plugin id that makes videos / music when nothing else is picked (empty = first one set up). */
  default_video_provider?: string;
  default_music_provider?: string;
  /** Public web lookup: off, ask once per chat, or on. */
  web_access?: "off" | "ask" | "on" | string;
  /** Follow agent file edits in the editor (walkthrough). */
  follow_code_enabled?: boolean;
  follow_code_speed?: "slow" | "normal" | "fast" | "instant" | string;
  follow_code_split_beside_chat?: boolean;
  /** Product walkthrough completion flags keyed by tour id. */
  walkthrough_completed?: Record<string, boolean>;
  /** Start a view's tour the first time it opens (Workflows…). Missing key stays on. */
  first_open_tours?: boolean;
  /** Ducky's Show me plays right away; off = only the chat button. Missing key stays on. */
  show_me_autoplay?: boolean;
  /** Open hidden in the tray at Windows sign-in so opening is instant. Missing key stays on. */
  start_with_windows?: boolean;
  /** Low RAM / graphics memory notifications while Ducky runs. Missing key stays on. */
  pc_memory_warnings?: boolean;
  /** Update feed in use: "beta" | "stable" (the platform default when never saved). */
  update_channel?: string;
  coding_agents?: Record<
    string,
    {
      enabled?: boolean;
      cli_path?: string;
      default_args?: string;
    }
  >;
}

export interface MemorySettingsDto {
  ok?: boolean;
  memory_auto_compress: boolean;
  prompt_dedupe_exact_blocks: boolean;
  memory_keep_last_messages: number;
  memory_compress_messages: number;
  memory_compress_tokens: number;
  memory_index_max_chars: number;
  memory_summary_model: string;
  index_est_tokens?: number;
  index_chars?: number;
}

export interface ChatContextMemoryDto {
  ok?: boolean;
  error?: string;
  conv_id?: string;
  title?: string;
  ducky_name?: string;
  message_count?: number;
  keep_last?: number;
  context_summary?: string;
  context_summary_through?: number;
  context_summary_tokens?: number;
  estimated_history_tokens?: number;
  compress_recommended?: boolean;
  auto_compress?: boolean;
  compressed?: boolean;
  cleared?: boolean;
  method?: string;
  summary_preview?: string;
  reason?: string;
}

/** Another of your UEFN Duckies, and its chats as this Ducky last copied them. */
export interface DuckySyncPeer {
  ducky: string;
  name: string;
  synced: number;
  chats: Array<{ conv_id: string; title: string; updated: number; synced: number }>;
}

/** A chat made on this PC before signing in (or a group, with every chat in it). */
export interface LocalChatRow {
  id: string;
  title: string;
  updated: number;
  /** How many chats move or go with it (its sub-agent chats, or the whole group). */
  chats: number;
  group: boolean;
}

export interface DuckyOSAccountStatus {
  ok?: boolean;
  logged_in?: boolean;
  /** Host account key ("" signed out): keys per-account caches such as plugin prefs. */
  account?: string;
  needs_code?: boolean;
  browser_pending?: boolean;
  user_code?: string;
  plugin_disabled?: boolean;
  base_url?: string;
  default_base_url?: string;
  email?: string;
  display_name?: string;
  user_id?: string;
  roles?: string[];
  permissions?: string[];
  agent_denied?: string[];
  agent_settings?: AgentCapsSettings;
  device_key_active?: boolean;
  device_key_error?: string;
  session_expired?: boolean;
  error?: string;
  code?: string;
  email_hint?: string;
  ttl_seconds?: number;
}

export type AgentCapsSettings = {
  allow_settings_write?: boolean;
  allow_agent_clicks?: boolean;
  allow_see_uefn?: boolean;
  allow_see_other_programs?: boolean;
};

export type RemoteAccessStatus = {
  ok?: boolean;
  enabled?: boolean;
  running?: boolean;
  error?: string;
  site_update_pending?: boolean;
  sessions?: number;
  session_list?: { n: number; expires_in_s: number }[];
};

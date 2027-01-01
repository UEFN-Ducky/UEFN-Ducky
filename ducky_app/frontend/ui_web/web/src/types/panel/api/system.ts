import type {
  AppDataActionResult,
  AppDataChildren,
  AppDataOverview,
  AppDataProject,
  OfflineDictation,
  SearchQueryResult,
  SearchStatus,
  StoreActionResult,
  StoreOverview,
  StoreTablePreview,
  WinSttEvent,
} from "../appData";
import type { WindowBox } from "../events";
import type {
  ConversationSkillSelectionResultDto,
  ConversationSkillsDto,
  SkillInfoDto,
  SkillPackCreateResultDto,
  SkillPackDraftResultDto,
  SkillSaveResultDto,
} from "../skills";

/** Starting UEFN, Remote View, logs, app data, a chat's skills and voice. */
export interface SystemApi {
  /** Launch UnrealEditorFortnite.exe with Epic hub extras — no island. */
  launch_uefn?(): Promise<{ ok: boolean; path?: string; exe?: string }>;
  /** Launch UnrealEditorFortnite.exe into the current island (-ValkyrieProject). */
  launch_uefn_project?(): Promise<{ ok: boolean; path?: string; exe?: string }>;
  /** WM_CLOSE UEFN, press Save, taskkill only if it is still up. */
  close_uefn?(): Promise<{ ok: boolean; killed?: boolean; graceful?: boolean }>;
  /** Close UEFN, then launch the current island again. */
  restart_uefn_project?(): Promise<{ ok: boolean; path?: string; killed?: boolean; graceful?: boolean }>;
  /** Restart the UEFN listener; when it is offline, turn Python on in UEFN through Epic MCP. */
  restart_listener?(): Promise<{ ok: boolean; action?: string; message?: string }>;
  rtc_signal?(session_id: string, payload: Record<string, unknown>): Promise<boolean>;
  /** Direct Remote View: the page posts its full-ICE answer for a viewer session. */
  direct_rtc_answer?(session: string, answer: { type: string; sdp: string } | null, fingerprint?: string, error?: string): Promise<boolean>;
  /** Direct Remote View: loopback signaling for local end-to-end runs. */
  direct_rtc_connect?(args: Record<string, unknown>): Promise<Record<string, unknown>>;
  /** Methods the desktop refuses over any remote transport. */
  remote_deny_methods?(): Promise<string[]>;
  window_input?(hwnd: string | number, event: Record<string, unknown>): Promise<void>;
  window_box?(hwnd: string | number): Promise<WindowBox>;
  /** True when the watched window's thread is showing a text caret. */
  window_text_focus?(hwnd: string | number): Promise<boolean>;
  /** Blank our window titles (on) while getDisplayMedia lists windows; nested, restores itself after a minute. */
  capture_list_shield?(on: boolean): Promise<boolean>;
  /** Prompt-free native capture of a window / display on any monitor; frames come as native-frame messages. */
  native_capture_start?(view: string, fps?: number): Promise<{ ok: boolean; view?: string; error?: string }>;
  native_capture_stop?(view: string): Promise<boolean>;
  pick_project_path(): Promise<string | null>;
  deploy(project_path?: string): Promise<string[]>;
  apply_ide(kind: string): Promise<string>;
  test_ide(kind: string): Promise<{ ok: boolean; detail: string }>;
  get_ide_statuses(): Promise<Record<string, { ok: boolean; detail: string }>>;
  get_log(): Promise<string[]>;
  clear_log(): Promise<string[]>;
  get_errors(): Promise<string[]>;
  /** How many error and log lines there are, without reading them. */
  get_log_counts?(): Promise<{ errors: number; log: number }>;
  clear_errors(): Promise<string[]>;
  copy_support_dump(): Promise<string>;
  submit_feedback(payload: {
    message: string;
    email?: string;
    include_errors?: boolean;
    include_log?: boolean;
  }): Promise<{ ok: boolean; error?: string }>;
  copy_text(text: string): Promise<boolean>;
  pull_editor_log(): Promise<void>;
  open_appdata(): Promise<void>;
  appdata_overview(): Promise<AppDataOverview>;
  appdata_children(rel?: string): Promise<AppDataChildren>;
  appdata_open(rel?: string): Promise<void>;
  appdata_clear(rel: string): Promise<AppDataActionResult>;
  appdata_delete(rel: string): Promise<AppDataActionResult>;
  appdata_sweep(): Promise<Record<string, number>>;
  appdata_projects(): Promise<{ projects: AppDataProject[]; bytes: number }>;
  appdata_delete_project(slug: string): Promise<AppDataActionResult>;
  appdata_clear_caches(): Promise<AppDataActionResult>;
  store_overview(): Promise<StoreOverview>;
  store_table_preview(table: string, limit?: number, offset?: number): Promise<StoreTablePreview>;
  store_action(action: string, arg?: string): Promise<StoreActionResult>;
  search_status(): Promise<SearchStatus>;
  search_rebuild(): Promise<{ ok: boolean; error?: string }>;
  search_query(text: string, kind?: "skills" | "tools", limit?: number): Promise<SearchQueryResult>;
  open_path_in_explorer(path: string): Promise<void>;
  open_project_path_in_explorer(relative_path: string): Promise<void>;
  open_skill_pack_folder(pack_id: string): Promise<void>;
  get_skill_info(): Promise<SkillInfoDto>;
  get_conversation_skills(conv_id: string): Promise<ConversationSkillsDto>;
  set_conversation_skills(conv_id: string, filenames: string[]): Promise<{ ok: boolean; enabled_skills: string[] }>;
  set_conversation_skill_selection(
    conv_id: string,
    enabled_packs: string[],
    enabled_subskills: Record<string, string[]>,
  ): Promise<ConversationSkillSelectionResultDto>;
  set_default_enabled_skills(filenames: string[]): Promise<{ ok: boolean; default_enabled_skills: string[] }>;
  set_default_skill_selection(
    enabled_packs: string[],
    enabled_subskills: Record<string, string[]>,
  ): Promise<ConversationSkillSelectionResultDto>;
  save_subskill(pack_id: string, subskill_id: string, text: string): Promise<SkillSaveResultDto>;
  create_skill_pack(pack_id: string, label: string, description?: string): Promise<SkillPackCreateResultDto>;
  draft_skill_pack(description: string, model: string, provider?: string): Promise<SkillPackDraftResultDto>;
  /** Run allowlisted PanelApi work on a worker; poll with bridge_job_poll. */
  bridge_job_start?(
    name: string,
    args?: unknown[],
  ): Promise<{ ok: boolean; job_id?: string; pending?: boolean; error?: string }>;
  bridge_job_poll?(
    job_id: string,
  ): Promise<Record<string, unknown> & { ok?: boolean; pending?: boolean; job_id?: string; error?: string }>;
  voice_whisper_installed?(lang?: string): Promise<OfflineDictation>;
  voice_whisper_install?(engine?: string): Promise<{ ok: boolean; error?: string }>;
  voice_whisper_transcribe?(
    audio: string,
    lang?: string,
    prompt?: string,
  ): Promise<{ ok: boolean; text?: string; language?: string; error?: string }>;
  voice_transcribe_audio?(
    b64_audio: string,
    mime?: string,
  ): Promise<{ ok: boolean; text?: string; error?: string; model?: string }>;
  voice_create_realtime_token?(): Promise<{
    ok: boolean;
    value?: string;
    ws_url?: string;
    expires_at?: number;
    error?: string;
  }>;
  voice_summarize_reply?(
    assistant_text: string,
    model?: string,
  ): Promise<{ ok: boolean; text?: string; error?: string; verbatim?: boolean }>;
  /** Offline Windows Speech (desktop only). Jobs keep the bridge responsive. */
  voice_win_tts_start?(text: string, voice_id?: string): Promise<{ ok: boolean; job_id?: string; error?: string }>;
  voice_win_tts_voices_start?(): Promise<{ ok: boolean; job_id?: string; error?: string }>;
  voice_win_tts_poll?(job_id: string): Promise<{
    ok: boolean; pending?: boolean; error?: string; code?: string;
    audio_base64?: string; mime?: string;
    voices?: { id: string; label: string; lang?: string }[];
  }>;
  /** Windows dictation (desktop only — denied for remote). */
  voice_win_stt_prewarm?(): Promise<{ ok: boolean; error?: string; code?: string }>;
  voice_win_stt_start?(
    lang?: string,
  ): Promise<{ ok: boolean; session?: string; cursor?: number; lang?: string; error?: string; code?: string }>;
  voice_win_stt_poll?(
    session: string,
    cursor: number,
    wait_ms?: number,
  ): Promise<{ ok: boolean; events?: WinSttEvent[]; cursor?: number; active?: boolean }>;
  voice_win_stt_stop?(session: string): Promise<{ ok: boolean; error?: string }>;
  voice_win_stt_cancel?(session: string): Promise<{ ok: boolean; error?: string }>;
  voice_open_windows_settings?(page: string): Promise<{ ok: boolean; error?: string }>;
  plugin_tts_start?(
    plugin_id: string,
    text?: string,
    voice_id?: string,
  ): Promise<{ ok: boolean; job_id?: string; pending?: boolean; error?: string }>;
  plugin_tts_poll?(
    job_id: string,
  ): Promise<{
    ok: boolean;
    pending?: boolean;
    job_id?: string;
    audio_base64?: string;
    mime?: string;
    error?: string;
  }>;
  /** Fetch a plugin's dynamic voices (e.g. an account's cloned voices) — start then poll. */
  plugin_tts_voices_start?(
    plugin_id: string,
  ): Promise<{ ok: boolean; job_id?: string; pending?: boolean; error?: string }>;
  plugin_tts_voices_poll?(
    job_id: string,
  ): Promise<{
    ok: boolean;
    pending?: boolean;
    job_id?: string;
    voices?: Array<{ id: string; label?: string }>;
    error?: string;
  }>;
  /** Store an encrypted secret declared in a plugin's manifest secret_keys (e.g. an API key). */
  set_uefn_plugin_secret?(
    plugin_id: string,
    key: string,
    value: string,
  ): Promise<{ ok: boolean; plugin_id?: string; key?: string; set?: boolean; error?: string }>;
}

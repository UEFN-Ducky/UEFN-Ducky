import type { CrashReportsState, StarterPluginDto } from "../agents";
import type { AppUpdateStatus, AutoUpdateStatus, InstallInfo, NetworkTest, UpdateProgress, UpdateUiReport, UpdaterResult } from "../app";
import type { FfmpegStatusDto, VideoPrepStatusDto, VideoSettingsDto } from "../chat";
import type { BrowserLoginsResult, BrowserPaneState } from "../events";
import type { ListenerStatus } from "../projects";
import type { DuckyOSAccountStatus, DuckySyncPeer, LocalChatRow, RemoteAccessStatus } from "../settings";
import type { DuckyOSStoreCatalog, DuckyOSStoreInstallResult, DuckyOSStorePatchNote, DuckyOSStoreVersions, WhatsNewStatus } from "../store";
import type { EditorLayoutState, EditorWorkspaceSnapshot, FocusWindowSnapshot } from "../tabs";

/** Windows and their tabs, the Browser, updates, the account and the Store. */
export interface WindowApi {
  /** A file attached to an answer on an agent's question card, saved in that chat. */
  save_chat_file?(
    conv_id: string,
    name: string,
    data_base64: string,
  ): Promise<{ ok: boolean; path?: string; readable_path?: string; size_bytes?: number; error?: string }>;
  stage_video_attachment?(
    conv_id: string,
    name: string,
    mime: string,
    data_base64: string,
  ): Promise<{
    ok: boolean;
    error?: string;
    staged_id?: string;
    size_bytes?: number;
    mime?: string;
    needs_ffmpeg?: boolean;
    ffmpeg?: FfmpegStatusDto;
    prep?: VideoPrepStatusDto;
  }>;
  get_video_settings?(convId?: string, model?: string, codingAgent?: string): Promise<VideoSettingsDto>;
  set_video_settings?(patch: Partial<Omit<VideoSettingsDto, "ffmpeg" | "ok">>): Promise<VideoSettingsDto>;
  get_ffmpeg_status?(): Promise<FfmpegStatusDto>;
  install_ffmpeg?(): Promise<FfmpegStatusDto>;
  remove_ffmpeg?(): Promise<FfmpegStatusDto>;
  get_listener_status(): Promise<ListenerStatus>;
  get_window_bounds(): Promise<{ x: number; y: number; width: number; height: number; scale?: number }>;
  set_window_bounds(x: number, y: number, width: number, height: number): Promise<void>;
  dock_focus_window_beside_main(): Promise<void>;
  uses_native_window_chrome(): Promise<boolean>;
  begin_native_window_move(): Promise<boolean>;
  begin_native_window_resize(edge: string): Promise<boolean>;
  open_focus_window(focus_id: string, title: string, solo?: boolean): Promise<void>;
  /** False when the drop landed back in this window — the caller keeps the tab. `wid`: the window it comes from. */
  open_focus_window_at_point(focus_id: string, title: string, screen_x: number, screen_y: number, wid?: string): Promise<boolean>;
  /** A tab was grabbed or its menu opened: a hidden window is loaded for it. */
  prepare_focus_window?(): Promise<void>;
  /** This focus window takes tabs now ("hooks"), or its first tab is drawn ("shown"). */
  focus_window_ready?(wid: string, stage: "hooks" | "shown"): Promise<void>;
  open_focus_window_group?(tabs: { focus_id: string; title: string }[]): Promise<void>;
  list_focus_tab_ids?(): Promise<string[]>;
  adopt_tab_into_this_focus_window(focus_id: string, title: string, wid?: string): Promise<void>;
  raise_focus_window(focus_id: string): Promise<void>;
  /** `logins`: words, `keep` (default), `lock` or `private` (the page's logins go when Ducky
   * closes), and `lasting` beside keep or lock (cookies without an end date are not kept). */
  browser_pane_open?(pane_id: string, url?: string, wid?: string, logins?: string): Promise<BrowserPaneState>;
  /** The Browser's saved logins: `state`, `setup`, `unlock`, `lock`, `fresh` or `forget`. The ones
   * saved for agents, never with a password: `accounts`, `account_add` (`arg`: the login page's
   * address) or `account_remove` (`arg`: its id). */
  browser_pane_logins?(action: string, arg?: string): Promise<BrowserLoginsResult>;
  browser_pane_set_bounds?(
    pane_id: string,
    x: number,
    y: number,
    width: number,
    height: number,
    viewport_w?: number,
    viewport_h?: number,
    visible?: boolean,
    why?: string,
    holes?: number[][],
  ): Promise<{ ok?: boolean; error?: string }>;
  browser_pane_navigate?(pane_id: string, url: string): Promise<{ ok?: boolean; error?: string }>;
  /** `closed` (of `show_check`): why the page did not open, `no_window` when Ducky has none. */
  browser_pane_command?(pane_id: string, command: string, arg?: unknown): Promise<{ ok?: boolean; error?: string; closed?: string }>;
  browser_pane_state?(pane_id: string): Promise<BrowserPaneState>;
  browser_pane_close?(pane_id: string): Promise<{ ok?: boolean; closed?: boolean }>;
  /** JPEG data URL of what the pane shows, painted in its place under HTML overlays. */
  browser_pane_snapshot?(pane_id: string): Promise<{ ok?: boolean; data?: string; error?: string }>;
  browser_pane_list?(): Promise<{
    ok?: boolean;
    panes?: BrowserPaneState[];
    pane_count?: number;
  }>;
  /** Emergency: hide every native browser pane (stuck overlay / click-steal recovery). */
  browser_pane_hide_all?(): Promise<{ ok?: boolean; hidden?: number }>;
  browser_clear_browsing_data?(kinds?: string): Promise<{
    ok?: boolean;
    via?: string;
    kinds?: string;
    removed?: string[];
    errors?: string[];
    error?: string;
  }>;
  browser_runtime_info?(): Promise<{
    ok?: boolean;
    engine?: string;
    browser_version?: string;
    chrome_major?: string;
    user_agent?: string;
    user_data_dir?: string;
    ebwebview_dir?: string;
    isolation?: string;
    secure_profile?: boolean;
    https_only_nav?: boolean;
    self_embed_blocked?: boolean;
    protections?: string[];
  }>;
  browser_site_security?(pane_id?: string): Promise<{
    ok?: boolean;
    error?: string;
    pane_id?: string;
    site?: {
      url?: string;
      title?: string;
      host?: string;
      scheme?: string;
      connection?: string;
      headline?: string;
      detail?: string;
      certificate?: string;
      cert_error?: string;
      cookie_count?: number;
      cookies?: Array<{
        name?: string;
        domain?: string;
        path?: string;
        secure?: boolean;
        http_only?: boolean;
        session?: boolean;
      }>;
      is_playing_audio?: boolean;
      is_muted?: boolean;
    };
    runtime?: Record<string, unknown>;
    protections?: string[];
  }>;
  notify_focus_tab_active(focus_id: string, title: string): Promise<void>;
  report_focus_window_layout(birth_tab_id: string, layout: EditorLayoutState): Promise<void>;
  return_tab_to_main(focus_id: string, title: string, wid?: string): Promise<boolean>;
  close_focus_window(focus_id: string, reason?: string, wid?: string): Promise<void>;
  close_all_focus_windows(): Promise<void>;
  get_editor_workspace(slug?: string): Promise<EditorWorkspaceSnapshot>;
  save_editor_workspace(payload: EditorWorkspaceSnapshot): Promise<void>;
  /** Durable left/right dock rails (AppData). Empty object = nothing saved yet. */
  get_workspace_dock?(window_id?: string): Promise<Record<string, unknown>>;
  save_workspace_dock?(payload: {
    window_id?: string;
    snapshot: Record<string, unknown>;
  }): Promise<void>;
  get_header_visibility?(): Promise<{ hidden?: string[]; applied?: string[] }>;
  save_header_visibility?(payload: { hidden: string[]; applied?: string[] }): Promise<void>;
  restore_focus_windows(groups?: FocusWindowSnapshot[]): Promise<void>;
  report_editor_state(relative_path: string, state: Record<string, unknown>): Promise<void>;
  /** `wid` = this window's registry id; without it the host closes the ACTIVE window. */
  /** `returnTabs`: hand this window's tabs back to the main window (its close button). */
  close_this_window(reason?: string, wid?: string, returnTabs?: boolean): Promise<void>;
  is_focus_window(): Promise<boolean>;
  toggle_maximize(): Promise<boolean>;
  is_window_maximized?(): Promise<boolean>;
  minimize_window(): Promise<void>;
  get_version(): Promise<string>;
  get_app_update_status(): Promise<AppUpdateStatus>;
  run_network_test?(): Promise<NetworkTest>;
  get_app_patch_notes(): Promise<{
    versions: DuckyOSStorePatchNote[];
    cached: boolean;
    error?: string | null;
  }>;
  get_whats_new?(): Promise<WhatsNewStatus>;
  get_auto_update_status?(): Promise<AutoUpdateStatus>;
  report_update_ui?(state: UpdateUiReport): Promise<void>;
  apply_auto_update_now?(): Promise<{ ok: boolean; error?: string; waiting_for?: string[] }>;
  check_auto_update_now?(): Promise<AutoUpdateStatus>;
  mark_whats_new_seen?(version: string): Promise<{ ok: boolean; error?: string }>;
  get_install_info(): Promise<InstallInfo>;
  apply_update(): Promise<UpdaterResult>;
  get_update_progress(): Promise<UpdateProgress>;
  cancel_update(): Promise<{ ok: boolean }>;
  launch_uninstall(): Promise<UpdaterResult>;
  open_download_page(): Promise<void>;
  open_external_url(url: string): Promise<void>;
  /** Open WebView2 DevTools / Inspector (production-safe). */
  open_devtools?(): Promise<{ ok: boolean; error?: string }>;
  /** One line in Settings → Errors from the page (scrubbed like every log). */
  report_ui_error?(source: string, message: string): Promise<{ ok: boolean }>;
  /** Crash reports kept on this PC, newest first, with the exact text each one sends. */
  crash_reports?(): Promise<CrashReportsState>;
  crash_report_send?(reportId: string): Promise<{ ok: boolean; error?: string }>;
  crash_report_delete?(reportId: string): Promise<{ ok: boolean }>;
  /** Download a Google font once into AppData; `href` is its stylesheet on the local panel server. */
  cache_font?(family: string): Promise<{ ok: boolean; href?: string; error?: string }>;
  /** Persist ErrorBoundary crash details to AppData/ui_crashes.jsonl. */
  report_ui_crash?(payload: {
    label?: string;
    message?: string;
    stack?: string;
    componentStack?: string;
    appVersion?: string;
    pluginId?: string;
    surface?: string;
    faultKind?: string;
    faultAction?: string;
  }): Promise<{ ok: boolean; path?: string; error?: string }>;
  duckyos_get_status(): Promise<DuckyOSAccountStatus>;
  duckyos_login(base_url?: string): Promise<DuckyOSAccountStatus>;
  duckyos_cancel_login(): Promise<DuckyOSAccountStatus>;
  duckyos_list_pcs?(): Promise<{
    ok?: boolean;
    error?: string;
    devices?: Array<{ keyId?: string; name?: string; live?: boolean; last_seen?: number; mine?: boolean }>;
  }>;
  duckyos_revoke_pc?(key_id: string): Promise<DuckyOSAccountStatus & { ok?: boolean; error?: string }>;
  /** Your account's UEFN Duckies (`mine` = this one; `live` = reachable now). This PC's windows only. */
  ducky_link_list?(): Promise<{
    ok?: boolean;
    error?: string;
    devices?: Array<{ keyId?: string; name?: string; live?: boolean; last_seen?: number; mine?: boolean }>;
  }>;
  /** One allowlisted call (list_all_conversations, load_messages, send_message…) on another of your UEFN Duckies. */
  ducky_link_call?(to: string, method: string, args?: Record<string, unknown>): Promise<{ ok?: boolean; result?: unknown; error?: string }>;
  /** Open another of your UEFN Duckies in its own window here: its whole app, chats included (at `chat_id`). */
  ducky_link_open?(key_id: string, name?: string, chat_id?: string): Promise<{ ok?: boolean; error?: string }>;
  /** Chats made on this PC before signing in, for the signed-in account (none signed out). */
  list_local_chats?(): Promise<{ ok?: boolean; chats?: LocalChatRow[] }>;
  /** Move them into the signed-in account, each with what belongs to it; `null` = every one. */
  adopt_local_chats?(conv_ids?: string[] | null): Promise<{ ok?: boolean; error?: string; moved?: string[]; failed?: string[] }>;
  /** Delete them for good, each with what belongs to it. */
  delete_local_chats?(conv_ids: string[]): Promise<{ ok?: boolean; error?: string; deleted?: string[] }>;
  /** Your other UEFN Duckies' chats as copied here by sync (no rows). */
  ducky_sync_list?(): Promise<{ ok?: boolean; error?: string; duckies?: DuckySyncPeer[]; errors?: Record<string, string> }>;
  /** Answer the right-click menu over typed text: run WebView2's command (a spelling fix...) or -1 for none. */
  native_menu_pick?(token: string, command_id: number): Promise<{ ok?: boolean }>;
  /** Remove another UEFN Ducky: signs that PC out of the account and drops its copies here. */
  ducky_sync_forget?(key_id: string): Promise<{ ok?: boolean; error?: string; dropped?: number; revoke_error?: string }>;
  /** The read-only copy of one of another Ducky's chats. */
  ducky_sync_copy?(key_id: string, chat_id: string): Promise<{
    ok?: boolean;
    error?: string;
    title?: string;
    updated?: number;
    synced?: number;
    rows?: Array<{ id?: number | string; role?: string; text?: string }>;
  }>;
  /** Pull from your other UEFN Duckies now. */
  ducky_sync_now?(): Promise<{ ok?: boolean }>;
  /** Opens a path of the signed-in account's website. */
  duckyos_open_site?(path?: string): Promise<{ ok?: boolean; url?: string; error?: string }>;
  remote_status?(): Promise<RemoteAccessStatus>;
  remote_set_enabled?(enabled: boolean): Promise<RemoteAccessStatus>;
  remote_sign_out_all?(): Promise<RemoteAccessStatus>;
  /** PC window only: allow or deny a device waiting to pair. */
  remote_pair_decide?(viewer_id: string, allow: boolean): Promise<{ ok?: boolean; error?: string }>;
  remote_devices_list?(): Promise<{
    ok?: boolean;
    devices?: Array<{ id: string; label: string; added: number }>;
    pending?: Array<{ id: string; label: string; code: string }>;
    protection?: string;
  }>;
  remote_device_remove?(viewer_id: string): Promise<{ ok?: boolean }>;
  duckyos_store_catalog?(etag?: string): Promise<DuckyOSStoreCatalog>;
  duckyos_store_versions?(slug: string, latestVersion?: string): Promise<DuckyOSStoreVersions>;
  duckyos_store_download?(
    slug: string,
    version?: string,
    isUpdate?: boolean,
  ): Promise<DuckyOSStoreInstallResult>;
  starter_llm_onboard_pending?(): Promise<{
    ok?: boolean;
    pending?: boolean;
    grandfathered?: boolean;
    error?: string;
  }>;
  /** Finish the first-run setup: makes the welcome ducky (once per AppData). */
  finish_first_run_setup?(): Promise<{
    ok?: boolean;
    created?: boolean;
    id?: string;
    title?: string;
    error?: string;
  }>;
  /** Where a new user is: a setup step, or the first-run tour's step number. */
  save_first_run_progress?(step: string): Promise<{ ok?: boolean; error?: string }>;
  starter_setup_status?(): Promise<{
    ok?: boolean;
    /** The first-run setup is open: a fresh install's, until Finish. */
    pending_first_run?: boolean;
    /** The setup step a new user was on when Ducky closed (welcome, plugins, ai, defaults, rating). */
    setup_step?: string;
    /** Ducky closed during the first-run tour: its step (0-based) and the welcome ducky's chat. */
    first_run_tour?: { step?: number; chat_id?: string };
    gateway_ids?: string[];
    /** The first-run bundle, in install order, with what is on disk now. */
    plugins?: StarterPluginDto[];
    error?: string;
  }>;
  ensure_starter_llm_gateways?(force?: boolean, ids?: string[]): Promise<{
    ok?: boolean;
    first_run?: boolean;
    grandfathered?: boolean;
    installed?: string[];
    skipped?: string[];
    present?: string[];
    errors?: Array<{ slug: string; error: string; code: string }>;
    error?: string;
  }>;
}

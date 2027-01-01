import type { ChatMessage, FileEditData } from "../chat";
import type {
  ChangesetRevertResult,
  ChangesetRunDto,
  FileHistoryEntry,
  KnownProjectsListing,
  ProjectFileListing,
  ProjectFolderInspection,
  RecentProject,
  WorkspaceReplaceResult,
  WorkspaceRootEntry,
  WorkspaceSearchResult,
  WorkspaceSearchScope,
} from "../files";
import type { ProjectInfo } from "../projects";
import type { AppearanceDto, AppearanceProfileDto, PanelSettingsDto } from "../settings";
import type {
  TesterDevicesDto,
  TesterListTestsDto,
  TesterResultsDto,
  TesterRunDto,
  TesterSimulateDto,
  VerseDiagnosticsCacheDto,
  VerseDiagnosticsScanDto,
  VerseLspStatusDto,
  VerseWorkflowStatusDto,
} from "../verse";

/** A chat's messages, settings and appearance, project files, changesets, Verse and projects. */
export interface FilesApi {
  /** `limit`: only the newest rows (before `before_id`); without it the whole chat. */
  load_messages(conv_id: string, before_id?: number | null, limit?: number, full_results?: boolean): Promise<ChatMessage[]>;
  /** Every message the person sent, oldest first, under `load_messages`' row ids (text cut short). */
  load_chat_turns?(conv_id: string): Promise<{ id: number; text: string }[]>;
  /** The whole result of a tool row `load_messages` cut. */
  load_tool_result?(conv_id: string, row_id: number): Promise<{ ok: boolean; result?: string; error?: string }>;
  load_tool_file_edits?(conv_id: string, row_id: number): Promise<{ ok: boolean; fileEdits?: FileEditData[]; error?: string }>;
  get_settings(): Promise<PanelSettingsDto>;
  get_appearance(): Promise<AppearanceDto>;
  save_appearance(patch: AppearanceDto): Promise<string>;
  push_appearance_live(appearance: AppearanceDto): Promise<void>;
  save_appearance_profile(name: string): Promise<AppearanceProfileDto>;
  load_appearance_profile(profile_id: string): Promise<AppearanceDto>;
  /** Copy a user-picked audio file into AppData/sounds; returns stored filename. */
  import_sound_file?(): Promise<{ ok?: boolean; filename?: string; error?: string }>;
  rename_appearance_profile(profile_id: string, name: string): Promise<AppearanceProfileDto>;
  delete_appearance_profile(profile_id: string): Promise<string>;
  update_active_appearance_profile(): Promise<AppearanceProfileDto | null>;
  get_project_info(): Promise<ProjectInfo>;
  list_project_files(relative_path?: string): Promise<ProjectFileListing>;
  list_workspace_roots(): Promise<WorkspaceRootEntry[]>;
  list_project_file_paths(): Promise<{ path: string; name: string }[]>;
  search_workspace(
    query: string,
    scope?: WorkspaceSearchScope,
    case_sensitive?: boolean,
    whole_word?: boolean,
    max_results?: number,
  ): Promise<WorkspaceSearchResult>;
  replace_workspace(
    query: string,
    replacement: string,
    case_sensitive?: boolean,
    whole_word?: boolean,
  ): Promise<WorkspaceReplaceResult>;
  read_project_file(relative_path: string): Promise<{
    path: string;
    content: string;
    kind?: string;
    mime?: string;
    media_url?: string;
    media_base_url?: string;
    media_filename?: string;
    binary_preview?: string;
    size?: string;
  }>;
  classify_project_file?(relative_path: string): Promise<{
    kind: string;
    mime: string;
    editable: boolean;
    name: string;
  }>;
  project_file_media_url?(relative_path: string): Promise<{
    path: string;
    media_url: string;
    media_base_url?: string;
    media_filename?: string;
    mime: string;
    kind: string;
  }>;
  stat_project_file(relative_path: string): Promise<{ path: string; mtime_ns: number; size: number; exists: boolean }>;
  fingerprint_project_dirs(relative_paths: string[]): Promise<{ fingerprints: Record<string, string> }>;
  create_project_folder(parent_relative: string, name: string): Promise<{ path: string }>;
  copy_project_entry(source_relative: string, dest_parent_relative: string): Promise<{ path: string }>;
  move_project_entry(source_relative: string, dest_parent_relative: string): Promise<{ path: string }>;
  delete_project_entry(
    relative_path: string,
  ): Promise<{ path: string; trash_token?: string; name?: string }>;
  /** Ctrl+Z undo of a delete — restores the trashed file/folder to Content. */
  restore_trashed_entry(trash_token: string): Promise<{ path: string }>;
  rename_project_entry(source_relative: string, new_name: string): Promise<{ path: string }>;
  create_project_verse_file(parent_relative: string, name: string, content?: string): Promise<{ path: string }>;
  create_project_file(parent_relative: string, name: string, content?: string): Promise<{ path: string }>;
  /** Report the Content folder an external OS-file drag is over ("" = none), read by the native drop handler. */
  set_import_drop_target(dest_parent_relative: string): Promise<void>;
  /** Absolute paths queued from Open-with / CLI / second-instance handoff (consume once on mount). */
  consume_pending_open_files(): Promise<string[]>;
  /** uefn-ducky:// URLs queued from a browser protocol launch (consume once on mount). */
  consume_pending_deep_links(): Promise<string[]>;
  /** Copy files/folders from absolute OS paths into a Content folder (drop-to-import). */
  import_external_entries(
    dest_parent_relative: string,
    source_paths: string[],
  ): Promise<{ paths: string[]; errors: string[] }>;
  write_project_file(relative_path: string, content: string): Promise<{ path: string; bytes_written: number }>;
  record_external_file_change(
    relative_path: string,
    previous_content: string,
    new_content: string,
  ): Promise<{ ok: boolean; snapshotted?: boolean }>;
  list_file_history(relative_path: string): Promise<FileHistoryEntry[]>;
  read_file_history_entry(relative_path: string, entry_id: string): Promise<{ content: string; path: string; id: string }>;
  snapshot_file_history(relative_path: string, content: string): Promise<{ id: string; path: string }>;
  list_changesets?(
    conv_id?: string,
    group_id?: string,
    limit?: number,
    archived?: boolean,
  ): Promise<ChangesetRunDto[]>;
  get_changeset?(run_id: string): Promise<ChangesetRunDto>;
  get_changeset_entry_contents?(run_id: string, seq: number): Promise<{ path: string; before: string | null; after: string | null }>;
  revert_changeset_entry?(run_id: string, seq: number, force?: boolean, step?: boolean): Promise<ChangesetRevertResult>;
  revert_changeset?(run_id: string, force?: boolean, program?: string): Promise<ChangesetRevertResult>;
  archive_changesets?(
    conv_id?: string,
    group_id?: string,
    run_id?: string,
    archived?: boolean,
  ): Promise<{ updated: number }>;
  clear_changesets?(
    conv_id?: string,
    group_id?: string,
    run_id?: string,
    archived_only?: boolean,
  ): Promise<{ removed_runs: number; removed_blobs: number }>;
  /** Drop blocked/failed rows from a run. Applied writes cannot be deleted (they anchor revert). */
  delete_changeset_entries?(run_id: string, seqs: number[]): Promise<{ removed: number; kept: number }>;
  stop_verse_diagnostics_scan(project_root?: string): Promise<{ ok: boolean }>;
  report_open_tabs(window_id: string, tab_ids: string[]): Promise<void>;
  /** A plugin panel tab was shown, hidden or closed (agents are told when it is off screen). */
  report_plugin_panel?(window_id: string, tab_id: string, visible: boolean, open: boolean): Promise<void>;
  focus_tab(tab_id: string, requesting_window: string): Promise<{ ok: boolean; window_id: string }>;
  claim_tab(tab_id: string, window_id: string): Promise<void>;
  get_tab_owner(tab_id: string): Promise<string>;
  get_verse_lsp_status(client_id?: string): Promise<VerseLspStatusDto>;
  start_verse_lsp(project_root?: string, client_id?: string): Promise<VerseLspStatusDto>;
  stop_verse_lsp(client_id?: string): Promise<void>;
  load_verse_diagnostics_cache(project_root?: string): Promise<VerseDiagnosticsCacheDto>;
  save_verse_file_cache(
    relative_path: string,
    errors: number,
    warnings: number,
    items?: Array<{ line: number; column: number; message: string; severity: string }>,
    project_root?: string,
  ): Promise<{ ok: boolean; path?: string; error?: string }>;
  scan_verse_diagnostics(project_root?: string, full?: boolean): Promise<VerseDiagnosticsScanDto>;
  connect_verse_workflow(): Promise<VerseWorkflowStatusDto>;
  disconnect_verse_workflow(): Promise<VerseWorkflowStatusDto>;
  get_verse_workflow_status(): Promise<VerseWorkflowStatusDto>;
  compile_verse_project(): Promise<Record<string, unknown>>;
  push_verse_changes(verse_only?: boolean): Promise<Record<string, unknown>>;
  tester_list_devices(): Promise<TesterDevicesDto>;
  tester_simulate(device: string, event?: string, snapshot_json?: string): Promise<TesterSimulateDto>;
  tester_list_tests(): Promise<TesterListTestsDto>;
  tester_scaffold(overwrite?: boolean): Promise<{ ok: boolean; path?: string; created?: boolean; note?: string; error?: string }>;
  tester_run_tests(start_session?: boolean): Promise<TesterRunDto>;
  tester_results(last_n?: number, since_offset?: number): Promise<TesterResultsDto>;
  tester_create_chat(device_label?: string): Promise<{
    ok: boolean;
    conversation?: { id: string; title: string; ducky_style?: string };
    prompt?: string;
    device?: string;
    error?: string;
  }>;
  get_urc_status(project_root?: string): Promise<Record<string, unknown>>;
  urc_commit(message?: string, project_root?: string): Promise<Record<string, unknown>>;
  urc_push(project_root?: string): Promise<Record<string, unknown>>;
  is_verse_editor_enabled(): Promise<boolean>;
  open_project_file(relative_path: string): Promise<void>;
  open_asset_in_uefn?(
    relative_path: string,
  ): Promise<{ ok: boolean; error?: string; asset_path?: string; opened?: boolean | null }>;
  list_recent_projects(): Promise<RecentProject[]>;
  list_known_projects(rescan?: boolean): Promise<KnownProjectsListing>;
  /** Live @ / / and search rows plugins list (`contributes.chat.reference_sources`). */
  list_plugin_references?(): Promise<{
    refs?: Array<{ trigger: "@" | "/"; id: string; label: string; group: string; href: string; description?: string; icon_url?: string; plugin_id: string }>;
    /** Push types after which the menu asks the plugins again (`refresh_on`). */
    events?: string[];
  }>;
  inspect_project_folder(path: string): Promise<ProjectFolderInspection>;
  set_project_root(path: string): Promise<ProjectInfo>;
  delete_recent_project(path: string): Promise<ProjectInfo>;
  get_key_status(): Promise<Record<string, boolean>>;
  has_any_api_key(): Promise<boolean>;
}

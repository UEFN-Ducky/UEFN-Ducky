import type {
  ChatPermissionModeId,
  ChatPermissionsDto,
  DuckyCatalogDto,
  DuckyDto,
  GatewayAccountDto,
  GatewayAccountResult,
  GatewayAccountStatusDto,
  SavedAgentPermissionDto,
  UsageWindowDto,
  VerseTemplateDto,
} from "../app";
import type { FolderDto, SidebarLayoutPatch } from "../chat";
import type { PanelPushEvent } from "../events";
import type { LaneCheckResult, LaneSetDto } from "../files";
import type { AgentProfileDto, AgentProfileEditorCatalogDto, AgentProfileListDto, DuckyConfigDto } from "../skills";
import type { UefnPluginContributionsDto, UefnPluginDto } from "../store";
import type { GroupMemberDto } from "../tabs";
import type {
  AutomationDto,
  AutomationGraphDto,
  AutomationGraphNodeDto,
  AutomationNodeDto,
  AutomationRunDto,
  AutomationSummaryDto,
  AutomationTemplateDto,
  CodeCheckDto,
  CodeTestResultDto,
  FileRefDto,
  MediaMakerDto,
  WorkflowBundleDto,
  WorkflowCodeApiDto,
  WorkflowFolderCopyDto,
  WorkflowNodeCodeDto,
  WorkflowOwnersDto,
  WorkflowTemplateUseDto,
} from "../workflows";

/** Plugins, workflows, chats and groups in the sidebar, ducky profiles and gateway accounts. */
export interface LibraryApi {
  list_uefn_plugins?(): Promise<{ ok?: boolean; error?: string; plugins?: UefnPluginDto[] }>;
  /** `icons[plugin_id]`: a plugin's icon, sent once instead of on each of its nodes. */
  list_workflow_nodes?(): Promise<{ ok?: boolean; nodes?: AutomationNodeDto[]; icons?: Record<string, string> }>;
  list_generated_images?(): Promise<{
    ok?: boolean;
    images?: Array<{ name: string; media_url?: string; prompt?: string; gateway?: string; model?: string }>;
  }>;
  list_workflow_templates?(): Promise<{ ok?: boolean; templates?: AutomationTemplateDto[] }>;
  save_workflow_template?(
    name: string,
    description?: string,
    icon?: string,
    graph_json?: string,
    template_id?: string,
    category?: string,
    /** With ``folder``: keep that folder of ``owner`` (nested folders, every workflow) as a folder template. */
    owner?: string,
    folder?: string,
  ): Promise<{ ok?: boolean; error?: string; template?: AutomationTemplateDto }>;
  delete_workflow_template?(template_id: string): Promise<{ ok?: boolean; error?: string }>;
  use_workflow_template?(template_id: string, owner?: string, parent_path?: string, name?: string): Promise<WorkflowTemplateUseDto>;
  list_workflow_versions?(workflowId: string): Promise<{ ok?: boolean; versions?: { id: string; name: string; saved_at: number; node_count: number; note?: string }[]; error?: string }>;
  get_workflow_version?(workflowId: string, versionId: string): Promise<{ ok?: boolean; workflow?: AutomationDto; error?: string }>;
  list_workflows?(): Promise<{ ok?: boolean; workflows?: AutomationSummaryDto[] }>;
  workflow_owners?(refresh?: boolean): Promise<WorkflowOwnersDto>;
  workflow_sync?(force?: boolean, space_id?: string, upload?: boolean): Promise<{ ok?: boolean; started?: boolean; error?: string }>;
  import_local_workflows?(): Promise<{ ok?: boolean; moved?: number; error?: string }>;
  get_workflow?(workflow_id: string): Promise<{ ok?: boolean; error?: string; workflow?: AutomationDto }>;
  /** base_updated: the `updated` of the copy the editor changed; a newer stored one is
   *  kept and comes back with conflict: true instead of being overwritten. */
  save_workflow?(doc: Partial<AutomationDto> & { graph?: AutomationGraphDto; base_updated?: number }, owner?: string): Promise<{
    ok?: boolean;
    error?: string;
    conflict?: boolean;
    workflow?: AutomationDto;
  }>;
  copy_workflow?(workflow_id: string, owner: string, move?: boolean): Promise<{ ok?: boolean; error?: string; workflow?: AutomationDto }>;
  clear_workflow_runs?(workflow_id: string): Promise<{ ok?: boolean; error?: string }>;
  set_workflow_run_here?(workflow_id: string, on: boolean): Promise<{ ok?: boolean; error?: string; workflow?: AutomationDto }>;
  set_workflow_folder?(workflow_id: string, folder: string): Promise<{ ok?: boolean; error?: string; workflow?: AutomationDto }>;
  /** Rename or move a folder; its parent as new_path deletes it and keeps the workflows. */
  move_workflow_folder?(owner: string, path: string, new_path: string): Promise<{ ok?: boolean; error?: string; moved?: number }>;
  /** Make a folder that holds nothing yet; returns the owner's folders. */
  add_workflow_folder?(owner: string, path: string): Promise<{ ok?: boolean; error?: string; folders?: string[] }>;
  export_workflow_folder?(owner: string, path: string): Promise<{ ok?: boolean; error?: string; bundle?: WorkflowBundleDto }>;
  import_workflow_bundle?(bundle: WorkflowBundleDto, owner?: string, parent_path?: string, name?: string): Promise<WorkflowFolderCopyDto>;
  /** Copy (new ids, calls re-pointed) or move (same ids) a whole folder tree to Local or a shared space. */
  copy_workflow_folder?(owner_from: string, path: string, owner_to: string, parent_path?: string, move?: boolean): Promise<WorkflowFolderCopyDto>;
  delete_workflow?(workflow_id: string): Promise<{ ok?: boolean; error?: string }>;
  /** Stop button: ends every run of this workflow on this PC now. */
  stop_workflow?(workflow_id: string, run_id?: string): Promise<{ ok?: boolean; stopped?: boolean; error?: string }>;
  dismiss_workflow_run?(chat_id: string, run_id: string): Promise<{ ok?: boolean; error?: string }>;
  workflow_run_snapshot?(): Promise<{ ok?: boolean; events?: PanelPushEvent[]; dismissed?: { chat_id: string; run_id: string }[] }>;
  /** The Workflows editor's grid, snap, tool, panel sizes and zoom, kept on disk. */
  workflow_editor_prefs?(): Promise<{ ok?: boolean; prefs?: Record<string, unknown> }>;
  set_workflow_editor_prefs?(prefs: Record<string, unknown>): Promise<{ ok?: boolean; prefs?: Record<string, unknown> }>;
  /** Input nodes: pick files on this PC (accept = image | audio | video | mesh | pdf | svg | any). */
  pick_workflow_files?(accept: string, multiple: boolean): Promise<{ ok?: boolean; files?: FileRefDto[]; error?: string }>;
  /** Real paths of files just dropped from Explorer onto a plugin panel, handed out once. */
  consume_dropped_file_paths?(names: string[]): Promise<{ ok?: boolean; files?: FileRefDto[] }>;
  /** Save file nodes: the Windows folder picker. */
  pick_workflow_folder?(): Promise<{ ok?: boolean; folder?: string; error?: string }>;
  /** Run one node now; what feeds it is reused from the last run. */
  /** approveSpend: the person pressed play, so paid steps this run needs may spend. */
  run_workflow_node?(workflowId: string, nodeId: string, approveSpend?: boolean): Promise<AutomationRunDto>;
  /** A Preview's "Use this": run the steps that take what it shows, with that value. */
  keep_workflow_preview?(workflowId: string, nodeId: string): Promise<AutomationRunDto>;
  /** '' when an If / Expression condition parses, else what is wrong. */
  check_workflow_expression?(expression: string): Promise<{ ok?: boolean; error?: string }>;
  /** Custom code: the JavaScript a node runs (a built-in's generated from the settings of `node`,
   *  the editor's draft of it, else its saved ones). */
  get_workflow_node_code?(workflowId: string, nodeId: string, node?: AutomationGraphNodeDto | null): Promise<WorkflowNodeCodeDto>;
  /** Custom code: parse the declaration and check the code without saving it. */
  check_workflow_node_code?(code: string): Promise<CodeCheckDto>;
  /** Custom code: run one node's code (the unsaved draft when `code` is given) without saving;
   *  a dry run records its tool and built-in calls instead of making them. */
  test_workflow_node?(
    workflowId: string,
    nodeId: string,
    code?: string | null,
    inputs?: Record<string, unknown> | null,
    settings?: Record<string, unknown> | null,
    dryRun?: boolean,
  ): Promise<CodeTestResultDto>;
  /** Custom code: a person read this code, so it may run unattended on this PC. */
  approve_workflow_node_code?(workflowId: string, nodeId: string, codeSha: string): Promise<{ ok?: boolean; error?: string }>;
  /** Custom code: the `ducky` object's types (module "ducky") and typed args for the named tools. */
  workflow_code_api?(tools?: string[] | null): Promise<WorkflowCodeApiDto>;
  run_workflow?(
    workflow_id: string,
    prompt?: string,
    files?: unknown[],
    caller_conv_id?: string,
    payload?: Record<string, unknown>,
    trigger_id?: string,
    starter_id?: string,
  ): Promise<AutomationRunDto>;
  emit_workflow_trigger?(
    trigger_id: string,
    payload?: Record<string, unknown>,
  ): Promise<{ ok?: boolean; error?: string; trigger_id?: string; runs?: AutomationRunDto[] }>;
  get_uefn_plugin_contributions?(): Promise<UefnPluginContributionsDto>;
  set_uefn_plugin_enabled?(
    plugin_id: string,
    enabled: boolean,
    trust_local?: boolean,
  ): Promise<{ ok?: boolean; error?: string; needs_trust?: boolean; enabled?: boolean }>;
  /** Standalone Store/user skill packs — global deny-list toggle (Settings → Store). */
  set_skill_pack_enabled?(
    pack_id: string,
    enabled: boolean,
  ): Promise<{ ok?: boolean; error?: string; enabled?: boolean; pack_id?: string }>;
  get_uefn_plugin_secret_labels?(
    plugin_id: string,
  ): Promise<{ ok?: boolean; error?: string; secret_keys?: string[]; labels?: string[] }>;
  uninstall_uefn_plugin?(
    plugin_id: string,
    erase_data?: boolean,
  ): Promise<{ ok?: boolean; error?: string; erase_data?: boolean }>;
  install_uefn_plugin_bytes?(b64: string, source?: string): Promise<{ ok?: boolean; error?: string; id?: string }>;
  open_uefn_plugins_folder?(): Promise<void>;
  window_spotlight_replay(args: Record<string, unknown>): Promise<{ ok?: boolean; error?: string; shown?: boolean }>;
  /** The glow around this window's monitor; `drawn` is false where the app can't (Mac, Linux). */
  screen_glow?(on: boolean): Promise<{ ok?: boolean; drawn?: boolean }>;
  snip_screen?(conv_id?: string): Promise<{
    ok?: boolean;
    reason?: string;
    error?: string;
    data_base64?: string;
    mime?: string;
    width?: number;
    height?: number;
    name?: string;
    /** UEFN project Saved/DuckyCaptures path (use this for file work). */
    path?: string;
    /** AppData panel snips path — preview-only; agents should not rely on it. */
    capture_path?: string;
  }>;
  hide_window(): Promise<void>;
  list_folders(all_projects?: boolean): Promise<FolderDto[]>;
  list_conversations(folder_id: string): Promise<{ id: string; title: string; sort_order: number; updated?: number; ducky_style?: string; ducky_name?: string; ducky_personality?: string; tts_voice?: string; tts_speed?: number; file_path?: string; model?: string; provider?: string; coding_agent?: string; thinking_effort?: string; terminal_session_id?: string; folder_id?: string; parent_conv_id?: string; is_group?: boolean; is_subagent?: boolean; group_members?: GroupMemberDto[]; tool_call_count?: number; file_count?: number; context_tokens?: number }[]>;
  list_all_conversations(all_projects?: boolean): Promise<{ id: string; title: string; sort_order: number; updated?: number; ducky_style?: string; ducky_name?: string; profile_id?: string; ducky_personality?: string; tts_voice?: string; tts_speed?: number; file_path?: string; model?: string; provider?: string; coding_agent?: string; thinking_effort?: string; terminal_session_id?: string; folder_id?: string; parent_conv_id?: string; is_group?: boolean; is_subagent?: boolean; group_members?: GroupMemberDto[]; tool_call_count?: number; file_count?: number; context_tokens?: number; project_slug?: string; project_name?: string }[]>;
  list_conversations_for_file(file_path: string): Promise<{ id: string; title: string; sort_order: number; updated?: number; ducky_style?: string; ducky_name?: string; ducky_personality?: string; tts_voice?: string; tts_speed?: number; file_path?: string; model?: string; provider?: string; coding_agent?: string; thinking_effort?: string; terminal_session_id?: string; folder_id?: string; parent_conv_id?: string; is_group?: boolean; is_subagent?: boolean; group_members?: GroupMemberDto[]; tool_call_count?: number; file_count?: number; context_tokens?: number }[]>;
  apply_sidebar_layout(patch: SidebarLayoutPatch): Promise<void>;
  create_folder(name: string, parent_id?: string): Promise<{ id: string; name: string }>;
  rename_folder(folder_id: string, name: string): Promise<void>;
  /** Resolves to the group hub chat ids moved to Archive. archiveMembers also archives duckies. */
  delete_folder(folder_id: string, archiveMembers?: boolean): Promise<string[]>;
  create_conversation(
    folder_id: string,
    ducky_style?: string,
    file_path?: string,
    config?: DuckyConfigDto,
  ): Promise<{ id: string; title: string; ducky_style?: string; ducky_name?: string; ducky_personality?: string; file_path?: string; model?: string; provider?: string; coding_agent?: string }>;
  apply_ducky_config(conv_id: string, config: DuckyConfigDto): Promise<{ ok: boolean; error?: string }>;
  group_create?(name?: string, folder_id?: string, open_tab?: boolean, project_slug?: string): Promise<{ ok?: boolean; id?: string; title?: string; is_group?: boolean; leader_conv_id?: string; group_members?: GroupMemberDto[]; folder_id?: string; error?: string }>;
  group_invite?(
    group_id: string,
    profile_id: string,
    model?: string,
  ): Promise<{ ok?: boolean; member?: GroupMemberDto; group_members?: GroupMemberDto[]; leader_conv_id?: string; error?: string }>;
  group_set_leader?(
    group_id: string,
    member_conv_id: string,
  ): Promise<{ ok?: boolean; leader_conv_id?: string; group_members?: GroupMemberDto[]; error?: string }>;
  group_set_member_model?(
    group_id: string,
    member_conv_id: string,
    model?: string,
  ): Promise<{ ok?: boolean; group_members?: GroupMemberDto[]; error?: string }>;
  group_set_member_lane?(
    group_id: string,
    member_conv_id: string,
    write_allowed: string[] | null,
    force?: boolean,
  ): Promise<{ ok?: boolean; group_members?: GroupMemberDto[]; warnings?: string[]; lanes?: LaneSetDto; error?: string }>;
  group_get_lanes?(group_id: string): Promise<{ ok?: boolean; error?: string } & Partial<LaneSetDto>>;
  group_check_lane?(group_id: string, member_conv_id: string, write_allowed: string[] | null): Promise<LaneCheckResult>;
  group_remove?(group_id: string, member_conv_id: string): Promise<{ ok?: boolean; group_members?: GroupMemberDto[]; leader_conv_id?: string; error?: string }>;
  group_members?(group_id: string): Promise<{ ok?: boolean; is_group?: boolean; leader_conv_id?: string; members?: GroupMemberDto[]; error?: string }>;
  /** Mute or unmute a chat or a group hub; only the flag, the agent keeps running. */
  set_muted?(conv_id: string, muted: boolean): Promise<{ ok?: boolean; id?: string; muted?: boolean; is_group?: boolean; error?: string }>;
  /** Stop every running member of this group and its nested groups. */
  group_stop?(group_id: string): Promise<{ ok?: boolean; stopped?: number; groups?: number; stopped_ids?: string[]; error?: string }>;
  group_add_member?(
    group_id: string,
    conv_id: string,
    as_leader?: boolean,
  ): Promise<{ ok?: boolean; leader_conv_id?: string; group_members?: GroupMemberDto[]; error?: string }>;
  list_agent_profiles(): Promise<AgentProfileListDto>;
  archive_agent_profile?(profile_id: string): Promise<{ ok: boolean; profile?: AgentProfileDto }>;
  unarchive_agent_profile?(profile_id: string): Promise<{ ok: boolean; profile?: AgentProfileDto }>;
  save_agent_profile(profile: AgentProfileDto): Promise<{ ok: boolean; profile: AgentProfileDto }>;
  save_agent_profile_override(bundled_id: string, patch: Partial<AgentProfileDto>): Promise<{ ok: boolean; profile: AgentProfileDto }>;
  delete_agent_profile(profile_id: string): Promise<{ ok: boolean }>;
  duplicate_agent_profile(profile_id: string): Promise<{ ok: boolean; profile: AgentProfileDto }>;
  get_agent_profile_editor_catalog(): Promise<AgentProfileEditorCatalogDto>;
  set_conversation_ducky_style(conv_id: string, ducky_style: string, ducky_personality?: string): Promise<void>;
  list_ducky_catalog(): Promise<DuckyCatalogDto>;
  upload_custom_ducky(filename: string, png_base64: string): Promise<DuckyDto>;
  delete_custom_ducky(style_id: string): Promise<{ ok: boolean }>;
  open_custom_duckies_folder(): Promise<void>;
  list_custom_verse_templates(): Promise<VerseTemplateDto[]>;
  get_custom_verse_template?(template_id: string): Promise<VerseTemplateDto | null>;
  save_custom_verse_template(
    name: string,
    icon: string,
    content?: string,
    template_id?: string,
    folder?: string,
    files_json?: string,
  ): Promise<VerseTemplateDto>;
  delete_custom_verse_template(template_id: string): Promise<{ ok: boolean }>;
  rename_conversation(conv_id: string, title: string): Promise<void>;
  set_agent_allow_everything?(conv_id: string, on: boolean): Promise<{ ok: boolean; on: boolean; own: boolean; from_title?: string }>;
  get_agent_permissions?(conv_id: string, agent?: string): Promise<ChatPermissionsDto>;
  set_agent_permission_mode?(conv_id: string, mode: ChatPermissionModeId, agent?: string): Promise<ChatPermissionsDto>;
  remove_agent_permission_rule?(conv_id: string, rule: string, agent?: string): Promise<ChatPermissionsDto>;
  clear_agent_permission_rules?(conv_id: string, agent?: string): Promise<ChatPermissionsDto>;
  update_agent_plugin?(conv_id: string, agent?: string): Promise<ChatPermissionsDto>;
  list_saved_agent_permissions(): Promise<SavedAgentPermissionDto[]>;
  revoke_saved_agent_permission(conv_id: string, rule: string): Promise<{ ok: boolean }>;
  list_gateway_accounts?(provider: string): Promise<
    GatewayAccountResult<{ accounts: GatewayAccountDto[]; auto_switch: boolean; /** Account for new chats. */ default?: string }>
  >;
  gateway_account_usage?(
    provider: string,
    account: string,
    refresh?: boolean,
  ): Promise<GatewayAccountResult<{ windows?: UsageWindowDto[]; notice?: string }>>;
  /** This chat runs as ``account`` from now on ("" = follow the default). */
  set_chat_account?(conv_id: string, provider: string, account: string): Promise<GatewayAccountResult>;
  get_chat_account?(
    conv_id: string,
    provider: string,
  ): Promise<GatewayAccountResult<{ account: string; label: string; follows_default: boolean }>>;
  add_gateway_account?(provider: string, label: string, kind: "key" | "login"): Promise<GatewayAccountResult<{ id: string }>>;
  rename_gateway_account?(provider: string, account: string, label: string): Promise<GatewayAccountResult>;
  remove_gateway_account?(provider: string, account: string): Promise<GatewayAccountResult>;
  reorder_gateway_accounts?(provider: string, ids: string[]): Promise<GatewayAccountResult>;
  set_gateway_account?(provider: string, account: string): Promise<GatewayAccountResult>;
  /** key "" keeps the saved key; base_url "" clears it, left out keeps it. */
  set_gateway_account_key?(provider: string, account: string, key: string, base_url?: string): Promise<GatewayAccountResult>;
  set_gateway_auto_switch?(provider: string, on: boolean): Promise<GatewayAccountResult>;
  login_gateway_account?(provider: string, account: string, conv_id?: string): Promise<GatewayAccountResult<{ session_id?: string; waiting?: boolean; message?: string; code_modal?: boolean }>>;
  logout_gateway_account?(provider: string, account: string): Promise<GatewayAccountResult>;
  gateway_account_status?(provider: string, account: string): Promise<GatewayAccountResult<{ status: GatewayAccountStatusDto }>>;
  /** The plugins turned on here that make videos or music, for Settings → LLMs → Default models. */
  list_media_makers?(): Promise<{ ok: boolean; makers: Partial<Record<"video" | "music", MediaMakerDto[]>>; error?: string }>;
  move_conversation(conv_id: string, folder_id: string): Promise<void>;
  move_chats_to_project?(
    conv_ids: string[],
    folder_ids: string[],
    target_slug: string,
    folder_id?: string,
  ): Promise<void>;
  /** keepInside: only this group goes; what was in it stays, on its own. */
  delete_conversation(conv_id: string, keepInside?: boolean): Promise<void>;
}

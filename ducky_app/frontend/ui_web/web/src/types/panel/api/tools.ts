import type { MemoryUseAnswer } from "../appData";
import type {
  McpCatalogDto,
  McpConnectionValueSave,
  McpDiagnosticsDto,
  McpPluginDto,
  McpPluginListDto,
  McpPluginTestResultDto,
  McpServerConnectionDto,
} from "../mcp";
import type {
  SkillDeleteResultDto,
  SkillNodePatchDto,
  SkillPackExportResultDto,
  SkillPackFilesDto,
  SkillPackGraphDto,
  SkillPackImportResultDto,
  SkillPackManifestPatchDto,
  SkillSaveResultDto,
  SubskillDraftResultDto,
} from "../skills";

/** Skill packs, MCP servers, terminals and Ducky's own health. */
export interface ToolsApi {
  /** Dispatch a plugin panel RPC registered via ``api.register_panel_rpc``. */
  plugin_call?(
    plugin_id: string,
    method: string,
    params?: Record<string, unknown>,
  ): Promise<Record<string, unknown>>;
  draft_subskill(
    pack_id: string,
    label: string,
    description: string,
    model: string,
    provider?: string,
  ): Promise<SubskillDraftResultDto>;
  create_subskill(
    pack_id: string,
    subskill_id: string,
    label: string,
    description?: string,
    parent_id?: string,
    load_condition?: string,
  ): Promise<{ ok: boolean; path: string; subskill_id: string }>;
  delete_skill_pack(pack_id: string): Promise<SkillDeleteResultDto>;
  delete_subskill(pack_id: string, subskill_id: string): Promise<{ ok: boolean; error?: string }>;
  reset_skill_pack(pack_id: string): Promise<SkillSaveResultDto>;
  get_skill_pack_graph(pack_id: string): Promise<SkillPackGraphDto>;
  get_skill_pack_files?(pack_id: string): Promise<SkillPackFilesDto>;
  save_skill_node(
    pack_id: string,
    node_id: string,
    patch: SkillNodePatchDto,
  ): Promise<{ ok: boolean; path?: string; node_id?: string; error?: string }>;
  save_pack_manifest?(
    pack_id: string,
    patch: SkillPackManifestPatchDto,
  ): Promise<{ ok: boolean; path?: string; pack_id?: string; error?: string }>;
  save_skill_layout(
    pack_id: string,
    layout: Record<string, { x: number; y: number }>,
  ): Promise<{ ok: boolean; path?: string; error?: string }>;
  create_skill_node(
    pack_id: string,
    subskill_id: string,
    label: string,
    description?: string,
    parent_id?: string,
    load_condition?: string,
  ): Promise<{ ok: boolean; path: string; subskill_id: string }>;
  export_skill_pack(pack_id: string): Promise<SkillPackExportResultDto>;
  prompt_save_skill_pack_export(
    filename: string,
    data_base64: string,
  ): Promise<SkillPackExportResultDto>;
  import_skill_pack(pack_id?: string, replace?: boolean): Promise<SkillPackImportResultDto>;
  import_skill_pack_bytes(
    filename: string,
    data_base64: string,
    pack_id?: string,
    replace?: boolean,
  ): Promise<SkillPackImportResultDto>;
  get_mcp_tools_catalog(): Promise<McpCatalogDto>;
  get_mcp_server_tools?(server_id: string): Promise<McpCatalogDto & { ok?: boolean; error?: string }>;
  get_mcp_diagnostics?(server_id: string, mode: "agent" | "ask" | "plan"): Promise<McpDiagnosticsDto>;
  /** Host tools a workflow Call tool node can run — no nested MCP connections. */
  get_workflow_tools_catalog?: () => Promise<McpCatalogDto>;
  list_mcp_plugins(): Promise<McpPluginListDto>;
  list_mcp_servers?: () => Promise<McpPluginListDto>;
  set_mcp_plugin_enabled(
    plugin_id: string,
    enabled: boolean,
  ): Promise<{
    ok: boolean;
    plugin_id?: string;
    enabled?: boolean;
    error?: string;
    needs_trust?: boolean;
    enabled_mcp_plugins?: string[];
    enabled_uefn_plugins?: string[];
    disabled_builtin_toolsets?: string[];
  }>;
  set_mcp_server_enabled?: (
    server_id: string,
    enabled: boolean,
  ) => Promise<{
    ok: boolean;
    plugin_id?: string;
    server_id?: string;
    enabled?: boolean;
    error?: string;
    needs_trust?: boolean;
  }>;
  test_mcp_plugin(plugin_id: string): Promise<McpPluginTestResultDto>;
  get_mcp_server_connection?(serverId: string): Promise<McpServerConnectionDto>;
  save_mcp_server_connection?(serverId: string, transport: string, url: string, command: string, args: string[], values: McpConnectionValueSave[]): Promise<McpServerConnectionDto>;
  test_mcp_server?: (server_id: string) => Promise<McpPluginTestResultDto>;
  create_mcp_plugin(
    plugin_id: string,
    label: string,
    description?: string,
    command?: string,
    args?: string[],
    env?: Record<string, string>,
    tool_prefix?: string,
    intents?: string[],
    transport?: string,
    url?: string,
    headers?: Record<string, string>,
  ): Promise<{ ok: boolean; path: string; plugin_id: string }>;
  create_mcp_server?: (
    server_id: string,
    label: string,
    description?: string,
    command?: string,
    args?: string[],
    env?: Record<string, string>,
    tool_prefix?: string,
    intents?: string[],
    transport?: string,
    url?: string,
    headers?: Record<string, string>,
  ) => Promise<{ ok: boolean; path: string; plugin_id: string; server_id?: string }>;
  delete_mcp_plugin(plugin_id: string): Promise<{ ok: boolean }>;
  delete_mcp_server?: (server_id: string) => Promise<{ ok: boolean }>;
  get_mcp_config?: () => Promise<{ ok: boolean; path?: string; text?: string; error?: string }>;
  set_mcp_config?: (text: string) => Promise<{ ok: boolean; path?: string; error?: string }>;
  open_mcp_plugins_folder(): Promise<void>;
  get_chat_mcp_plugins(
    conv_id: string,
  ): Promise<{ ok: boolean; error?: string; override?: string[] | null; plugins?: McpPluginDto[] }>;
  terminal_spawn(shell?: string, cwd?: string, title?: string): Promise<Record<string, unknown>>;
  terminal_kill(session_id: string): Promise<Record<string, unknown>>;
  terminal_busy(session_id: string): Promise<{ ok: boolean; busy?: boolean; running?: boolean; error?: string }>;
  terminal_busy_many(session_ids: string[]): Promise<{
    ok: boolean;
    states: Record<string, { ok: boolean; busy?: boolean; running?: boolean; error?: string }>;
  }>;
  terminal_list(): Promise<{ sessions: Record<string, unknown>[] }>;
  terminal_resize(session_id: string, cols: number, rows: number): Promise<Record<string, unknown>>;
  terminal_request_command(
    session_id: string,
    command: string,
    source?: string,
    conv_id?: string,
  ): Promise<Record<string, unknown>>;
  /** scope: once, always (this command in the chat that asked) or all (everything in it). */
  terminal_approve_command(
    request_id: string,
    scope?: "once" | "always" | "all",
    answered_in?: string,
  ): Promise<Record<string, unknown>>;
  /** Agent commands still waiting for an answer (cards to show again after a reload). */
  terminal_pending_commands?(): Promise<Array<Record<string, unknown>>>;
  terminal_reject_command(request_id: string, reason?: string): Promise<Record<string, unknown>>;
  terminal_read_output(session_id: string, max_chars?: number): Promise<Record<string, unknown>>;
  exit_all(): Promise<boolean>;
  /** "memory": only who uses the memory, a cheap look. */
  ducky_health_snapshot?(detail?: boolean | "memory"): Promise<{ ok: boolean; memory?: MemoryUseAnswer | null }>;
  /** `stop_chat` (target = the chat): its programs and terminals; the turn is `cancel_agent`'s. */
  ducky_self_care_run?(action: string, target?: string): Promise<{ ok: boolean; error?: string }>;
}

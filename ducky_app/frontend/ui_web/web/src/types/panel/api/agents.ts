import type { AgentEvent, CodingAgentDto } from "../agents";
import type { AgentMode } from "../app";
import type { MessageAttachmentDto, QuickHelperDto, SendReply } from "../chat";
import type { DiscordBotDto, DiscordChannelDto, DiscordMemberGroupDto } from "../events";
import type {
  ChatPlan,
  MemoryEntry,
  MemoryEntryMeta,
  PlanListItem,
  PlanNode,
  PlanNodeKind,
  PlanOutlineRow,
  PlanProgress,
  PlanTemplateListItem,
  PlanTodoStatus,
} from "../plans";
import type { ChatContextMemoryDto, MemorySettingsDto, PanelSettingsDto } from "../settings";
import type { ContextControlResult, ContextUsage, DuckyUsageReport, ProviderUsageReport, SessionFile } from "../usage";

/** Discord, coding agents and models, plans, memory, sending a message and the running turn. */
export interface AgentsApi {
  discord_list_bots(): Promise<{
    ok: boolean;
    bots?: DiscordBotDto[];
    error?: string;
    plugin_disabled?: boolean;
  }>;
  discord_list_channels(
    bot_id?: string,
  ): Promise<{ ok: boolean; bot_id?: string; channels?: DiscordChannelDto[]; error?: string }>;
  discord_list_members(bot_id?: string): Promise<{
    ok: boolean;
    guild_id?: string;
    bot_id?: string;
    groups?: DiscordMemberGroupDto[];
    ready?: boolean;
    error?: string;
  }>;
  save_agent_settings(
    patch: Partial<
      PanelSettingsDto & { keys?: Record<string, string>; discord_name?: string; discord_allowed_ids?: string }
    >,
  ): Promise<string>;
  /** Anonymous usage stats from the UI: a tab opened or a setup step (names outside that list are refused). */
  usage_track?(name: string, props?: Record<string, string | number | boolean>): Promise<boolean>;
  test_key(provider: string, key?: string): Promise<{ ok: boolean; detail: string }>;
  list_coding_agents(): Promise<{ agents: CodingAgentDto[]; checking?: boolean }>;
  set_conversation_coding_agent(
    conv_id: string,
    coding_agent: string,
    model?: string,
    provider?: string,
  ): Promise<{ ok: boolean; coding_agent?: string; model?: string; provider?: string; error?: string }>;
  /** A Ducky chat with no model takes the Default Model (agent and model), as a new chat does,
   * else Ducky AI. With neither, error says so and held counts waiting messages. */
  adopt_default_model?(
    conv_id: string,
    keep_agent?: boolean,
  ): Promise<{
    ok: boolean;
    coding_agent?: string;
    model?: string;
    provider?: string;
    held?: number;
    error?: string;
  }>;
  /** The composer picked a model: save it and run the messages that waited for one. */
  run_held_messages?(conv_id: string, model: string, coding_agent?: string): Promise<{ ok: boolean; ran?: number; error?: string }>;
  /** Messages this chat keeps until a model is picked. */
  held_for_model?(conv_id: string): Promise<{ ok: boolean; held: number }>;
  set_conversation_thinking_effort(
    conv_id: string,
    effort: string,
  ): Promise<{ ok: boolean; thinking_effort?: string; error?: string }>;
  detect_coding_agent_cli(agent_id: string): Promise<Record<string, unknown>>;
  coding_agent_login(
    agent_id: string,
  ): Promise<{
    ok: boolean;
    logged_in?: boolean;
    needs_login?: boolean;
    message?: string;
    error?: string;
    auth_url?: string;
    /** "code_modal": paste back the code the link shows. "device_code": type `user_code`
     *  at the link (any device). "browser": sign in at the link in a browser on the PC. */
    login_ui?: string;
    user_code?: string;
    terminal_session_id?: string;
  }>;
  coding_agent_login_submit(
    agent_id: string,
    code: string,
  ): Promise<{
    ok: boolean;
    logged_in?: boolean;
    message?: string;
    error?: string;
    auth_url?: string;
    restarted?: boolean;
  }>;
  coding_agent_login_status(
    agent_id: string,
  ): Promise<{
    ok: boolean;
    logged_in?: boolean;
    auth_url?: string;
    error?: string;
    login_ui?: string;
    user_code?: string;
    terminal_session_id?: string;
    session_alive?: boolean;
  }>;
  coding_agent_login_cancel(
    agent_id: string,
  ): Promise<{ ok: boolean; cancelled?: boolean; error?: string }>;
  coding_agent_logout(
    agent_id: string,
  ): Promise<{ ok: boolean; logged_in?: boolean; message?: string; error?: string }>;
  list_tasks(): Promise<{ tasks: Record<string, unknown>[] }>;
  create_task(title: string, goal?: string, conv_ids?: string[]): Promise<Record<string, unknown>>;
  get_plan(
    chat_id: string,
    project_root?: string | null,
  ): Promise<{
    ok: boolean;
    error?: string;
    plan: ChatPlan | null;
    progress: PlanProgress;
    outline?: PlanOutlineRow[];
  }>;
  list_plans(): Promise<{ ok: boolean; plans: PlanListItem[] }>;
  list_plan_templates?(): Promise<{ ok: boolean; templates: PlanTemplateListItem[] }>;
  get_plan_template?(
    template_id: string,
  ): Promise<{ ok: boolean; template?: ChatPlan; outline?: PlanOutlineRow[]; error?: string }>;
  create_plan_template?(
    title: string,
    overview?: string,
    body_markdown?: string,
    nodes?: PlanNode[],
  ): Promise<{ ok: boolean; template?: ChatPlan; outline?: PlanOutlineRow[]; error?: string }>;
  update_plan_template?(
    template_id: string,
    title?: string,
    overview?: string,
    body_markdown?: string,
    nodes?: PlanNode[],
  ): Promise<{ ok: boolean; template?: ChatPlan; outline?: PlanOutlineRow[]; error?: string }>;
  delete_plan_template?(
    template_id: string,
  ): Promise<{ ok: boolean; deleted?: boolean; error?: string }>;
  instantiate_plan_template?(
    template_id: string,
    chat_id: string,
    project_root?: string | null,
  ): Promise<{
    ok: boolean;
    plan?: ChatPlan;
    progress?: PlanProgress;
    outline?: PlanOutlineRow[];
    error?: string;
  }>;
  save_plan_as_template?(
    chat_id: string,
    project_root?: string | null,
  ): Promise<{ ok: boolean; template?: ChatPlan; error?: string }>;
  plan_add_node?(
    chat_id?: string,
    content?: string,
    parent_id?: string,
    index?: number | null,
    project_root?: string | null,
    template_id?: string,
    kind?: PlanNodeKind | string,
    body_markdown?: string,
  ): Promise<{
    ok: boolean;
    plan?: ChatPlan;
    progress?: PlanProgress | null;
    outline?: PlanOutlineRow[];
    error?: string;
  }>;
  plan_update_node?(
    chat_id?: string,
    node_id?: string,
    content?: string,
    status?: string,
    project_root?: string | null,
    template_id?: string,
    kind?: PlanNodeKind | string,
    body_markdown?: string,
  ): Promise<{
    ok: boolean;
    plan?: ChatPlan;
    progress?: PlanProgress | null;
    outline?: PlanOutlineRow[];
    error?: string;
  }>;
  plan_delete_node?(
    chat_id?: string,
    node_id?: string,
    project_root?: string | null,
    template_id?: string,
  ): Promise<{
    ok: boolean;
    plan?: ChatPlan;
    progress?: PlanProgress | null;
    outline?: PlanOutlineRow[];
    error?: string;
  }>;
  list_memory_entries(
    project_root?: string | null,
  ): Promise<{ ok: boolean; entries: MemoryEntryMeta[]; dir: string }>;
  get_memory_entry(
    name: string,
    project_root?: string | null,
  ): Promise<{ ok: boolean; entry?: MemoryEntry; error?: string }>;
  save_memory_entry(
    name: string,
    content: string,
    description?: string,
    author?: string,
    project_root?: string | null,
  ): Promise<{ ok: boolean; entry?: MemoryEntryMeta; error?: string }>;
  delete_memory_entry(
    name: string,
    project_root?: string | null,
  ): Promise<{ ok: boolean; deleted?: boolean; error?: string }>;
  get_memory_settings(): Promise<MemorySettingsDto>;
  set_memory_settings(patch: Partial<MemorySettingsDto>): Promise<MemorySettingsDto>;
  get_chat_context_memory(
    conv_id: string,
    project_root?: string | null,
  ): Promise<ChatContextMemoryDto>;
  compress_chat_context(
    conv_id: string,
    project_root?: string | null,
    use_llm?: boolean,
  ): Promise<ChatContextMemoryDto>;
  clear_chat_context_summary(
    conv_id: string,
    project_root?: string | null,
  ): Promise<ChatContextMemoryDto>;
  /** The team keeper for this lead's plan: off, watching, waiting (work runs) or parked. */
  team_keeper_status?(
    chat_id: string,
  ): Promise<{ state: "off" | "watching" | "waiting" | "parked"; next_wake?: number }>;
  delete_plan(
    chat_id: string,
    project_root?: string | null,
  ): Promise<{ ok: boolean; deleted?: boolean; error?: string }>;
  copy_plan(
    source_chat_id: string,
    dest_chat_id: string,
    source_project_root?: string | null,
    dest_project_root?: string | null,
  ): Promise<{ ok: boolean; plan?: ChatPlan; progress?: PlanProgress; error?: string }>;
  create_plan(
    chat_id: string,
    title: string,
    overview?: string,
    body_markdown?: string,
    todos?: Array<{ id?: string; content: string; status?: PlanTodoStatus }>,
    project_root?: string | null,
    nodes?: PlanNode[],
  ): Promise<{
    ok: boolean;
    plan?: ChatPlan;
    progress?: PlanProgress;
    outline?: PlanOutlineRow[];
    error?: string;
  }>;
  update_plan(
    chat_id: string,
    todos?: Array<{ id?: string; content: string; status?: PlanTodoStatus }>,
    title?: string,
    overview?: string,
    body_markdown?: string,
    merge?: boolean,
    status?: string,
    project_root?: string | null,
    nodes?: PlanNode[],
  ): Promise<{
    ok: boolean;
    plan?: ChatPlan;
    progress?: PlanProgress;
    outline?: PlanOutlineRow[];
    error?: string;
  }>;
  get_models(
    provider: string,
    refresh?: boolean,
  ): Promise<
    {
      id: string;
      name: string;
      provider: string;
      provider_key?: string;
      supports_vision?: boolean;
      supports_tools?: boolean;
      supports_web_search?: boolean;
      context_limit?: number;
      price_in?: number | null;
      price_out?: number | null;
      is_local?: boolean;
      supports_thinking_effort?: boolean | null;
      thinking_menu?: {
        lo?: string;
        hi?: string;
        levels: Array<{ id: string; label?: string; thinking_tokens?: number | null; hint?: string }>;
      } | null;
    }[]
  >;
  get_models_catalog?(refresh?: boolean): Promise<{
    models: Array<{
      id: string;
      name: string;
      provider: string;
      provider_key?: string;
      supports_vision?: boolean;
      supports_tools?: boolean;
      supports_web_search?: boolean;
      context_limit?: number;
      price_in?: number | null;
      price_out?: number | null;
      is_local?: boolean;
      supports_thinking_effort?: boolean | null;
      thinking_menu?: {
        lo?: string;
        hi?: string;
        levels: Array<{ id: string; label?: string; thinking_tokens?: number | null; hint?: string }>;
      } | null;
    }>;
    default_model?: string;
    agent_model?: string;
  }>;
  set_model(model_id: string, provider?: string): Promise<void>;
  send_message(
    conv_id: string,
    text: string,
    mode: AgentMode,
    model: string,
    file_path?: string,
    attachments?: MessageAttachmentDto[],
    coding_agent?: string,
  ): Promise<SendReply>;
  continue_interrupted(
    conv_id: string,
    mode: AgentMode,
    model: string,
    file_path?: string,
    coding_agent?: string,
  ): Promise<{ run_id: string }>;
  resend_last_user_message(
    conv_id: string,
    text: string,
    mode: AgentMode,
    model: string,
    file_path?: string,
    attachments?: MessageAttachmentDto[],
    coding_agent?: string,
  ): Promise<SendReply>;
  /** Restart from here: erase this user message (UI row id) and everything after it. */
  rewind_to_message?(conv_id: string, row_id: number, text: string): Promise<{ ok: boolean; kept?: number; error?: string }>;
  get_context_usage(
    conv_id: string,
    model: string,
    mode?: AgentMode,
    draft?: string,
    include_content?: boolean,
  ): Promise<ContextUsage>;
  get_gateway_usage?(
    provider: string,
    model?: string,
    refresh?: boolean,
  ): Promise<{
    windows: Array<{
      id: string;
      label: string;
      used: number;
      limit: number;
      unit?: string;
      reset?: string;
      readout?: string;
    }>;
    notice?: {
      message: string;
      action?: string;
      action_label?: string;
      provider_id?: string;
      agent_id?: string;
    };
    /** Account toggle under the bars; picking one calls ``plugin_call(plugin_id, rpc, {account})``,
     *  or core's ``set_gateway_account(provider, account)`` when ``plugin_id`` is "". */
    switch?: {
      plugin_id: string;
      rpc: string;
      provider?: string;
      value: string;
      options: Array<{ id: string; label: string }>;
    };
  }>;
  get_provider_usage(provider_id?: string, days?: number): Promise<ProviderUsageReport>;
  get_ducky_usage(ducky_name?: string, profile_id?: string, days?: number): Promise<DuckyUsageReport>;
  reset_context(conv_id: string, segments: string[], mode?: AgentMode, model?: string): Promise<ContextControlResult>;
  restore_context(conv_id: string, segments: string[], mode?: AgentMode, model?: string): Promise<ContextControlResult>;
  get_session_files(conv_id: string): Promise<SessionFile[]>;
  cancel_agent(conv_id?: string): Promise<boolean>;
  /** Send now while a turn runs: it takes the message at its next tool call. ok false = no turn runs.
   *  Empty text takes it back; delivered true = a turn already took it in (never send it again). */
  /** coding_agent, model: the AI the message was written for. other_ai: the turn runs on
   *  another one, so it was not offered and runs as the next turn. */
  steer_message?(conv_id: string, steer_id: string, text: string, coding_agent?: string, model?: string): Promise<{ ok?: boolean; delivered?: boolean; other_ai?: boolean }>;
  /** The quick helpers of every turn that runs now, by chat. */
  list_helpers?(): Promise<Record<string, QuickHelperDto[]>>;
  /** End one: its agent hears it and goes on. ok false: it had ended already. */
  stop_helper?(conv_id: string, helper_id: string): Promise<{ ok?: boolean }>;
  /** Wait until the agent thread for this chat is gone (e.g. after Stop). */
  wait_for_agent_idle?(conv_id: string, timeout?: number): Promise<boolean>;
  report_ui_perf(entries: Array<Record<string, unknown>>): Promise<boolean>;
  /** An activity-list job only the UI runs ended: alerts when it failed or took long work. */
  notify_activity?(job: { title: string; detail?: string; phase: "done" | "error"; seconds: number }): Promise<boolean>;
  ui_rpc_respond(request_id: string, payload: Record<string, unknown>): Promise<boolean>;
  /** A question card answered after the asking agent's turn ended: delivered to that chat as a message. */
  answer_late_question?(conv_id: string, text: string): Promise<{ ok?: boolean; error?: string }>;
  ui_rpc_pending_questions?(): Promise<AgentEvent[]>;
  /** This window took a Show me / tour request meant for it. */
  ui_rpc_ack?(request_id: string): Promise<boolean>;
  /** A request sent to every window: true for the first window to claim it. */
  ui_rpc_claim?(request_id: string): Promise<boolean>;
  /** This window is the one in use (clicked / typed in), or it is closing. */
  ui_rpc_active?(client_id: string, active?: boolean): Promise<boolean>;
  list_running_agents(): Promise<string[]>;
  list_window_views?(): Promise<{ id: string; title: string; kind?: string }[]>;
}

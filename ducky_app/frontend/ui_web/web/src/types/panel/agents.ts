// Coding agents and the events a running turn sends.
import type { MessageAttachmentDto, QuickHelperDto, ToolCallData } from "./chat";
import type { DiscordMessageDto } from "./events";
import type { ChatPlan, PlanProgress } from "./plans";
import type { MessageAuthorDto } from "./tabs";
import type { TokenUsageCall } from "./usage";

/** Coding-agent id: host ``ducky`` plus any Store gateway contribution id. */
export type CodingAgentId = string;

/** One crash report kept on this PC; `text` is exactly what was (or would be) sent. */
export interface CrashReportDto {
  id: string;
  sent: boolean;
  at: number;
  message: string;
  text: string;
}

export interface CrashReportsState {
  reports: CrashReportDto[];
}

/** One plugin of the first-run bundle: an AI gateway or a UEFN editor tool. */
export interface StarterPluginDto {
  slug: string;
  label: string;
  group: "ai" | "uefn" | "create" | "extras";
  installed: boolean;
}

export interface CodingAgentDto {
  id: CodingAgentId | string;
  label: string;
  enabled: boolean;
  available: boolean;
  status: string;
  cli_path?: string;
  default_args?: string;
  /** Store gateway that registered this agent (openai → Codex, …). */
  plugin_id?: string;
  /** From gateway plugin register(install_help=…). */
  install_help?: string;
  /** From gateway plugin (thinking_env / shows_thinking_effort). */
  shows_thinking_effort?: boolean;
  /** CLI account state from the gateway's detect: true/false, or null when n/a. */
  logged_in?: boolean | null;
  /** Gateway registered a `login` hook → Settings can run the CLI login itself. */
  can_login?: boolean;
  /** Gateway signs in hidden in the browser (`login_gateway_account`): one click, and it installs a missing CLI first. */
  one_click_login?: boolean;
  /** Gateway registered a `logout` hook → Settings can sign the CLI out. */
  can_logout?: boolean;
  /** Why this account can't sign in here (Google refused a personal account); Setup then offers the key only. */
  sign_in_unavailable?: string;
  capabilities?: {
    terminal_agent?: boolean;
    chat_api?: boolean;
    a2a?: boolean;
    mcp_inject?: boolean;
    needs_api_key?: boolean;
    needs_cli?: boolean;
  };
  models?: Array<{
    id: string;
    name: string;
    provider?: string;
    context_limit?: number;
    price_in?: number | null;
    price_out?: number | null;
    supports_vision?: boolean;
    supports_tools?: boolean;
    supports_web_search?: boolean;
    supports_thinking_effort?: boolean | null;
    thinking_menu?: {
      lo?: string;
      hi?: string;
      levels: Array<{ id: string; label?: string; thinking_tokens?: number | null; hint?: string }>;
    } | null;
  }>;
}

export type LinkedAgentStatus = "running" | "done" | "error" | "timeout" | "cancelled";

export interface LinkedAgent {
  childConvId: string;
  title: string;
  status: LinkedAgentStatus;
}

export interface AgentEvent {
  type:
    | "agent_started"
    | "text_delta"
    | "thinking"
    | "tool"
    | "tool_done"
    | "assistant_done"
    | "agent_stopped"
    | "error"
    | "status"
    | "usage"
    | "linked_agent"
    | "chats_changed"
    | "context_changed"
    | "editor_batch"
    | "file_sync"
    | "verse_diagnostics_sync"
    | "verse_diagnostics_progress"
    | "verse_workflow_state"
    | "terminal_open"
    | "terminal_close"
    | "terminal_command_pending"
    | "terminal_command_decided"
    | "tab_claimed"
    | "tab_focus_request"
    | "file_renamed"
    | "file_deleted"
    | "delegation_warning"
    | "plan_updated"
    | "plan_assignment_changed"
    | "discord_message"
    | "ui_rpc_request"
    | "ui_rpc_settled"
    | "open_coding_agent_login"
    | "settings_changed"
    | "mcp_plugins_changed"
    | "skills_changed"
    | "duckies_changed"
    | "file_guard"
    | "lane_changed"
    | "files_reverted"
    | "window_rtc"
    | "direct_rtc"
    | "rtc_cmd"
    | "live_message"
    | "live_peers"
    | "open_url"
    | "model_needed"
    | "model_adopted"
    | "provider_not_connected"
    | "user_steered"
    /** A quick helper of the turn started, made a step or ended (`helper`, on its call `tool`). */
    | "helper"
    /** Which AI the chat's turn runs on (coding_agent, model, provider): hooks/turnAi. */
    | "turn_ai"
    | "run_expect"
    /** Phone panel only (local): the link to the PC is back after a drop; reload what was missed. */
    | "remote_resync"
    /** A device asks this PC to approve it (id, label, code): RemotePairModal. */
    | "remote_pair_request"
    /** A page saved its open tabs (`origin`: that page): every other page reloads them. */
    | "editor_workspace_changed";
  text?: string;
  /** run_expect: how long the chat's running sandbox/terminal command should take (ms, 0 = ended). */
  expected_ms?: number;
  /** status: the once-a-second line of a chat not on screen (not proof the turn still runs). */
  heartbeat?: boolean;
  /** thinking: optional duration in milliseconds emitted by a gateway or persisted block. */
  duration_ms?: number;
  durationMs?: number;
  /** status: true when this text names the current task phase/focus (persists across tools). */
  focus?: boolean;
  /** status from a router gateway (Ducky Auto): "gateway:model" that runs this step. */
  routed_model?: string;
  /** status heartbeat: seconds the turn (or its running tool) has run. */
  elapsed_s?: number;
  /** run_expect: expected_ms is the median of this command's past runs, not the agent's own figure. */
  estimated?: boolean;
  /** user_steered: id of the queued prompt the running turn took in. */
  steer_id?: string;
  /** assistant_done: a group note (a member's work posted to its group), not the end of a turn. */
  note?: boolean;
  /** ui_rpc_request: which panel method to run and its params. */
  method?: string;
  params?: Record<string, unknown>;
  success?: boolean;
  conv_id?: string;
  run_id?: string;
  /** Already in the server backlog when this page loaded: history, not a live run. */
  replayed?: boolean;
  /** When this page received it (ms). Delivery can lag while the window is minimized. */
  received_at?: number;
  /** On an error event: true when the backend kept the partial reasoning/answer. */
  kept_partial?: boolean;
  reason?: "cancelled" | "done" | "error" | string;
  parent_conv_id?: string;
  child_conv_id?: string;
  title?: string;
  /** chats_changed: false keeps the sidebar in sync without stealing the open tab. */
  open?: boolean;
  /** chats_changed: chats deleted or archived (they leave every window's tree at once). */
  removed_conv_ids?: string[];
  /** chats_changed: folders and groups deleted. */
  removed_folder_ids?: string[];
  status?: LinkedAgentStatus;
  /** Group voice: which ducky just finished speaking this turn. */
  author?: MessageAuthorDto;
  /** assistant_done: the pictures the turn's tools made. */
  attachments?: MessageAttachmentDto[];
  folder_id?: string;
  input_tokens?: number;
  plan?: ChatPlan;
  progress?: PlanProgress;
  output_tokens?: number;
  total_tokens?: number;
  total_cache_read?: number;
  total_cache_write?: number;
  cache_hit_rate?: number;
  call_count?: number;
  call_input?: number;
  call_output?: number;
  call_cache_read?: number;
  call_cache_write?: number;
  step?: number;
  calls?: TokenUsageCall[];
  tool?: ToolCallData;
  helper?: QuickHelperDto;
  editor_batch?: { actions: unknown[]; conv_id?: string };
  path?: string;
  /** file_guard: "lane_denied" | "shadow_violation" | "conflict" | "policy_denied". */
  kind?: string;
  lane?: string[];
  leader_conv_id?: string;
  /** terminal_approval: a team member's card also shows in its lead's chat, naming the member. */
  lead_conv_id?: string;
  asked_by?: string;
  /** files_reverted: project paths restored. */
  paths?: string[];
  /** lane_changed */
  group_id?: string;
  member_conv_id?: string;
  write_allowed?: string[] | null;
  /** file_deleted / file_renamed: relative path that disappeared (or the old name). */
  old_path?: string;
  /** file_renamed: relative path after the rename. */
  new_path?: string;
  files?: Array<{ path: string; errors: number; warnings: number; items?: unknown[] }>;
  project_root?: string;
  phase?: string;
  index?: number;
  total?: number;
  message?: string;
  file?: { path: string; errors: number; warnings: number; items?: unknown[] };
  connected?: boolean;
  build_state?: number;
  can_push_verse_changes?: boolean;
  last_log?: string;
  session_id?: string;
  shell?: string;
  ws_url?: string;
  cwd?: string;
  /** terminal_open: false parks in the header list without focusing the editor tab. */
  activate?: boolean;
  /** terminal_open: title of the ducky (chat) that opened it. */
  owner?: string;
  request_id?: string;
  command?: string;
  source?: string;
  /** terminal_command_pending: what "Always allow … in this chat" names ('' = not offered). */
  rule_label?: string;
  /** terminal_command_pending: unix seconds when the agent asked. */
  created_at?: number;
  channel_id?: string;
  /** open_coding_agent_login: Settings → LLMs → this provider's detail slide. */
  provider_id?: string;
  /** Multi-bot Discord: which bot profile emitted this event. */
  bot_id?: string;
  discord?: DiscordMessageDto;
  /** window_rtc: target HWND the remote viewer asked to watch. */
  hwnd?: number | string;
  payload?: Record<string, unknown>;
  /** direct_rtc: viewer session id, full-ICE offer, ICE servers to use. */
  session?: string;
  offer?: { type: string; sdp: string };
  ice?: RTCIceServer[];
  /** direct_rtc: unix seconds when the offer was published (stale-guard). */
  ts?: number;
  /** open_url: https link to open on the remote viewer. */
  url?: string;
  /** model_needed: messages this chat keeps until a model is picked. */
  held?: number;
  /** model_adopted: the model a chat with none just took (the Default Model or Ducky AI), or
   *  the one an agent or its group gave it. turn_ai: the AI the running turn is on. */
  model?: string;
  coding_agent?: string;
  provider?: string;
  /** model_adopted: the chat's thinking level, when that was set with it. */
  thinking_effort?: string;
  /** provider_not_connected: the gateway's name as Settings → LLMs shows it. */
  label?: string;
}

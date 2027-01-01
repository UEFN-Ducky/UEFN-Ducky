// Tokens and cost: a chat's context, and the usage reports per provider and ducky.
import type { ChatPermissionModeId } from "./app";

export interface ContextBreakdownSubItem {
  label: string;
  tokens: number;
  sublabel?: string;
  /** Exact text this sub-item accounts for. Only present in an on-open, content-rich fetch. */
  content?: string;
}

export interface ContextBreakdownItem {
  id: string;
  label: string;
  tokens: number;
  color: string;
  items?: ContextBreakdownSubItem[];
  /** Exact text for a leaf item (e.g. Ducky personality). Content-rich fetch only. */
  content?: string;
  /** Skill selection is enabled but not sent until verse/device intent (see active_tokens). */
  gated?: boolean;
  active_tokens?: number;
  /** How the frozen prefix is cached for the active provider, if at all. */
  cache_mode?: "cached" | "implicit" | "local";
}

export interface TokenUsageCall {
  ts: number;
  step: number;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  cost_usd?: number | null;
}

export interface CodingAgentInfo {
  coding_agent: string;
  label: string;
  model: string;
  enabled: boolean;
  session_active: boolean;
  num_turns: number;
  context_tokens: number;
  has_run: boolean;
  permission_mode?: string;
  /** "Allow everything in this chat" from an approval card: set here (own) or by the chat that started this run. */
  allow_everything?: { on: boolean; own: boolean; from_title?: string };
  /** The chat's approval mode, in the words of its permissions button. */
  approvals?: { mode: ChatPermissionModeId; label: string; asks: boolean };
  available?: boolean;
  status?: string;
  logged_in?: boolean;
  skills?: string[];
}

export interface ContextUsage {
  used_tokens: number;
  context_limit: number;
  input_tokens: number;
  output_tokens: number;
  total_tokens?: number;
  total_cache_read?: number;
  total_cache_write?: number;
  cache_hit_rate?: number;
  /** Cache hit rate across every logged call (total_cache_read / total_input), vs cache_hit_rate's last-call-only figure. */
  cache_hit_rate_cumulative?: number;
  /** Unix seconds when the agent's prompt cache goes cold; after it the next turn re-sends the history uncached. */
  cache_expires_at?: number | null;
  call_count?: number;
  calls?: TokenUsageCall[];
  cost_usd?: number | null;
  breakdown?: ContextBreakdownItem[];
  omitted?: string[];
  agent_info?: CodingAgentInfo;
}

export interface ProviderUsageDay {
  date: string;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  call_count: number;
  cost_usd: number;
}

export interface ProviderUsageModel {
  model: string;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  call_count: number;
  cost_usd: number;
}

export interface ProviderUsageAgent {
  agent: string;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  call_count: number;
  cost_usd: number;
}

export interface ProviderUsageDucky {
  conv_id: string;
  label: string;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  call_count: number;
  cost_usd: number;
}

export interface ProviderUsageReport {
  provider: string;
  days: number;
  call_count: number;
  total_input: number;
  total_output: number;
  total_tokens: number;
  total_cache_read: number;
  total_cache_write: number;
  cache_hit_rate: number;
  cost_usd: number | null;
  by_day: ProviderUsageDay[];
  by_model: ProviderUsageModel[];
  by_agent?: ProviderUsageAgent[];
  by_ducky?: ProviderUsageDucky[];
  error?: string;
}

export interface DuckyUsageChat {
  conv_id: string;
  title: string;
  updated?: number;
}

export interface DuckyUsageReport {
  ducky_name: string;
  profile_id: string;
  days: number;
  chat_count: number;
  call_count: number;
  total_input: number;
  total_output: number;
  total_tokens: number;
  total_cache_read: number;
  total_cache_write: number;
  cost_usd: number | null;
  chats: DuckyUsageChat[];
  error?: string;
}

export interface ContextControlResult {
  ok: boolean;
  conv_id?: string;
  title?: string;
  cleared?: string[];
  restored?: string[];
  omitted?: string[];
}

export interface SessionFile {
  path: string;
  lines_added?: number;
  kind: "write" | "create" | "rename" | "move";
}

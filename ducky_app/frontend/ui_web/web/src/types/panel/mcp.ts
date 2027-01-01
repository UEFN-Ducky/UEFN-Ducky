// MCP servers, their tools and connections.

export interface McpToolParameterDto {
  name: string;
  type: string;
  description: string;
  required: boolean;
  default?: unknown;
}

export interface McpToolDto {
  name: string;
  description: string;
  category_id: string;
  category_label: string;
  in_agent: boolean;
  in_plan: boolean;
  agent_excluded: boolean;
  destructive: boolean;
  host_only: boolean;
  is_plugin?: boolean;
  parameters: McpToolParameterDto[];
}

export interface McpPluginDto {
  id: string;
  label: string;
  description: string;
  version: number;
  kind: string;
  transport: string;
  tags: string[];
  enabled: boolean;
  default_enabled: boolean;
  requirements_note: string;
  setup_steps: string[];
  tool_prefix: string;
  /** Tool names for kind === "uefn_plugin" (desktop plugin MCP hook). */
  tool_names?: string[];
  intents: string[];
  path: string;
  /** HTTP/SSE URL from mcp.json (empty for stdio). */
  url?: string;
  /** Normalized host:port for HTTP/SSE servers. */
  http_bind?: string;
  /** True when this enabled server shares a TCP port with another enabled HTTP/SSE MCP. */
  port_conflict?: boolean;
  /** Peer server ids on the same host:port. */
  port_conflict_with?: string[];
  /** True when enable is blocked because another enabled server owns this port. */
  enable_blocked_by_port?: boolean;
}

export interface McpPluginListDto {
  ok: boolean;
  plugins: McpPluginDto[];
}

export interface McpPluginTestResultDto {
  ok: boolean;
  error?: string;
  hint?: string;
  tool_count?: number;
  stages?: { stage: string; ok: boolean; error?: string; tool_count?: number; tool?: string }[];
  tools?: string[];
}

/** One header (HTTP / SSE) or env var (stdio). The value itself never comes to the UI. */
export interface McpConnectionValueDto {
  name: string;
  /** The saved secret it reads (${SECRET:NAME}), if any. */
  secret: string;
  has_value: boolean;
  /** Enough to recognise it: "Bearer ••••9f2c". */
  masked: string;
}

export interface McpServerConnectionDto {
  ok: boolean;
  error?: string;
  server_id?: string;
  kind?: string;
  /** Catalog servers only take new key values; custom ones take everything. */
  editable?: boolean;
  transport?: string;
  url?: string;
  command?: string;
  args?: string[];
  values?: McpConnectionValueDto[];
  values_label?: string;
}

/** A row the editor saves: a typed value replaces it; keep holds the stored one. */
export interface McpConnectionValueSave {
  name: string;
  from?: string;
  value?: string;
  keep?: boolean;
}

export interface McpCategoryDto {
  id: string;
  label: string;
  tools: McpToolDto[];
}

export interface McpDiagnosticsDto {
  correlation_id: string;
  stage_counts: { catalog_tools: number | null; started_servers: number | null; connected_servers: number | null; model_exposed_tools: number | null };
  mode: "agent" | "ask" | "plan";
  scope: string;
  stage_note: string;
  policy_guidance: string;
  observation_error: "observation_unavailable" | null;
  servers: Array<{
    server_id: string;
    enabled: boolean | null;
    status: "missing" | "disabled" | "offline" | "connected" | "unknown";
    stages: { started: boolean | null; connected: boolean | null; model_exposed: boolean | null };
    counts: { catalog: number | null; policy_blocked: number | null; unexposed_by_filter: number | null };
    recent_error: "inventory_refresh_failed" | "http_connection_failed" | "unobserved";
    guidance: string;
    tools: Array<{ name: string; status: "unexposed" | "policy-blocked" | "unknown"; mode_reason: string }>;
    tools_truncated: boolean;
  }>;
}

export interface McpCatalogDto {
  total: number;
  agent_tools: number;
  plan_tools: number;
  categories: McpCategoryDto[];
  tools: McpToolDto[];
}

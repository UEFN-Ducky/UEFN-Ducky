// Verse: the language server, diagnostics, builds and the Tester.

export interface VerseLspWorkspaceFolderDto {
  name: string;
  path: string;
}

export interface VerseLspStatusDto {
  available: boolean;
  lsp_path: string;
  source: string;
  running: boolean;
  ws_url: string;
  project_root: string;
  error: string;
  enabled?: boolean;
  stderr_tail?: string[];
  proc_alive?: boolean;
  bridge_up?: boolean;
  last_exit_code?: number | null;
  workspace_folders?: VerseLspWorkspaceFolderDto[];
  watch_files?: string[];
  /** Ducky-owned .vproject handed to verse-lsp when the island's built-in digests are missing; "" when the real file is used. */
  vproject_shadow?: string;
}

export interface VerseDiagnosticsScanDto {
  files: Array<{ path: string; errors: number; warnings: number; items?: unknown[] }>;
  scanned: number;
  with_errors?: number;
  with_warnings?: number;
  error?: string;
  ok?: boolean;
  pending?: boolean;
  bridge_scan?: boolean;
  paths?: string[];
}

export interface VerseDiagnosticsCacheDto {
  files: Array<{ path: string; errors: number; warnings: number; items?: unknown[] }>;
  stale_count: number;
  from_cache: boolean;
}

export interface TesterDeviceNode {
  id: string;
  label: string;
  class?: string;
  kind?: string;
  path?: string;
  verse_source?: string;
  placed?: boolean;
}

export interface TesterDevicesDto {
  ok: boolean;
  uefn_online?: boolean;
  epic_mcp_online?: boolean;
  listener_online?: boolean;
  live_source?: "epic" | "listener" | null;
  live?: { nodes?: TesterDeviceNode[]; edges?: unknown[]; count?: number } | null;
  workspace?: { nodes?: TesterDeviceNode[]; count?: number };
  audit?: {
    issues?: Array<{ severity?: string; code?: string; count?: number; detail?: string }>;
    unwired?: Array<{ device?: string; field?: string }>;
    orphans?: Array<{ label?: string; id?: string }>;
    summary?: { errors?: number; warnings?: number };
  } | null;
  error?: string | null;
}

export interface TesterSimulateDto {
  ok: boolean;
  device?: string;
  event?: string;
  trace?: Array<{
    depth?: number;
    device?: string;
    incoming?: string;
    emits?: string[];
    effects?: Array<{ kind?: string; detail?: string }>;
    skipped?: boolean;
    reason?: string;
  }>;
  effects?: Array<{ device?: string; kind?: string; detail?: string }>;
  error?: string;
  note?: string;
  listener_online?: boolean;
  uefn_online?: boolean;
}

export interface TesterListTestsDto {
  ok: boolean;
  tests?: Array<{
    id: string;
    name: string;
    kind: string;
    path?: string;
    device?: string;
    event?: string;
    cases?: string[];
  }>;
  count?: number;
  error?: string;
}

export interface TesterRunDto {
  ok?: boolean;
  compile?: Record<string, unknown>;
  push?: Record<string, unknown>;
  session?: { started?: boolean; error?: string };
  error?: string;
}

export interface TesterResultsDto {
  ok?: boolean;
  passed?: number;
  failed?: number;
  skipped?: number;
  total?: number;
  results?: Array<{ status: string; name: string; detail?: string; raw?: string }>;
  log_offset?: number;
  log_error?: string;
  error?: string;
}

export interface VerseWorkflowStatusDto {
  connected: boolean;
  build_state: number;
  can_push_verse_changes: boolean;
  last_log: string;
  error?: string;
}

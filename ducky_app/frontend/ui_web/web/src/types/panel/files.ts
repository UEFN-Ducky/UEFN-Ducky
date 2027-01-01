// Project files: listings, search, file history, changesets and write lanes.
import type { KnownProject, ProjectInfo, ProjectKind } from "./projects";

export interface KnownProjectsListing {
  sources: { id: string; label: string; icon?: string }[];
  projects: KnownProject[];
}

export interface ProjectFolderInspection {
  ok: boolean;
  error?: string;
  path?: string;
  name?: string;
  kind?: ProjectKind;
  /** Islands one level down (someone picked the folder that holds their islands). */
  islands?: { name: string; path: string }[];
}

export interface ProjectFileEntry {
  name: string;
  path: string;
  is_dir: boolean;
  read_only?: boolean;
  /** content = current island; core = UEFN digests; project = another recent island. */
  kind?: "content" | "core" | "project";
}

export interface WorkspaceRootEntry {
  id: string;
  name: string;
  path: string;
  read_only: boolean;
}

export interface ProjectFileListing {
  path: string;
  entries: ProjectFileEntry[];
}

export interface ProjectFileStat {
  path: string;
  mtime_ns: number;
  size: number;
  exists: boolean;
}

export type SidebarPanelTab = "chats" | "files";

export type WorkspaceSearchScope = "files" | "chats" | "both";

export interface WorkspaceFileMatch {
  line: number;
  column: number;
  preview: string;
}

export interface WorkspaceFileSearchResult {
  path: string;
  matches: WorkspaceFileMatch[];
}

export interface WorkspaceChatMatch {
  message_id: number | string;
  preview: string;
}

export interface WorkspaceChatSearchResult {
  id: string;
  title: string;
  folder_id: string;
  ducky_style?: string;
  matches: WorkspaceChatMatch[];
}

export interface WorkspaceMemorySearchResult {
  name: string;
  preview: string;
}

export interface WorkspaceLedgerSearchResult {
  path: string;
  preview: string;
}

export interface WorkspaceHistorySearchResult {
  path: string;
  preview: string;
  ducky_name?: string;
}

export interface WorkspaceSearchResult {
  query: string;
  scope: WorkspaceSearchScope;
  file_results: WorkspaceFileSearchResult[];
  chat_results: WorkspaceChatSearchResult[];
  memory_results?: WorkspaceMemorySearchResult[];
  ledger_results?: WorkspaceLedgerSearchResult[];
  history_results?: WorkspaceHistorySearchResult[];
  stats: {
    file_count: number;
    file_match_count: number;
    chat_count: number;
    chat_match_count: number;
    memory_count?: number;
    ledger_count?: number;
    history_count?: number;
  };
}

export interface WorkspaceReplaceResult {
  query: string;
  replacement: string;
  scope: WorkspaceSearchScope;
  stats: {
    file_count: number;
    file_match_count: number;
    chat_count: number;
    chat_match_count: number;
  };
}

export interface RecentProject extends ProjectInfo {
  active: boolean;
}

export interface FileHistoryEntry {
  id: string;
  path: string;
  saved_at: number;
  bytes: number;
  preview?: string;
  content_hash?: string;
  /** "agent" | "user" | "revert"; empty/omitted for legacy user saves. */
  source?: string;
  /** 1 = pre-attribution entry; 2 = carries the writer fields below. */
  schema_version?: number;
  run_id?: string;
  conv_id?: string;
  profile_id?: string;
  ducky_name?: string;
  model?: string;
  tool?: string;
  group_id?: string;
  coding_agent?: string;
}

export interface ChangesetConflictDto {
  kind: "stale_base" | "concurrent_writer";
  other_run_id?: string;
  other_conv_id?: string;
  other_ducky?: string;
  expected_hash?: string;
  found_hash?: string;
}

/** What an editor command acted on. `guid` is durable; labels are neither unique nor stable. */
export interface EditorTargetDto {
  kind: "actor" | "asset" | "device" | "verse" | "material" | "datatable" | "niagara" | "umg" | "entity" | "world" | "other";
  id: string;
  guid?: string;
  label?: string;
  path?: string;
  invalid?: boolean;
}

/** One listener command to post when undoing an editor change. */
export interface EditorStepDto {
  command: string;
  params?: Record<string, unknown>;
}

/** What a ducky changed in the editor rather than on disk (schema changeset_run/1). */
export interface EditorChangeDto {
  command: string;
  kind?: string;
  facet?: string;
  targets?: EditorTargetDto[];
  /** Commands that put the target back. Empty means it cannot be undone automatically. */
  inverse?: EditorStepDto[];
  /** What this command brought into existence, so a revert can remove exactly that. */
  created?: EditorTargetDto[];
  revertable: "auto" | "manual" | "none";
  reason?: string;
  summary?: string;
  params?: Record<string, unknown>;
  /** `uefn`, `blender`, … — defaults to uefn when absent. */
  program?: string;
}

export interface ChangesetEntryDto {
  seq: number;
  ts: number;
  /** A project-relative file path, or a `uefn://…` target slot for editor changes. */
  path: string;
  op: "create" | "write" | "rename" | "move" | "copy" | "import" | "restore" | "delete" | "editor";
  from_path?: string | null;
  trash_token?: string | null;
  tool: string;
  before_hash: string;
  after_hash: string;
  before_blob?: string | null;
  after_blob?: string | null;
  lines_added?: number;
  lines_removed?: number;
  /** true/false when a lane governed the writer; null when no lane applied. */
  in_lane: boolean | null;
  conflict?: ChangesetConflictDto | null;
  reverted?: boolean;
  reverted_by_run?: string | null;
  /** Absent means "ok". Blocked and failed entries changed nothing and never revert. */
  outcome?: "ok" | "blocked" | "failed";
  /** Why it was refused or how it failed. */
  reason?: string | null;
  editor?: EditorChangeDto | null;
  /** Written in a sandbox copy of this project (an agent's worktree), not in it: never reverts. */
  sandbox?: boolean;
}

/** One agent run's project writes — schema changeset_run/1. */
export interface ChangesetRunDto {
  schema_version: number;
  run_id: string;
  conv_id: string;
  profile_id?: string;
  ducky_name?: string;
  model?: string;
  coding_agent?: string;
  group_id?: string;
  leader_conv_id?: string;
  source?: "agent" | "user" | "revert";
  /** The run this revert undid, when source is revert. */
  reverts_run_id?: string;
  archived?: boolean;
  lane?: { write_allowed: string[] } | null;
  started: number;
  ended?: number | null;
  status: "running" | "done" | "error" | "cancelled" | "reverted" | "partially_reverted";
  entries: ChangesetEntryDto[];
  /** The ledger the run is in (`list_changesets` lists every project's). */
  project_id?: string;
  /** That project's folder name. */
  project_name?: string;
  /** False for another project's run: revert reaches only the open project's files. */
  open_project?: boolean;
}

/** An editor change with no computable inverse: the user has to undo it by hand. */
export interface ChangesetManualRow {
  seq: number;
  /** The uefn:// target slot, or a file Ducky may not write in this project. */
  path: string;
  /** The target id or asset path, for the copy-out list. */
  target: string;
  label: string;
  command: string;
  summary: string;
  reason: string;
}

export interface ChangesetBlockedBy {
  other_conv_id: string;
  other_ducky: string;
  other_run_id: string;
  other_seq: number;
  path: string;
  /** Later write is in this same run — walk newest → oldest. */
  same_run?: boolean;
}

export interface ChangesetRevertResult {
  ok: boolean;
  run_id: string;
  revert_run_id?: string;
  reverted: number[];
  skipped_modified: { seq: number; path: string }[];
  /** Not errors: changes that were recorded but cannot be undone automatically. */
  manual?: ChangesetManualRow[];
  /** Another chat wrote this slot later — revert theirs first. */
  blocked_by?: ChangesetBlockedBy[];
  errors: string[];
}

export interface LaneCheckResult {
  ok: boolean;
  errors: string[];
  warnings: string[];
  normalized: string[] | null;
}

/** Every member's write lane for a group — schema lane_set/1. */
export interface LaneSetDto {
  schema_version: number;
  group_id: string;
  lanes: Record<string, { write_allowed: string[] | null; name?: string; ducky_name?: string; set_by?: string; set_at?: number }>;
}

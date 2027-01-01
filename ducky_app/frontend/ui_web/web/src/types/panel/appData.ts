// App data on this PC: disk use, the database, search, offline dictation and memory use.

export type AppDataKind = "cache" | "user" | "install" | "runtime" | "settings" | "other";

export interface AppDataItem {
  name: string;
  rel: string;
  is_dir: boolean;
  bytes: number;
  files: number;
  dirs: number;
  kind: AppDataKind;
  label: string;
  description: string;
  clearable: boolean;
  deletable: boolean;
  protected: boolean;
}

export interface AppDataOverview {
  root: string;
  bytes: number;
  files: number;
  dirs: number;
  items: AppDataItem[];
}

export interface AppDataChildren {
  rel: string;
  items: AppDataItem[];
  truncated: boolean;
  total: number;
  error?: string;
}

export interface AppDataProjectArea {
  name: string;
  rel: string;
  bytes: number;
  files: number;
  dirs: number;
}

export interface AppDataProject {
  slug: string;
  label: string;
  path: string;
  bytes: number;
  areas: AppDataProjectArea[];
  /** ducky.db rows scoped to this project, by table (ADR 0003). */
  rows?: Record<string, number>;
}

/** Settings → General → App Data → Database (ADR 0003). */
export interface StoreTable {
  name: string;
  label: string;
  group: "chats" | "settings" | "changes" | "plans" | "verse" | "logs" | "search";
  group_label: string;
  description: string;
  rows: number;
  clearable: boolean;
}

export interface StoreSnapshot {
  name: string;
  bytes: number;
  ts: number;
}

export interface StoreLegacy {
  rel: string;
  bytes: number;
  files: number;
  stores: { name: string; bytes: number; files: number }[];
}

export interface StoreImporter {
  name: string;
  report: unknown;
  ts: number;
}

export interface StoreOverview {
  path: string;
  exists: boolean;
  sqlite_version: string;
  backends: Record<string, "rows" | "files">;
  size_bytes: number;
  wal_bytes: number;
  schema_version: number;
  head_version: number;
  page_size?: number;
  journal_mode?: string;
  tables: StoreTable[];
  snapshots: StoreSnapshot[];
  legacy: StoreLegacy | null;
  importers: StoreImporter[];
  integrity: { result: string; ts: number } | null;
  last_restore: string | null;
  restore_pending: boolean;
  clean_boots: number;
  clean_boots_needed: number;
  error: string;
}

/** Skill and tool search index (backend/search): Database tab card and search boxes. */
export interface SearchStatus {
  ok: boolean;
  error?: string;
  running: boolean;
  model: string;
  model_error: string;
  docs?: Partial<Record<"pack" | "subskill" | "section" | "tool" | "record", number>>;
  vectors?: Record<string, number>;
  last_indexed?: number;
  sources?: number;
}

export interface SearchHit {
  kind: "pack" | "subskill" | "section" | "tool" | "record";
  title: string;
  where: string;
  snippet: string;
  score: number;
  pack?: string;
  subskill?: string;
  section?: string;
  tool?: string;
  plugin?: string;
  read?: string;
}

export interface SearchQueryResult {
  ok: boolean;
  error?: string;
  results: SearchHit[];
}

export interface StoreTablePreview {
  ok: boolean;
  error?: string;
  table?: string;
  columns: string[];
  rows: Record<string, unknown>[];
  total: number;
  offset?: number;
  limit?: number;
}

export interface StoreActionResult {
  ok: boolean;
  error?: string;
  result?: string;
  snapshot?: string;
  staged?: string;
  restart_required?: boolean;
  removed?: number;
  removed_files?: number;
  bytes?: number;
  before?: number;
  after?: number;
  path?: string;
  rows?: number;
  reports?: Record<string, unknown>;
}

export interface AppDataActionResult {
  ok: boolean;
  error?: string;
  removed?: number;
  cleared?: string[];
}

export type OfflineEngine = "whisper" | "parakeet";

/** voice_whisper_installed: offline dictation on this PC, for one language ("" = detect). */
export interface OfflineDictation {
  /** An installed engine takes phrases in this language now. */
  ready: boolean;
  /** That engine, "" for none. */
  engine: OfflineEngine | "";
  /** The engine that fits the language best and isn't installed, "" when it is. */
  offer: OfflineEngine | "";
  installed: OfflineEngine[];
  /** The engines this PC can run. */
  available: OfflineEngine[];
}

/** One Windows dictation event from voice_win_stt_poll. */
export interface WinSttEvent {
  t: "started" | "interim" | "final" | "speech_started" | "speech_stopped" | "error" | "ended" | "exit";
  sid?: string;
  text?: string;
  code?: string;
  message?: string;
  status?: string;
}

/** One owner of memory (backend api/health/memory.rs). Its `*_mb` parts add up to `mb`. */
export interface MemoryUseRow {
  kind: "ducky" | "chat" | "vm" | "terminals" | "rest";
  title: string;
  mb: number;
  window_mb?: number;
  background_mb?: number;
  plugins_mb?: number;
  id?: string;
  team_id?: string;
  team?: string;
  agent_mb?: number;
  shells_mb?: number;
  programs_mb?: number;
  containers_mb?: number;
  file_cache_mb?: number;
  processes?: number;
  programs?: { name: string; count: number; mb: number }[];
}

export interface MemoryUseAnswer {
  /** "12.3 GB: car team 7.1, Ducky itself 3.9, your other chats 1.3" */
  text: string;
  total_mb: number;
  rows: MemoryUseRow[];
  ended: { id: string; title: string; name: string; peak_mb: number; ended_s_ago: number; text: string }[];
}

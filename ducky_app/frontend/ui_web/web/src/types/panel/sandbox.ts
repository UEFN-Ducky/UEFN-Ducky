// The Sandbox tab: rows, budgets, jobs, settings and what each feature answers.

export interface SandboxProgram {
  pid: number;
  name: string;
  started: number;
  ports?: Record<string, number>;
  alive?: boolean;
  command?: string[];
  memory_mb?: number;
  cpu_percent?: number;
  listening?: number[];
}

export interface SandboxStatus {
  ok: boolean;
  exists?: boolean;
  path?: string;
  size_mb?: number;
  size_warning?: boolean;
  programs?: SandboxProgram[];
  pictures?: { path: string; media_url: string }[];
  error?: string;
}

/** An app a sandbox launched (header Apps menu); stays until its sandbox is deleted. */
export interface SandboxApp {
  conv_id: string;
  name: string;
  /** The chat that built it ('' when that chat is gone). */
  chat?: string;
  running: boolean;
  pid: number;
  ports: number[];
  launched: number;
  /** The last screenshot an agent took of it ('' when none). */
  picture: string;
}

// ── Sandbox dashboard (S8.4–S8.52): local-only panel methods, served by Ducky-Backend. ──
// Every reply carries `generation`: it rises whenever the saved rows change, so a page holding
// an older one refetches instead of acting on stale rows. Fixtures: types/sandboxFixtures.ts.

/** Why a sandbox call was refused. `fix` says what the person can do about it. */
export type SandboxErrorCode =
  | "forbidden" // this chat or person may not do it
  | "unsupported" // this OS / engine has no such operation
  | "disconnected" // the engine or backend is not answering
  | "stale_generation" // the caller's generation is older than the saved rows
  | "not_found"
  | "invalid"
  | "busy"
  | "over_budget"
  | "stale_preview" // sandbox_change_apply: the preview no longer matches; propose again
  | "paused" // the container is paused: resume it first
  | "exists" // something is already there; nothing was written over it
  | "disk_full" // the PC or the VM has too little room
  | "no_room"
  | "no_space" // sandbox_place: the chosen drive is too small for the sandboxes
  | "offline" // no internet, and what is needed isn't on this PC
  | "too_large"
  | "too_small"
  | "only_grows" // the VM's disk
  | "wsl_old"
  | "not_running"
  | "not_listening" // the port to open: nothing answers there
  | "not_allowed" // Ducky's own check of a stack or its files refuses it
  | "already_done"
  | "cancelled"
  | "preview_stale" // sandbox_bake: the files changed since they were shown
  | "stale" // the files changed since they were shown; look again
  | "confirm" // asks first: the answer says what is lost
  | "conflict" // it changed meanwhile; nothing was written
  | "setting_up" // Ducky is making what it needs; ask again
  | "needs_person" // an agent asked for what only the person may do
  | "not_open"
  | "no_network"
  | "refused"
  | "unavailable"
  | "failed"
  | "unknown"
  | "unknown_version";

export interface SandboxRefusal {
  ok: false;
  code: SandboxErrorCode;
  error: string;
  fix?: string;
  /** The current generation, when known (stale_generation always has it). */
  generation?: number;
  /** A question to confirm; the call is sent again with force (sandbox_set_limits). */
  ask?: string;
  /** Refused until the person agrees to a publisher's terms: the sentence up to its link, and the link. */
  terms?: SandboxTerms;
}

export interface SandboxTerms {
  text: string;
  url: string;
}

/** Every sandbox dashboard reply: the payload with ok/generation, or a refusal. `version`
 * absent = 1; a version this page doesn't know is treated as refused (sandboxReplyState). */
export type SandboxReply<T> = ({ ok: true; generation: number; version?: number } & T) | SandboxRefusal;

/** A reply from a sandbox method that predates generations (checks, rules, budgets, VM). */
export type SandboxAnswer<T> = ({ ok: true; generation?: number; version?: number } & T) | SandboxRefusal;

/** One OS the Sandbox tab's picker offers (a Linux box). */
export interface SandboxOsChoice {
  id: string;
  label: string;
}

/** The chat's chosen sandbox OS; `os` "" = this PC's own OS. */
export interface SandboxOs {
  os: string;
  choices: SandboxOsChoice[];
  pc: "windows" | "macos" | "linux";
  vm_ready: boolean;
  /** While a Linux OS is not in this version: its one sentence; `choices` is then empty. */
  note?: string;
  /** The features this Ducky leaves out, each with its one sentence. */
  not_in_this_version?: Partial<Record<"os" | "stacks" | "kube" | "cluster", string>>;
}

/** One page of a list; `next_cursor` null = last page. */
export interface SandboxPage<T> {
  items: T[];
  next_cursor: string | null;
}

/** `ready` … `absent` are the backend's words (`inventory::engine_word`). */
export type SandboxEngineState =
  | "ready" | "sleeping" | "stale" | "refused" | "absent"
  | "running" | "starting" | "stopped" | "disconnected" | "unavailable";
export type SandboxWall = "native" | "linux_vm" | "none";
export type SandboxRowKind =
  | "sandbox"
  | "container"
  | "stack"
  | "network"
  | "volume"
  | "image"
  | "cluster"
  | "app"
  | "terminal"
  /** A container `sandbox_container_create` made (the engine's own word in `sandbox_rows`). */
  | "service";
export type SandboxRowState = "running" | "stopped" | "starting" | "stopping" | "failed" | "unknown";
export type SandboxBudgetKind = "containers" | "clusters" | "apps";

/** Live use of one row; absent or null = no current meter (show "unavailable"). */
export interface SandboxMeter {
  memory_mb: number;
  cpu_percent: number;
  /** Unix seconds the meter was read. */
  at: number;
  net_in_kbps?: number;
  net_out_kbps?: number;
}

export interface SandboxLimits {
  memory_mb: number;
  cpus: number;
  /** Who holds the cap: the OS, or Ducky's watchdog where the OS can't. */
  enforced_by: "os" | "watchdog";
}

/** One saved row; `id` is stable across restarts and generations. */
export interface SandboxRow {
  id: string;
  kind: SandboxRowKind;
  name: string;
  state: SandboxRowState;
  budget: SandboxBudgetKind;
  /** Unix seconds this row was last confirmed by a live engine. */
  updated: number;
  /** True when the engine is not answering and `state`/`meter` are from `updated`. */
  stale?: boolean;
  conv_id?: string;
  project?: string;
  image?: string;
  ports?: number[];
  parent_id?: string;
  limits?: SandboxLimits;
  meter?: SandboxMeter | null;
  /** The title of the chat the row belongs to; absent when it has none. */
  chat_title?: string;
  /** A sandbox's size on disk; absent until it was measured once. */
  disk_mb?: number;
  /** A sandbox's or app's own walls. */
  walls?: "native" | "vm" | "off" | "none";
}

export interface SandboxBudget {
  kind: SandboxBudgetKind;
  /** True = automatic (a quarter of memory 2–8 GB, half the threads; clusters 4 GB / 2 cores). */
  auto: boolean;
  memory_mb: number;
  cpus: number;
  used_memory_mb?: number;
  used_cpus?: number;
  /** Each figure's own Automatic; absent = both follow `auto`. */
  auto_memory?: boolean;
  auto_cpus?: boolean;
  /** Who holds this budget's cap (S6.14); absent = not known yet. */
  enforced_by?: SandboxLimits["enforced_by"];
}

/** sandbox_overview: engine, wall and budgets. A stopped engine still lists saved rows. */
export interface SandboxOverview {
  engine: SandboxEngineState;
  wall: SandboxWall;
  os: "windows" | "macos" | "linux";
  /** Engine version, '' when stopped. */
  engine_version: string;
  /** This PC's memory. */
  pc_memory_mb?: number;
  /** Windows: the most memory it lets all Linux distros use together. */
  linux_ceiling_mb?: number | null;
  budgets: SandboxBudget[];
  rows: number;
  /** Operations this OS/engine supports; anything else answers `unsupported`. */
  supports: SandboxActionName[];
  /** What this caller may do; a missing one answers `forbidden`. */
  permissions: SandboxPermission[];
  /** S6.14's cap level; anything below "total" comes with `caps_why`. */
  level?: string;
  caps_why?: { why: string; fix?: string };
  /** The VM's state from its health read; null when it isn't installed ("not set up"). */
  vm?: import("../../views/sandbox/EngineBar").SandboxVmInfo | null;
}

export type SandboxPermission = "view" | "act" | "settings" | "terminal" | "transfer" | "backup" | "restore" | "recover";

export type SandboxActionName =
  | "start"
  | "stop"
  | "restart"
  | "delete"
  | "pull"
  | "build"
  | "preview"
  | "transfer"
  | "backup"
  | "restore"
  | "terminal"
  | "inspect";

export interface SandboxSettings {
  budgets: SandboxBudget[];
  /** Per-row overrides (row id → limits). */
  row_limits?: Record<string, Omit<SandboxLimits, "enforced_by">>;
  network?: { loopback: boolean; outbound: "allow" | "deny" | "ask" };
  keep_logs_days?: number;
}

export interface SandboxCheck {
  id: string;
  label: string;
  status: "pass" | "warn" | "fail" | "skipped";
  detail?: string;
  fix?: string;
}

export interface SandboxLogLine {
  at: number;
  stream: "stdout" | "stderr" | "system";
  text: string;
}

export interface SandboxTerminal {
  session_id: string;
  title: string;
  alive: boolean;
  started: number;
  ws_url: string;
  busy: boolean;
  /** The container user it was opened as; '' = the row's own. */
  user?: string;
  /** A debug shell beside the container. */
  debug?: boolean;
}

export interface SandboxMetricPoint {
  at: number;
  memory_mb: number;
  cpu_percent: number;
}

export interface SandboxPreview {
  row_id: string;
  /** Loopback URL only ('' when the row serves nothing). */
  url: string;
  picture?: string;
}

export interface SandboxJob {
  id: string;
  row_id?: string;
  action: SandboxActionName | "recover";
  state: "queued" | "running" | "done" | "failed" | "cancelled";
  started: number;
  ended?: number;
  progress?: number;
  error?: string;
}

export interface SandboxBackup {
  id: string;
  row_id: string;
  created: number;
  size_mb: number;
  label?: string;
}

/** Inspection: the container's settings with secrets already removed by the backend. Its fields
 *  are the whole answer (no `ok`); what can't be read answers `unavailable` with the reason. */
export interface SandboxInspection {
  image: string;
  digest: string;
  health: "healthy" | "unhealthy" | "starting" | "none";
  has_shell: boolean;
  mounts: { host: string; guest: string; read_only: boolean; denied?: boolean }[];
  state?: string;
  running?: boolean;
}

export interface SandboxRecoveryState {
  needed: boolean;
  /** Rows found running with no owner after a crash. */
  orphans: SandboxRow[];
  actions: ("adopt" | "stop_all" | "forget")[];
}

// ── The tab's newer calls: one feature file each under sandbox/ in Ducky-Backend. ──
// A card that shows an answer owns its type (imported above); the ones here have no card's type.

/** An `args` / `options` / `values` object as the feature's own file reads it. */
export type SandboxArgs = Record<string, unknown> | null;

/** A long action the tab follows with sandbox_job. */
export type SandboxJobAnswer = SandboxAnswer<{ job: Pick<SandboxJob, "id" | "state"> & Partial<SandboxJob>; note?: string }>;

/** A change that is done at once. */
export type SandboxDone = SandboxAnswer<{ note?: string }>;

/** A way in from outside Ducky (tab/more_b.rs). While its switch is off, a look answers
 * `on: false` with the switch's place in `note`; opening it is refused as `forbidden`. */
export interface SandboxSwitch {
  on: boolean;
  note?: string;
}

/** hub_search.rs. `description` is other people's text: shown as text, never as markup. */
export interface SandboxHubImage {
  name: string;
  description: string;
  stars: number;
  official: boolean;
}

/** compose_watch.rs: one stack and its watch. */
export interface SandboxWatch {
  project: string;
  on: boolean;
  rules: { service: string; action: string; path: string; target: string }[];
  /** The last five, newest first; `at` in milliseconds. */
  actions: { at: number; service: string; action: string; files: string[]; count: number; ok: boolean; error: string }[];
  problem: string;
}

/** place.rs: a move under way, then how it ended. */
export interface SandboxPlaceJob {
  to: string;
  step: string;
  done_bytes: number;
  total_bytes: number;
  can_cancel: boolean;
  state: "running" | "done" | "cancelled" | "failed";
  error?: string | null;
}

/** place.rs. `check` answers `needed`, `free` and `stops`; the rest are the present folder's. */
export interface SandboxPlace {
  folder: string;
  /** The chosen folder's drive is not connected. */
  missing?: boolean | string | null;
  /** Sizes per part. */
  parts?: unknown;
  job?: SandboxPlaceJob | null;
  /** The old copy, still there after a move. */
  old?: { bytes: number } | null;
  needed?: number;
  free?: number | null;
  stops?: unknown;
}

/** vm_disk.rs: an unknown figure is null. */
export interface SandboxVmDisk {
  disk: { size_mb: number | null; used_mb: number | null; file_mb: number | null; slack_mb: number | null; measured_at: number | null; live: boolean };
  /** Running now: they stop for a change. */
  containers: string[];
  shrink_stops: boolean;
  setting_gb: number;
  min_gb: number;
  max_gb: number;
  job: { what: string; step: string; running: boolean; error: string | null; note: string | null } | null;
}

/** net_rules.rs: one project's rule. */
export interface SandboxNetRule {
  chat_id: string;
  mode: "open" | "listed" | "none";
  allow: string[];
  block: string[];
  /** The rule in one sentence. */
  words: string;
  /** Its traffic goes through a gate that checks names. */
  gate: boolean;
}

/** file_edit.rs: what a container changed since its start, by folder. */
export interface SandboxFileChanges {
  groups: { folder: string; text: string; added: number; changed: number; deleted: number; files: { path: string; change: "added" | "changed" | "deleted" }[] }[];
  total: number;
  /** Only the first files are named; the counts are of all. */
  truncated: boolean;
  /** Volumes and mounts, which are not looked at. */
  left_out: string[];
  note: string;
}

/** file_edit.rs: a delete or a folder copy is counted first and done when `confirm` comes back. */
export interface SandboxFileCount {
  preview?: boolean;
  text?: string;
  path?: string;
  files: number;
  folders: number;
  bytes: number;
  confirm?: string;
}

/** run_line.rs: a `docker run` line as the run form's fields, and what became of each flag. */
export interface SandboxRunReading {
  image: string;
  name: string;
  /** null keeps the image's own command. */
  args: string[] | null;
  workdir: string;
  /** `host_port` 0 = a free one. */
  ports: { host_ip: string; host_port: number; guest_port: number }[];
  publish_all: boolean;
  volumes: { name: string; guest: string }[];
  /** The line's own values, for the form it fills on this PC. */
  env: Record<string, string>;
  /** Names in `env` that look like keys. */
  secret_names: string[];
  memory_mb: number | null;
  cpus: number | null;
  restart: string;
  start_with_ducky: boolean;
  options: Record<string, unknown>;
  taken: string[];
  refused: { flag: string; why: string }[];
  left_out: { flag: string; why: string }[];
  /** A folder or file of the PC only the person can answer for. */
  questions: { flag: string; kind: "folder" | "env_file" | "label_file"; source: string; guest: string; ask: string }[];
  /** `$TAG` and the like: named, never expanded. */
  open: { flag: string; name: string; text: string }[];
  notes: string[];
}

/** build_checks.rs: a note, never a refusal. */
export interface SandboxBuildCheck {
  dockerfile: string;
  notes: { rule: string; line: number; why: string; fix: string; text: string }[];
  stops_in_docker: boolean;
  stops_note: string | null;
}

/** stack_jobs.rs: a one-off run; how the job itself ended is in `state` and `exit_code`. */
export interface SandboxStackRun {
  id: string;
  service: string;
  command: string;
  state: string;
  exit_code?: number | null;
  seconds?: number;
  error?: string;
  [more: string]: unknown;
}

/** stack_jobs.rs: a job by a clock. A changed file turns it off and asks again. */
export interface SandboxClockJob {
  name: string;
  /** Its times in words. */
  when: string;
  command: string;
  scheduled: boolean;
  manual: boolean;
  /** The person's yes for exactly this content. */
  on: boolean;
  changed: boolean;
  running: boolean;
  /** Unix seconds. */
  next: number | null;
  last: { at: number; state: string; exit_code: number | null; seconds: number; error: string } | null;
}

/** compose_kube.rs */
export interface SandboxComposeKube {
  stack: string;
  folder: string;
  files: string[];
  counts: Record<string, number>;
  /** Secrets whose value the person puts in. */
  placeholders?: string[];
  /** What has no match in Kubernetes. */
  left_out?: string[];
  [more: string]: unknown;
}

/** templates.rs */
export interface SandboxTemplate {
  id: string;
  name: string;
  note: string;
  /** Unix seconds. */
  made: number;
  arch: string;
  system: string;
  os: string;
  size_bytes: number;
  runtimes: string[];
  folders: string[];
  env_names: string[];
  left_out: string[];
  /** Why a part is missing; "" = whole. */
  problem: string;
  imported: boolean;
  used_by: { chat: string; title: string }[];
  box: boolean;
  /** Why it can't be used on this PC; "" = it can. */
  runs_here: string;
  [more: string]: unknown;
}

/** env_store.rs: names only, a value never comes back. */
export interface SandboxVariables {
  project: string;
  variables: { name: string; secret: boolean }[];
  /** The names that were not saved. */
  refused?: unknown[];
}

/** run_files.rs: changed files that run by themselves on the PC, per checkout. */
export interface SandboxRunFiles {
  worktrees: { path: string; repo?: string; files?: { path: string; when: string; scripts: string[] }[]; text?: string; error?: string }[];
}

/** devcontainer.rs: what a repo's file asks for; `token` goes back with the yes. */
export interface SandboxDevcontainer {
  token: string;
  title: string;
  name: string;
  folder: string;
  workspace: string;
  user: string;
  commands: { name: string; command: string; once: boolean }[];
  features: { name: string; note: string }[];
  [more: string]: unknown;
}

/** Network and disk in bytes a second; null = not known on this system. */
export interface SandboxIo {
  net_in: number | null;
  net_out: number | null;
  disk_read: number | null;
  disk_write: number | null;
}

export interface SandboxUsagePoint extends SandboxIo {
  /** Unix seconds. */
  at: number;
  cpu_percent: number;
  memory_mb: number;
}

/** stats_tool.rs: one row with its line and its marks (starts, stops, memory kills). */
export interface SandboxUsageRow extends SandboxIo {
  name: string;
  kind: string;
  cpu_percent: number;
  memory_mb: number;
  pids: number;
  budget: SandboxBudgetKind;
  series: SandboxUsagePoint[];
  marks: { at: number; name: string; what: string }[];
  [more: string]: unknown;
}

/** stats_tool.rs: `total` is the sum of `rows`, which are heaviest first. */
export interface SandboxUsage {
  range: string;
  at_ms: number;
  /** Containers could be measured. */
  containers: boolean;
  total: SandboxIo & { cpu_percent: number; memory_mb: number; pids: number };
  budgets: { kind: SandboxBudgetKind; memory_mb: number; cpus: number; used_mb: number }[];
  rows: SandboxUsageRow[];
  series: SandboxUsagePoint[];
  vm: unknown;
  pc: unknown;
  history_note: string;
}

/** health_watch.rs */
export interface SandboxHealth {
  internet: { ok: boolean; text: string; fix?: string };
  vm: { [more: string]: unknown };
  disk: { ok: boolean; text: string; free?: number; fix?: string };
  /** What was noticed lately, oldest first. */
  found: { at: number; kind: string; text: string; error: boolean }[];
}

// The shapes below were written before their Rust, from what each feature is to answer.

export interface SandboxHelmRelease {
  name: string;
  namespace?: string;
  chart: string;
  version: string;
  state: string;
  updated: string;
}

export interface SandboxModel {
  id: string;
  name: string;
  size_bytes: number;
  license: string;
  state: "downloading" | "stopped" | "starting" | "running" | "failed";
  memory_mb?: number;
}

export interface SandboxModels {
  models: SandboxModel[];
  /** The local address and the key Ducky made for it. */
  address?: string;
  key?: string;
  job?: { id: string };
}

export interface SandboxBakeTarget {
  name: string;
  state?: SandboxJob["state"];
  tags?: string[];
  error?: string;
}

export interface SandboxKit {
  /** What the repo's file asks for; null = there is no file. */
  asks: Record<string, unknown> | null;
  hash?: string;
  allowed: boolean;
  job?: { id: string };
  note?: string;
}

/** Reserved for S8.11: the dashboard's tab and route. */
export type SandboxTabId = "sandboxes";
export type SandboxView = "rows" | "settings" | "checks" | "jobs" | "recovery";
export interface SandboxRoute {
  tab: SandboxTabId;
  view: SandboxView;
  row_id?: string;
  /** The detail tab to open on the row ("logs", "terminal", "stats", "details"). */
  pane?: string;
}

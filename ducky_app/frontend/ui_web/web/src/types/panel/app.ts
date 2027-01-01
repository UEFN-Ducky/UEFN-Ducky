// The app itself: install, updates, permissions, gateway accounts, duckies, Verse templates.
import type { DuckyOSStorePatchNote } from "./store";

export type AgentMode = "ask" | "plan" | "agent";

export type ChatLayoutMode = "full" | "sidebarHidden";

export interface InstallInfo {
  installed: boolean;
  install_location: string | null;
  install_scope: "user" | "machine" | null;
  registry_version: string | null;
  uninstall_command: string | null;
  quiet_uninstall_command: string | null;
}

/** Settings → App Info "Test network" (frontend/net_access.diagnose); never leaves the PC. */
export interface NetworkTest {
  ok: boolean;
  host: string;
  proxy_mode: "none" | "static" | "pac";
  proxy: string;
  dns: { ok: boolean; ms?: number; ipv4?: number; ipv6?: number; error?: string };
  ipv4: { ok: boolean | null; ms?: number; error?: string };
  ipv6: { ok: boolean | null; ms?: number; error?: string };
  https: { ok: boolean; status?: number; ms?: number; stage?: string; error?: string };
  /** The storage host update downloads come from, and the site's second one when it has one. */
  download?: NetworkDownloadLeg;
  download_alt?: NetworkDownloadLeg;
}

export interface NetworkDownloadLeg {
  ok: boolean;
  host: string;
  error?: string;
  ipv4?: { ok: boolean | null; ms?: number; stage?: string; error?: string };
  ipv6?: { ok: boolean | null; ms?: number; stage?: string; error?: string };
}

export interface AppUpdateStatus {
  local_version: string;
  remote_version: string | null;
  update_available: boolean;
  installed: boolean;
  /** installed = Inno production; portable = loose EXE; dev = UEFN-Ducky-Dev-* */
  channel?: "installed" | "portable" | "dev";
  install_location: string | null;
  install_scope: "user" | "machine" | null;
  installer_url: string | null;
  installer_sha256: string | null;
  release_notes: string | null;
  versions?: DuckyOSStorePatchNote[];
  download_url: string;
  /** none | no_release | up_to_date | update_available | paused | error */
  feed_status?: string;
  /** The feed offers an update pack: installed copies update in the background. */
  update_pack?: boolean;
  error: string | null;
}

/** Background self-update (frontend/update_swap.py). */
export type AutoUpdatePhase = "off" | "idle" | "checking" | "downloading" | "ready" | "switching" | "failed" | "updated";

export interface AutoUpdateStatus {
  phase: AutoUpdatePhase;
  version: string;
  done?: number;
  total?: number;
  error?: string;
  /** Why it hasn't switched yet (phase ready). */
  waiting_for?: string[];
  /** The version it switched from (phase updated). */
  previous?: string;
  /** Downloads in a row that got nothing. */
  failures?: number;
  /** Updating keeps failing here (three tries in a row, or the new version is marked bad): offer the web Setup. */
  offer_setup?: boolean;
}

/** A window's word on being in use, for the switch's idle check. */
export interface UpdateUiReport {
  window: string;
  visible: boolean;
  idle_s: number;
  dirty: number;
  jobs: string[];
}

export interface SavedAgentPermissionDto {
  conv_id: string;
  title: string;
  rule: string;
  label: string;
}

/** One login or API key of a gateway (backend.agent.accounts). `default` is today's key / CLI login. */
export interface GatewayAccountDto {
  id: string;
  label: string;
  kind: "key" | "login";
  active: boolean;
  /** Epoch seconds the limit resets, or null when usable. */
  exhausted_until: number | null;
  /** Logins: the CLI's answer, null while it is still being asked. */
  status?: GatewayAccountStatusDto | null;
  /** Keys: a key is stored for this account. */
  has_key?: boolean;
  /** Keys: the endpoint this key calls instead of the provider's ("" = the provider's). */
  base_url?: string;
  /** Keys: masked key, e.g. `sk-…a1b2`, when the backend sends one. */
  key_hint?: string;
}

export interface GatewayAccountStatusDto {
  loggedIn: boolean;
  email?: string;
  plan?: string;
  /** A hidden browser sign-in is still running. */
  pending?: boolean;
  /** The sign-in is reinstalling a broken CLI first. */
  repairing?: boolean;
  /** Log in found no CLI and is installing it; the table signs in by itself afterwards. */
  installing?: boolean;
  /** The last sign-in failed (timed out or cancelled), or why a signed-in account has no access. */
  error?: string;
  /** "none": signed in, but the provider refuses this account (e.g. Gemini CLI, personal Google). */
  access?: string;
}

/** One usage window of an account (5-hour, weekly, a key's rate limit). */
export interface UsageWindowDto {
  id: string;
  label: string;
  used: number;
  limit: number;
  unit?: string;
  reset?: string;
  readout?: string;
}

export type GatewayAccountResult<T = object> = ({ ok: true } & T) | { ok: false; error: string };

/** A chat's approval mode: ask before changes, accept edits (default), allow everything. */
export type ChatPermissionModeId = "ask" | "edits" | "all";

export interface ChatPermissionModeDto {
  id: ChatPermissionModeId;
  label: string;
  description: string;
  available: boolean;
  /** Why it can't be picked here (empty when available). */
  reason: string;
}

export interface ChatPermissionsDto {
  mode: ChatPermissionModeId;
  label: string;
  /** False when Allow everything comes from the chat that started this run. */
  own: boolean;
  from_title: string;
  agent: string;
  agent_label: string;
  /** False when the agent never asks for approval inside Ducky (its modes are all unavailable). */
  asks: boolean;
  /** For an agent that never asks: what it does instead ("Codex edits files … without asking"). */
  note?: string;
  /** For an agent that never asks: which agents on this PC do ask. */
  hint?: string;
  /** Set when a mode is missing because the agent's plugin is too old. */
  update?: { plugin_id: string; label: string; version: string; from_store: boolean } | null;
  modes: ChatPermissionModeDto[];
  rules: { rule: string; label: string }[];
}

export interface UpdaterResult {
  ok: boolean;
  error: string | null;
  stage: string;
}

export interface UpdateProgress {
  stage: string;
  downloaded_bytes: number;
  total_bytes: number;
  error: string | null;
}

export interface DuckyDto {
  id: string;
  label: string;
  file: string;
  kind: "builtin" | "custom";
  url?: string;
}

export interface DuckyCatalogDto {
  builtin: DuckyDto[];
  custom: DuckyDto[];
  default_style: string;
  custom_base_url?: string;
}

export interface VerseTemplateFileDto {
  path: string;
  content: string;
}

export interface VerseTemplateDto {
  id: string;
  name: string;
  icon: string;
  content: string;
  kind: "custom";
  folder?: string;
  files?: VerseTemplateFileDto[];
}

// Sandbox dashboard contract (S8.4–S8.52): the method list the backend must serve, a reply
// classifier the dashboard uses, and redacted fixtures for every state the dashboard draws.
// Fixtures hold no real paths, tokens or env values: stand-ins until Ducky-Backend serves them.
import type {
  SandboxAnswer,
  SandboxApp,
  SandboxOs,
  SandboxOverview,
  SandboxPage,
  SandboxRefusal,
  SandboxReply,
  SandboxRow,
  SandboxStatus,
} from "./panel";

/** name -> parameters, in api_contract.json's format; every one is registered there, and
 * Ducky-Backend's sandbox/panel.rs serves the dashboard ones (S8.4–S8.52). The rest are the
 * pages' own names and params (views/sandbox/*): never rename one here, the page calls it. */
export const SANDBOX_PANEL_METHODS = {
  sandbox_overview: [],
  sandbox_rows: ["cursor=''", "limit=100", "kind=''"],
  sandbox_settings_get: [],
  sandbox_settings_set: ["settings", "generation"],
  sandbox_checks: [],
  sandbox_logs: ["row_id", "cursor=''", "limit=500"],
  sandbox_terminals: ["row_id=''"],
  sandbox_metrics: ["row_ids", "since=0", "range=''"],
  sandbox_action: ["row_id", "action", "generation"],
  sandbox_preview: ["row_id"],
  sandbox_transfer: ["row_id", "direction", "host_path", "guest_path"],
  sandbox_backup: ["row_id", "label=''"],
  sandbox_backups: ["row_id", "cursor=''", "chat_id=''"],
  sandbox_restore: ["backup_id", "generation"],
  sandbox_inspect: ["row_id"],
  sandbox_jobs: ["cursor=''", "limit=100"],
  sandbox_revisions: ["cursor=''", "limit=100"],
  sandbox_recovery: [],
  sandbox_recover: ["action", "generation"],
  // KubernetesPane (S8.45)
  sandbox_kube_overview: ["project=''", "chat_id=''"],
  sandbox_kube_action: ["action", "args", "generation", "chat_id=''"],
  // RunImage (S8.37)
  sandbox_image_preview: ["ref", "project"],
  sandbox_image_transfer: ["req"],
  sandbox_registry_connect: ["req"],
  sandbox_registry_revoke: ["project", "registry"],
  sandbox_container_create: ["spec", "generation"],
  sandbox_job: ["job_id"],
  sandbox_job_cancel: ["job_id"],
  // TerminalTab (S8.16), Apps menu
  sandbox_shell: ["row_id"],
  sandbox_stop_container: ["conv_id", "name"],
  // BuildsPage: the same as its BUILDS_PANEL_METHODS
  sandbox_build_history: ["cursor=''", "limit=100"],
  sandbox_build_start: ["request"],
  sandbox_build_cancel: ["job_id"],
  sandbox_build_watch: ["job_id"],
  // CheckDialog / EngineBar (S8.34, S8.10), DetailsPane (S8.20), LimitsPopover (S8.23), ImagesPage (S8.12)
  sandbox_check: ["mode"],
  sandbox_check_result: ["id"],
  sandbox_vm_remove: [],
  sandbox_rules: ["conv_id"],
  sandbox_set_budget: ["patch"],
  sandbox_image_remove: ["id", "force=False"],
  // ActivityPane, ComposeProject, InspectPane (S8.43), StoragePage (S8.40)
  sandbox_timeline: ["job_id", "filter=None"],
  sandbox_diagnostic_preview: [],
  sandbox_compose_preview: ["inputs", "chat_id=''"],
  sandbox_service_action: ["service", "action", "chat_id=''", "project=''", "request_id=''", "generation=0"],
  sandbox_files: ["row_id", "path"],
  sandbox_copy_out: ["row_id", "path", "dry_run=False"],
  sandbox_storage_preview: [],
  sandbox_storage_apply: ["preview_id", "ids"],
  // StatsPane (S8.27/S8.33c, props), LimitsPopover (S8.28), StoragePage / VolumesPage (S8.40):
  // the page APIs drop the `sandbox_` prefix (`storage_usage`, `restore_copy`).
  sandbox_pods: ["row_id"],
  sandbox_set_limits: ["row_id", "limits", "force=False"],
  sandbox_storage_usage: [],
  sandbox_restore_copy: ["backup_id", "target_project", "generation", "chat_id=''"],
  // The mounted tab's calls (panel.rs): VM, volumes, compose, networks, processes, clear.
  sandbox_vm_start: [],
  sandbox_vm_stop: [],
  sandbox_volumes: [],
  sandbox_volume_cutover: ["volume_id", "copy_id", "generation"],
  sandbox_volume_remove: ["volume_id", "identity", "generation"],
  sandbox_volume_attach: ["volume", "target", "mode='ro'", "chat_id=''", "path=''"],
  sandbox_volume_detach: ["volume", "target", "chat_id=''"],
  sandbox_delete_volumes: ["row_ids", "generation"],
  sandbox_compose_apply: ["token", "chat_id=''"],
  sandbox_compose_services: [],
  sandbox_compose_files: ["chat_id=''"],
  sandbox_service_publish: ["row_ids", "generation"],
  sandbox_network_join: ["row_ids", "generation"],
  sandbox_network_leave: ["row_ids", "generation"],
  sandbox_processes: ["row_id", "cursor=''", "chat_id=''"],
  sandbox_clear: ["row_ids", "generation"],
  sandbox_os_get: ["chat_id=''"],
  sandbox_os_set: ["os", "chat_id=''"],
  // ActivityPane's RecoveryApi (last-healthy comparison), passed in as props: no page names these.
  sandbox_change_compare: ["project", "service"],
  sandbox_change_propose: ["project", "service", "field"],
  sandbox_change_apply: ["project", "service", "preview_id"],
  sandbox_change_undo: ["project", "service"],
  // The person's own clicks (SandboxSection, CheckDialog): never agent tools.
  walls_enable_wsl: [],
  walls_allow_apparmor: [],
  walls_allow_local: ["conv_id", "on"],
  walls_update_wsl: [],
  wsl_open_settings: [],
} as const satisfies Record<string, readonly string[]>;

/** Reply versions this page understands; a reply's `version` absent = 1. */
export const SANDBOX_REPLY_VERSIONS: readonly number[] = [1];

/** Keys a reply must never carry: the backend keeps credentials and env values to itself.
 * (A bare `token` is allowed: ComposePreview.token is a preview id, not a credential.) */
const SECRET_KEY = /^(secret|password|passwd|access_token|refresh_token|api_?key|access_key|private_key|credentials?|authorization|cookie|env)$/i;

/** Dotted paths of secret-named keys anywhere in a reply ([] = clean). */
export function sandboxSecretFields(value: unknown, at = ""): string[] {
  if (!value || typeof value !== "object") return [];
  return Object.entries(value as Record<string, unknown>).flatMap(([k, v]) => {
    const path = Array.isArray(value) ? `${at}[${k}]` : at ? `${at}.${k}` : k;
    return [...(!Array.isArray(value) && SECRET_KEY.test(k) ? [path] : []), ...sandboxSecretFields(v, path)];
  });
}

export type SandboxReplyState = "ok" | "stale" | "refused" | "forbidden" | "unsupported" | "disconnected";

/** How the dashboard should treat a reply, given the generation it holds (0 = none yet).
 * A newer generation than ours means our rows are stale: refetch before acting. A reply in
 * a version this page doesn't know, or one carrying a secret-named field, is refused. */
export function sandboxReplyState<T>(
  reply: SandboxReply<T> | ({ ok: true; generation?: number; version?: number } & T),
  held: number,
): SandboxReplyState {
  if (!reply.ok) {
    if (reply.code === "stale_generation") return "stale";
    if (reply.code === "forbidden" || reply.code === "unsupported" || reply.code === "disconnected") return reply.code;
    return "refused";
  }
  if (!SANDBOX_REPLY_VERSIONS.includes(reply.version ?? 1)) return "refused";
  if (sandboxSecretFields(reply).length) return "refused";
  return held > 0 && (reply.generation ?? 0) > held ? "stale" : "ok";
}

/** True when a row has no current meter (show "unavailable", keep the row). */
export function sandboxMeterMissing(row: SandboxRow): boolean {
  return !row.meter || row.stale === true;
}

// ── Fixtures ──

const T0 = 1_797_000_000; // a fixed Unix time so snapshots never drift

export const fixtureRow = (over: Partial<SandboxRow> = {}): SandboxRow => ({
  id: "row-web",
  kind: "container",
  name: "web",
  state: "running",
  budget: "containers",
  updated: T0,
  conv_id: "chat-1",
  project: "Demo",
  image: "node:22-alpine",
  ports: [5173],
  limits: { memory_mb: 2048, cpus: 2, enforced_by: "os" },
  meter: { memory_mb: 312, cpu_percent: 4, at: T0 },
  ...over,
});

const budgets: SandboxOverview["budgets"] = [
  { kind: "containers", auto: true, memory_mb: 4096, cpus: 4, used_memory_mb: 312, used_cpus: 1 },
  { kind: "clusters", auto: true, memory_mb: 4096, cpus: 2 },
  { kind: "apps", auto: true, memory_mb: 4096, cpus: 4 },
];

const overview = (over: Partial<SandboxOverview> = {}): SandboxReply<SandboxOverview> => ({
  ok: true,
  generation: 7,
  engine: "running",
  wall: "native",
  os: "windows",
  engine_version: "1.0.0",
  budgets,
  rows: 2,
  supports: ["start", "stop", "restart", "delete", "preview", "terminal", "inspect", "backup", "restore", "transfer"],
  permissions: ["view", "act", "settings", "terminal", "transfer", "backup", "restore", "recover"],
  ...over,
});

const refusal = (code: SandboxRefusal["code"], error: string, fix?: string): SandboxRefusal => ({
  ok: false,
  code,
  error,
  ...(fix ? { fix } : {}),
});

/** The dashboard's states, each an overview reply plus the rows page it shows. */
export const SANDBOX_FIXTURES = {
  success: {
    overview: overview(),
    rows: {
      ok: true,
      generation: 7,
      items: [fixtureRow(), fixtureRow({ id: "row-db", name: "db", image: "postgres:17", ports: [5432] })],
      next_cursor: null,
    } as SandboxReply<SandboxPage<SandboxRow>>,
  },
  /** Engine stopped: saved rows still listed, stale, with no live meter. */
  stopped: {
    overview: overview({ engine: "stopped", engine_version: "", supports: ["start", "delete", "inspect"] }),
    rows: {
      ok: true,
      generation: 7,
      items: [fixtureRow({ state: "stopped", stale: true, meter: null, updated: T0 - 3600 })],
      next_cursor: null,
    } as SandboxReply<SandboxPage<SandboxRow>>,
  },
  /** No reply yet: the dashboard draws placeholders. */
  loading: { overview: null, rows: null },
  forbidden: {
    overview: refusal("forbidden", "This chat may not manage sandboxes.", "Open the dashboard from your own chat."),
    rows: refusal("forbidden", "This chat may not manage sandboxes."),
  },
  disconnected: {
    overview: refusal("disconnected", "Ducky-Backend is not answering.", "Restart Ducky from the tray."),
    rows: refusal("disconnected", "Ducky-Backend is not answering."),
  },
  /** Our generation (6) is older than the saved rows (7). */
  stale: {
    overview: overview(),
    rows: { ok: false, code: "stale_generation", error: "Rows changed; refetch.", generation: 7 } as SandboxRefusal,
  },
} as const;

/** Two pages of rows for cursor tests. */
export const SANDBOX_PAGED_ROWS: SandboxReply<SandboxPage<SandboxRow>>[] = [
  { ok: true, generation: 7, items: [fixtureRow({ id: "r1" }), fixtureRow({ id: "r2" })], next_cursor: "c2" },
  { ok: true, generation: 7, items: [fixtureRow({ id: "r3" })], next_cursor: null },
];

/** sandbox_os_get on Windows with the VM ready and no OS chosen ("" = this PC). */
export const SANDBOX_OS_ANSWER: SandboxAnswer<SandboxOs> = {
  ok: true,
  os: "",
  choices: [
    { id: "ubuntu", label: "Ubuntu" },
    { id: "debian", label: "Debian" },
    { id: "fedora", label: "Fedora" },
    { id: "alpine", label: "Alpine" },
  ],
  pc: "windows",
  vm_ready: true,
};

/** Legacy shapes the chat context panel and Apps menu still read; must keep type-checking. */
export const LEGACY_SANDBOX_STATUS: SandboxStatus = {
  ok: true,
  exists: true,
  path: "<sandbox>",
  size_mb: 12,
  size_warning: false,
  programs: [{ pid: 4242, name: "web", started: T0, ports: { http: 5173 }, alive: true, listening: [5173] }],
  pictures: [],
};

export const LEGACY_SANDBOX_APP: SandboxApp = {
  conv_id: "chat-1",
  name: "web",
  chat: "Build a todo app",
  running: true,
  pid: 4242,
  ports: [5173],
  launched: T0,
  picture: "",
};

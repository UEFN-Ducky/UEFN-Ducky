// Sandbox dashboard contract (S8.4–S8.52): the method list the backend must serve, a reply
// classifier the dashboard uses, and redacted fixtures for every state the dashboard draws.
// Fixtures hold no real paths, tokens or env values: stand-ins until Ducky-Backend serves them.
import type {
  PanelApi,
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

/** The methods with one feature file each (panel.rs's catalog from `sandbox_debug_shell` to
 * `sandbox_reset`, in its order). SANDBOX_NEW_ANSWERS below has a sample answer for each. */
export const SANDBOX_NEW_METHODS = {
  sandbox_debug_shell: ["row_id"],
  sandbox_gpu: ["action", "chat_id=''", "project=''"],
  sandbox_devices: ["action", "device=''", "chat_id=''"],
  sandbox_image_search: ["query"],
  sandbox_image_scan: ["image"],
  sandbox_image_sbom: ["image", "save_to=''"],
  sandbox_image_signature: ["image"],
  sandbox_signature_rules: ["action", "image=''", "identity=''", "chat_id=''"],
  sandbox_allowed_images: ["action", "pattern=''", "chat_id=''"],
  sandbox_base_updates: ["refresh=False"],
  sandbox_build_secrets: ["action", "name=''", "value=''"],
  sandbox_build_ssh: ["action", "path=''"],
  sandbox_build_cache: ["action", "repo=''", "chat_id=''"],
  sandbox_watch: ["project", "on", "chat_id=''"],
  sandbox_helm: ["action", "args", "chat_id=''"],
  sandbox_place: ["action", "folder=''"],
  sandbox_vm_disk: ["action", "gb=0"],
  sandbox_sync: ["action", "folder=''", "chat_id=''"],
  sandbox_project_move: ["action", "project", "target=''"],
  sandbox_schedule: ["action", "rule=None"],
  sandbox_backup_schedule: ["action", "volume_id=''", "rule=None"],
  sandbox_autostart: ["project", "on"],
  sandbox_net_rules: ["action", "rules=None", "chat_id=''"],
  sandbox_slow_vm: ["on=None"],
  sandbox_own_distro: ["action", "distro=''"],
  sandbox_own_machine: ["action", "chat_id=''", "own=None"],
  sandbox_models: ["action", "args=None"],
  sandbox_vm_migrate: [],
  sandbox_all_logs: ["cursor=''", "limit=500", "filter=None"],
  sandbox_log_save: ["row_id", "options=None"],
  sandbox_file_write: ["row_id", "path", "text", "seen=''"],
  sandbox_file_delete: ["row_id", "path", "confirm=''"],
  sandbox_file_mkdir: ["row_id", "path"],
  sandbox_folder_copy: ["row_id", "direction", "host_path", "guest_path", "confirm=''", "chat_id=''"],
  sandbox_file_changes: ["row_id"],
  sandbox_container_state: ["row_id", "action", "signal=''"],
  sandbox_container_rename: ["row_id", "name"],
  sandbox_container_save_image: ["row_id", "tag", "changes=None"],
  sandbox_container_edit: ["row_id", "spec", "generation"],
  sandbox_run_line: ["line"],
  sandbox_env_file: ["path", "chat_id=''"],
  sandbox_volume_create: ["name", "project", "chat_id=''", "note=''"],
  sandbox_volume_clone: ["volume_id", "name"],
  sandbox_volume_empty: ["volume_id", "identity", "backup=True"],
  sandbox_volume_files: ["volume_id", "path=''", "action=''", "text=''", "seen=''"],
  sandbox_volume_export: ["volume_id"],
  sandbox_volume_import: ["volume_id", "identity"],
  sandbox_image_detail: ["image"],
  sandbox_image_tag: ["action", "image", "tag=''"],
  sandbox_build_insight: ["job_id"],
  sandbox_build_check: ["request"],
  sandbox_bake: ["action", "request"],
  sandbox_stack_job: ["project", "service", "command", "chat_id=''", "start_needed=False"],
  sandbox_stack_jobs: ["action", "project", "job=''", "chat_id=''"],
  sandbox_stack_scale: ["project", "service", "copies", "chat_id=''"],
  sandbox_init_project: ["action", "chat_id=''", "choices=None"],
  sandbox_compose_kube: ["project", "chat_id=''"],
  sandbox_cluster_options: ["action", "options=None", "chat_id=''"],
  sandbox_cluster_forward: ["action", "target=''", "chat_id=''"],
  sandbox_kubeconfig: ["action", "chat_id=''"],
  sandbox_network_edit: ["action", "network", "options=None"],
  sandbox_proxy: ["action", "values=None"],
  sandbox_certs: ["action", "id=''"],
  sandbox_mirrors: ["action", "values=None"],
  sandbox_open_port: ["action", "row_id", "port=0"],
  sandbox_usage: ["range=''"],
  sandbox_notices: ["action", "values=None"],
  sandbox_diagnostics_save: ["parts"],
  sandbox_templates: ["action", "args=None", "chat_id=''"],
  sandbox_kit: ["action", "args=None", "chat_id=''"],
  sandbox_snapshots: ["action", "id=''", "label=''"],
  sandbox_keys: ["action", "args=None", "chat_id=''"],
  sandbox_connections: ["chat_id=''", "cursor=''", "check=''"],
  sandbox_extra_folders: ["action", "folder=''", "chat_id=''"],
  sandbox_env: ["action", "args=None", "chat_id=''"],
  sandbox_run_files: ["chat_id=''"],
  sandbox_runtimes: ["action", "language=''", "version=''"],
  sandbox_devcontainer: ["action", "args=None", "chat_id=''"],
  sandbox_engine_door: ["action"],
  sandbox_ssh_door: ["action", "chat_id=''"],
  sandbox_health: [],
  sandbox_reset: ["action"],
} as const satisfies Record<string, readonly string[]>;

/** name -> parameters, in api_contract.json's format; every one is registered there, and
 * Ducky-Backend's sandbox/panel.rs serves the dashboard ones (S8.4–S8.52). The rest are the
 * pages' own names and params (views/sandbox/*): never rename one here, the page calls it. */
export const SANDBOX_PANEL_METHODS = {
  sandbox_overview: [],
  sandbox_rows: ["cursor=''", "limit=100", "kind=''"],
  sandbox_settings_get: [],
  sandbox_settings_set: ["settings", "generation"],
  sandbox_checks: [],
  sandbox_logs: ["row_id", "cursor=''", "limit=500", "since=''", "until=''"],
  sandbox_terminals: ["row_id=''"],
  sandbox_metrics: ["row_ids", "since=0", "range=''"],
  sandbox_action: ["row_id", "action", "generation"],
  sandbox_preview: ["row_id"],
  sandbox_transfer: ["row_id", "direction", "host_path", "guest_path", "replace=False", "chat_id=''"],
  sandbox_backup: ["row_id", "label=''"],
  sandbox_backups: ["row_id", "cursor=''", "chat_id=''"],
  sandbox_restore: ["backup_id", "generation"],
  sandbox_inspect: ["row_id"],
  sandbox_jobs: ["cursor=''", "limit=100"],
  sandbox_revisions: ["cursor=''", "limit=100", "project=''", "compare=None"],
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
  sandbox_shell: ["row_id", "options=None"],
  sandbox_stop_container: ["conv_id", "name"],
  // BuildsPage: the same as its BUILDS_PANEL_METHODS
  sandbox_build_history: ["cursor=''", "limit=100"],
  sandbox_build_start: ["request", "chat_id=''"],
  sandbox_build_cancel: ["job_id"],
  sandbox_build_watch: ["job_id", "cursor=''"],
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
  sandbox_file_open: ["row_id", "path"],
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
  ...SANDBOX_NEW_METHODS,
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
    // A flag (`secret: true`) says what a name is; it holds nothing.
    return [...(!Array.isArray(value) && typeof v !== "boolean" && SECRET_KEY.test(k) ? [path] : []), ...sandboxSecretFields(v, path)];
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

type NewAnswers = { [K in keyof typeof SANDBOX_NEW_METHODS]: Awaited<ReturnType<NonNullable<PanelApi[K]>>> };

const job = { id: "tab-7", state: "running" as const, started: T0 };
const MB = 1024 * 1024;
const DIGEST = `sha256:${"4f".repeat(32)}`;
const IO = { net_in: 2100000, net_out: 300000, disk_read: null, disk_write: null };
const SIGNER = { identity: "https://github.com/example/app/release.yml", issuer: "https://github.com" };

/** Methods whose feature had no Rust answer yet when the samples were written: these shapes are
 * what the feature is to answer. Compare each with its real answer, then take it off this list. */
export const SANDBOX_UNPROVEN: readonly (keyof NewAnswers)[] = [
  "sandbox_debug_shell", "sandbox_helm", "sandbox_models", "sandbox_vm_migrate", "sandbox_container_edit", "sandbox_bake", "sandbox_diagnostics_save", "sandbox_kit",
];

/** One good answer per method, with the keys its Rust file sends (but see SANDBOX_UNPROVEN). */
export const SANDBOX_NEW_ANSWERS: NewAnswers = {
  sandbox_debug_shell: { ok: true, session_id: "term-1", ws_url: "ws://127.0.0.1:52000", wall: "linux_vm", title: "debug" },
  sandbox_gpu: { ok: true, state: "ready", gpu: "NVIDIA RTX 4070", driver: "576.80", memory_mb: 12282, allowed: false, set_up_again: false },
  sandbox_devices: {
    ok: true,
    devices: [
      {
        id: "fuse",
        use_for: "mount disk images inside the container",
        means: "Programs in this project's containers could talk to the file system part of the Linux VM's kernel, to show a disk image as a folder.",
        allowed: true,
      },
      {
        id: "kvm",
        use_for: "run virtual machines and emulators inside the container",
        means:
          "Programs in this project's containers could start virtual machines of their own, with direct use of the processor's virtualization. They could also use a lot of processor time and memory.",
        allowed: false,
      },
      {
        id: "tun",
        use_for: "make a VPN tunnel inside the container",
        means: "Programs in this project's containers could make network tunnels of their own, such as a VPN.",
        allowed: false,
      },
    ],
    note: "Containers that already exist stay as they are. Make them again to use the change.",
  },
  sandbox_image_search: { ok: true, rows: [{ name: "postgres", description: "The PostgreSQL object-relational database system", stars: 14000, official: true }] },
  sandbox_image_scan: {
    ok: true,
    database: "2026-12-24T01:30:00Z",
    findings: [{ id: "CVE-2026-0001", severity: "critical", package: "openssl", version: "3.0.1", fix: ["3.0.15"] }],
  },
  sandbox_image_sbom: {
    ok: true,
    image: "alpine:3.25",
    image_id: DIGEST,
    total: 1,
    kinds: [{ kind: "apk", count: 1 }],
    licenses: [{ license: "MIT", count: 1 }],
    packages: [{ name: "musl", version: "1.2.5", kind: "apk", license: "MIT" }],
    truncated: false,
  },
  sandbox_image_signature: { ok: true, state: "signed", digest: DIGEST, signers: [SIGNER], ...SIGNER },
  sandbox_signature_rules: { ok: true, state: "signed", digest: DIGEST, signers: [SIGNER], ...SIGNER, expected: SIGNER },
  sandbox_allowed_images: { ok: true, images: ["docker.io/library/*"] },
  sandbox_base_updates: { ok: true, checked: T0, stale: false, items: [{ image: "shop:1", job: "image-build-chat-1-2", base: "node:24-slim", state: "update", said: "node:24-slim has a newer build than shop:1 uses." }] },
  sandbox_build_secrets: { ok: true, secrets: ["npm", "pypi"] },
  sandbox_build_ssh: { ok: true, name: "id_ed25519-2", keys: ["id_ed25519", "id_ed25519-2"] },
  sandbox_build_cache: { ok: true, write: ["ghcr.io/example/shop-cache"] },
  sandbox_watch: {
    ok: true,
    projects: [
      {
        project: "shop",
        on: true,
        rules: [{ service: "web", action: "sync", path: "work/shop/web", target: "/src/web" }],
        actions: [{ at: T0 * 1000, service: "web", action: "sync", files: ["App.jsx"], count: 1, ok: true, error: "" }],
        problem: "",
      },
    ],
  },
  sandbox_helm: { ok: true, releases: [{ name: "web", namespace: "default", chart: "web", version: "1.4.0", state: "deployed", updated: "2026-12-24 10:00:00" }] },
  sandbox_place: { ok: true, folder: "/data/ducky", missing: null, job: null, old: { bytes: 31000 * MB } },
  sandbox_vm_disk: {
    ok: true,
    disk: { size_mb: 61440, used_mb: 12288, file_mb: 34816, slack_mb: 22528, measured_at: T0, live: true },
    containers: ["web"],
    shrink_stops: true,
    setting_gb: 60,
    min_gb: 13,
    max_gb: 1024,
    job: null,
  },
  sandbox_sync: {
    ok: true,
    folders: [{ id: "s1", name: "web", folder: "work/web", files: 90112, links: 0, bytes: 1200 * MB, state: "watching", behind: false, problems: [], conflicts: [], used_by: ["shop-web"] }],
  },
  sandbox_project_move: { ok: true, job: { id: "move-1", action: "export", state: "running", step: "db-data", done: 1, total: 4, error: "", result: null } },
  sandbox_schedule: { ok: true, rule: { mode: "off", days: 60, build_hours: 48, gb: 20 }, start: { mode: "off", days: 60, build_hours: 48, gb: 20 }, last: null },
  sandbox_backup_schedule: {
    ok: true,
    schedule: {
      volume_id: "ducky-vol-chat-1.shop.db", volume: "db", project: "shop", chat_id: "chat-1",
      rule: { every: "day", keep: 7, stop: true }, running: false, next: T0 + 36000, due_since: null, awake: true,
      last: { at: T0, id: "db-1-ab12cd34", size_mb: 12, stopped: ["shop/db"], note: "" }, failed: null,
    },
  },
  sandbox_autostart: { ok: true, projects: [{ project: "ducky-ab12-shop", name: "shop", chat_id: "chat-1", on: false }] },
  sandbox_net_rules: {
    ok: true,
    projects: [{ chat_id: "chat-1", mode: "listed", allow: ["*.npmjs.org", "github.com"], block: ["telemetry.example.com"], words: "Only 2 names", gate: true }],
    ready: [{ id: "npm", label: "npm", names: ["registry.npmjs.org"] }],
  },
  sandbox_slow_vm: { ok: true, needed: false, on: false, slow: false, virtualization_fix: "", qemu_fix: "" },
  sandbox_own_distro: { ok: true, distros: [{ name: "Ubuntu-24.04", running: false, tools: null, linked: false, line: null }] },
  sandbox_own_machine: {
    ok: true,
    own: false,
    text: "Its own Linux with its own kernel, containers, disk and users. The Kubernetes cluster stays shared.",
    left: [{ chat_id: "chat-9", title: "My shop", volumes: ["shop_db"], why: "it holds saved data" }],
  },
  sandbox_models: { ok: true, models: [{ id: "example/small/q4.gguf", name: "small", size_bytes: 1100 * MB, license: "apache-2.0", state: "stopped" }] },
  sandbox_vm_migrate: { ok: true, job },
  sandbox_all_logs: {
    ok: true,
    items: [
      { at: T0, stream: "stdout", text: "GET /cart", source: "row-web", name: "web" },
      { at: T0, stream: "stderr", text: "slow query", source: "row-db", name: "db" },
    ],
    sources: [
      { id: "row-web", name: "web", group: "shop", kind: "container", chat: "chat-1", running: true },
      { id: "row-db", name: "db", group: "shop", kind: "container", chat: "chat-1", running: true },
    ],
    next_cursor: "c2",
  },
  sandbox_log_save: { ok: true, job: { id: "save-1", state: "done", path: "shop-api.log", lines: 310000, bytes: 48 * MB } },
  sandbox_file_write: { ok: true, seen: "4f4f" },
  sandbox_file_delete: { ok: true, preview: true, text: "Delete /app/cache: 212 files, 40 MB", path: "/app/cache", files: 212, folders: 3, bytes: 40 * MB, confirm: "9f2c" },
  sandbox_file_mkdir: { ok: true, path: "/app/new" },
  sandbox_folder_copy: { ok: true, job: { id: "copy-1", state: "running", text: "web to /app/web", bytes: 40 * MB, done_bytes: 0, result: null } },
  sandbox_file_changes: {
    ok: true,
    groups: [{ folder: "/var/log", text: "/var/log: 1 added", added: 1, changed: 0, deleted: 0, files: [{ path: "/var/log/app.log", change: "added" }] }],
    total: 1,
    truncated: false,
    left_out: ["/data"],
    note: "Volumes and mounts are not looked at: /data.",
  },
  sandbox_container_state: { ok: true, name: "shop", row_id: "stack:chat-1/shop", state: "paused", containers: ["shop-web", "shop-db"], text: "shop paused: 2 services, 410 MB still held", memory_mb: 410 },
  sandbox_container_rename: { ok: true, name: "mail-test", row_id: "row-mail", container: "ducky-ab12-auto-3", text: "auto-3 is now mail-test" },
  sandbox_container_save_image: { ok: true, name: "api", row_id: "row-api", not_in_it: ["db-data"], env_left_out: [], warning: "Every file in it is saved.", image: "api:fixed" },
  sandbox_container_edit: { ok: true },
  sandbox_run_line: {
    ok: true,
    reading: {
      image: "postgres:17",
      name: "",
      args: null,
      workdir: "",
      ports: [{ host_ip: "127.0.0.1", host_port: 5432, guest_port: 5432 }],
      publish_all: false,
      volumes: [],
      env: { PGDATA: "/data" },
      secret_names: [],
      memory_mb: null,
      cpus: null,
      restart: "",
      start_with_ducky: false,
      options: {},
      taken: ["-p", "-e"],
      refused: [{ flag: "--privileged", why: "Never allowed in Ducky." }],
      left_out: [{ flag: "-d", why: "Ducky does it already." }],
      questions: [],
      open: [],
      notes: [],
    },
  },
  sandbox_env_file: { ok: true, variables: [{ name: "LOG_LEVEL", value: "debug", secret: false }], problems: [] },
  sandbox_volume_create: { ok: true, volume: "shop/uploads", id: "ducky-vol-1" },
  sandbox_volume_clone: { ok: true, job },
  sandbox_volume_empty: { ok: true, job },
  sandbox_volume_files: {
    ok: true,
    volume_id: "ducky-vol-1",
    name: "db-data",
    project: "shop",
    bytes: 1200 * MB,
    busy: true,
    stops: ["shop/db"],
    users: [{ container: "shop-db", service: "shop/db", image: "postgres:17", ports: ["5432"], path: "/var/lib/postgresql/data", writes: true, running: true }],
    at: { kind: "text", path: "/pgdata/PG_VERSION", text: "17\n", size: 3, truncated: false, seen: null },
  },
  sandbox_volume_export: { ok: true, job },
  sandbox_volume_import: { ok: true, job },
  sandbox_image_detail: {
    ok: true,
    image: {
      id: DIGEST,
      name: "docker.io/library/postgres:17",
      digest: DIGEST,
      tags: ["docker.io/library/postgres:17"],
      size: 438 * MB,
      platform: "linux/amd64",
      foreign: false,
      created: T0,
      command: ["postgres"],
      entrypoint: ["docker-entrypoint.sh"],
      ports: ["5432/tcp"],
      env: [{ name: "PG_MAJOR", value: "17", hidden: false }],
      labels: [],
      user: "",
      folder: "/",
      layers: [{ step: "RUN apt-get install", size: 212 * MB, largest: true }],
      used_by: [{ row_id: "row-db", name: "shop/db", container: "shop-db-1", stack: "shop", state: "running", conv_id: "chat-1" }],
      own: false,
    },
  },
  sandbox_image_tag: { ok: true, tags: ["api:dev", "ghcr.io/example/api:1.4"], note: null },
  sandbox_build_insight: {
    ok: true,
    insight: {
      build: 2,
      tag: "shop:1",
      result: "succeeded",
      seconds: 98,
      timed: true,
      parallel: false,
      steps: [
        { stage: "", number: 1, line: 1, text: "FROM node:24-alpine", kind: "pull", seconds: 2, cached: true, error: null },
        { stage: "", number: 2, line: 4, text: "COPY . .", kind: "copy", seconds: 96, cached: false, error: null },
      ],
      all_cached: false,
      miss: { step: 1, files: ["README.md"], again: 1, seconds: 96, text: "COPY . . missed the cache: README.md changed" },
      compare: null,
      bases: [{ name: "docker.io/library/node:24-alpine", digest: DIGEST }],
      downloads: [],
      dockerfile: null,
      log: [],
      log_truncated: false,
    },
    note_text: null,
    recent: [{ build: 2, seconds: 98, result: "succeeded", started: T0 }],
  },
  sandbox_build_check: {
    ok: true,
    dockerfile: "work/shop/Dockerfile",
    notes: [{ rule: "JSONArgsRecommended", line: 9, why: "CMD in shell form gets no stop signal.", fix: "Write CMD as a JSON list.", text: "line 9: CMD in shell form gets no stop signal. Write CMD as a JSON list." }],
    stops_in_docker: false,
    stops_note: null,
  },
  sandbox_bake: { ok: true, targets: [{ name: "api", state: "done" }, { name: "web", state: "failed", error: "line 12" }] },
  sandbox_stack_job: { ok: true, run: { id: "r1", service: "api", command: "npm run migrate", state: "done", exit_code: 0 } },
  sandbox_stack_jobs: {
    ok: true,
    jobs: [
      {
        name: "import",
        when: "every day 03:00",
        command: "npm run import",
        scheduled: true,
        manual: false,
        on: true,
        changed: false,
        running: false,
        next: T0 + 3600,
        last: { at: T0, state: "done", exit_code: 0, seconds: 12, error: "" },
      },
    ],
  },
  sandbox_stack_scale: { ok: true, stack: "ducky-ab12-shop", service: "worker", copies: 3, memory_mb: 1536 },
  sandbox_init_project: { ok: true, files: [{ name: "Dockerfile", text: "FROM node:24-alpine\n", exists: false }], notes: [], token: "9f2c" },
  sandbox_compose_kube: { ok: true, stack: "shop", folder: "work/shop-kube", files: ["web.yaml", "db.yaml"], counts: { deployments: 2, pods: 0, services: 2, claims: 1, config: 0, secrets: 1 } },
  sandbox_cluster_options: {
    ok: true,
    version: "1.37.0",
    nodes: 1,
    versions: ["1.37.0", "1.36.4", "1.35.8", "1.34.11"],
    max_nodes: 4,
    need_mb: [2048, 3072, 4096, 5120],
    budget_mb: 4096,
    cluster: null,
    running: false,
  },
  sandbox_cluster_forward: { ok: true, ports: [{ target: "default/service/web:80", name: "web", port: 80, local: 52110, url: "http://127.0.0.1:52110" }] },
  sandbox_kubeconfig: { ok: true, context: null },
  sandbox_network_edit: { ok: true, network: "team" },
  sandbox_proxy: {
    ok: true,
    downloads: { mode: "auto", url: "", user: "", signed_in: false, now: "System proxy proxy.example:8080" },
    vm: { mode: "same", url: "", user: "", signed_in: false, now: "System proxy proxy.example:8080" },
    skip: ["*.example.local"],
    containers: false,
  },
  sandbox_certs: { ok: true, certs: [{ id: "ab12", name: "Example Root CA", until: "2031-05-01", expired: false, from_file: false, on: false }] },
  sandbox_mirrors: { ok: true, mirrors: [{ registry: "docker.io", address: "mirror.example/dockerhub", http: false, fallback: true, user: "", signed_in: false }] },
  sandbox_open_port: { ok: true, service: "web", running: true, ports: [{ port: 8080, pc_port: 49213, how: "create", listening: true, name: null, asked: false, lan: null }] },
  sandbox_usage: {
    ok: true,
    range: "1h",
    at_ms: T0 * 1000,
    containers: true,
    total: { cpu_percent: 4, memory_mb: 312, pids: 12, ...IO },
    budgets: [
      { kind: "containers", memory_mb: 4096, cpus: 4, used_mb: 312 },
      { kind: "clusters", memory_mb: 4096, cpus: 2, used_mb: 0 },
      { kind: "apps", memory_mb: 4096, cpus: 4, used_mb: 0 },
    ],
    rows: [
      {
        name: "chat-1/web", kind: "container", cpu_percent: 4, memory_mb: 312, pids: 12, ...IO, budget: "containers",
        series: [{ at: T0, cpu_percent: 4, memory_mb: 312, ...IO }], marks: [{ at: T0 - 60, name: "web", what: "start" }],
      },
    ],
    series: [{ at: T0, cpu_percent: 4, memory_mb: 312, ...IO }],
    vm: null,
    pc: null,
    history_note: "",
  },
  sandbox_notices: {
    ok: true,
    notices: [{ id: 1, row: "row-worker", kind: "crash", text: "worker keeps crashing: 6 times in 10 minutes, exit 1", error: true, count: 6, at_ms: T0 * 1000, job: "" }],
    switches: [{ id: "crash", label: "A container that crashes", on: true }],
  },
  sandbox_diagnostics_save: { ok: true, path: "ducky-sandbox-2026-12-22.zip", bytes: 184320 },
  sandbox_templates: {
    ok: true,
    templates: [
      {
        id: "t1", name: "web-tools", note: "Node 24 and Playwright", made: T0, arch: "amd64", system: "windows", os: "", image_id: "", size_bytes: 1100 * MB, runtimes: ["node"],
        folders: ["work/tools"], env_names: [], rules: { network: "open", allow: [], block: [] }, left_out: [], problem: "", imported: false, replaced: false, used_by: [], box: false, runs_here: "",
      },
    ],
    default: "",
    not_in_it: "volumes",
  },
  sandbox_kit: { ok: true, asks: { runtimes: ["node"], ports: [5173] }, hash: "9f2c", allowed: false },
  sandbox_snapshots: {
    ok: true,
    snapshots: [{ id: "s1", label: "before-6.3", at: T0, size_bytes: 12100 * MB, engine: "6.2.1", older: false }],
    engine: "6.2.1",
    vm: true,
    stops: ["web"],
    stops_token: "9f2c",
    needs_bytes: 12100 * MB,
    free_bytes: 90000 * MB,
    holds_keys: "A snapshot holds everything in the VM.",
    trouble: "",
  },
  sandbox_keys: {
    ok: true,
    keys: [{ id: "k1", name: "OPENAI_API_KEY", hosts: ["api.openai.com"], header: "Authorization", read_only: false, hidden: true, from: "", allowed: true, seen: "9f2c" }],
    gate: false,
    masking: "Best effort.",
  },
  sandbox_connections: {
    ok: true,
    items: [{ address: "registry.npmjs.org", port: 443, verdict: "allowed", rule: "allowed by *.npmjs.org", count: 212, first: T0 - 600, last: T0 }],
    next_cursor: "",
    total: 1,
    unseen: [],
  },
  sandbox_extra_folders: { ok: true, folder: { path: "/data/assets", guest: "/extra/assets", links_out: 0, problem: null }, limit: "A hard link can't be told from a file." },
  sandbox_env: { ok: true, project: "", variables: [{ name: "LOG_LEVEL", secret: false }] },
  sandbox_run_files: {
    ok: true,
    worktrees: [{ path: "work/shop", repo: "shop", files: [{ path: "package.json", when: "on install", scripts: ["postinstall"] }], text: "1 changed file runs by itself: package.json (postinstall)" }],
  },
  sandbox_runtimes: {
    ok: true,
    items: [
      { language: "node", title: "Node", versions: [{ version: "24.21.0", bytes: 180 * MB, current: true, update: null, used_by: [{ chat: "chat-1", title: "Build a todo app" }] }], offered: ["24.21.0"], image: null },
    ],
    total_bytes: 180 * MB,
    adding: [],
  },
  sandbox_devcontainer: { ok: true, job_id: "12", name: "python-app" },
  sandbox_engine_door: { ok: true, on: false, note: "off: turn it on under Developer tools" },
  sandbox_ssh_door: { ok: true, path: "work", editors: [{ id: "code", name: "VS Code" }], ssh: null },
  sandbox_health: {
    ok: true,
    internet: { ok: true, text: "This PC reaches the internet." },
    vm: { state: "running" },
    disk: { ok: true, text: "The free space isn't known." },
    found: [{ at: T0, kind: "clock", text: "Clock was 7 h behind after sleep: set.", error: false }],
  },
  sandbox_reset: {
    ok: true,
    restart: { text: "Restart stops the Linux VM and starts it again." },
    clean: { text: "Clean removes unused images.", images: [{ name: "shop:1", bytes: 180 * MB }], stopped: [], kept: [] },
    start_over: { text: "Start over deletes everything.", volumes: [], sandboxes: 2, templates: [], stays: ["your projects"] },
  },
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

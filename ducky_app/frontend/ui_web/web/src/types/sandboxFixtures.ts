// Sandbox dashboard contract (S8.4–S8.52): the method list the backend must serve, a reply
// classifier the dashboard uses, and redacted fixtures for every state the dashboard draws.
// Fixtures hold no real paths, tokens or env values: stand-ins until Ducky-Backend serves them.
import type {
  SandboxApp,
  SandboxOverview,
  SandboxPage,
  SandboxRefusal,
  SandboxReply,
  SandboxRow,
  SandboxStatus,
} from "./panel";

/** name -> parameters, in api_contract.json's format. Registered there once Rust serves each
 * (test_no_orphan_methods fails on a contract method nothing answers). */
export const SANDBOX_PANEL_METHODS = {
  sandbox_overview: [],
  sandbox_rows: ["cursor=''", "limit=100", "kind=''"],
  sandbox_settings_get: [],
  sandbox_settings_set: ["settings", "generation"],
  sandbox_checks: [],
  sandbox_logs: ["row_id", "cursor=''", "limit=500"],
  sandbox_terminals: ["row_id=''"],
  sandbox_metrics: ["row_ids", "since=0"],
  sandbox_action: ["row_id", "action", "generation"],
  sandbox_preview: ["row_id"],
  sandbox_transfer: ["row_id", "direction", "host_path", "guest_path"],
  sandbox_backup: ["row_id", "label=''"],
  sandbox_backups: ["row_id", "cursor=''"],
  sandbox_restore: ["backup_id", "generation"],
  sandbox_inspect: ["row_id"],
  sandbox_jobs: ["cursor=''", "limit=100"],
  sandbox_revisions: ["cursor=''", "limit=100"],
  sandbox_recovery: [],
  sandbox_recover: ["action", "generation"],
} as const satisfies Record<string, readonly string[]>;

export type SandboxReplyState = "ok" | "stale" | "refused" | "forbidden" | "unsupported" | "disconnected";

/** How the dashboard should treat a reply, given the generation it holds (0 = none yet).
 * A newer generation than ours means our rows are stale: refetch before acting. */
export function sandboxReplyState<T>(reply: SandboxReply<T>, held: number): SandboxReplyState {
  if (!reply.ok) {
    if (reply.code === "stale_generation") return "stale";
    if (reply.code === "forbidden" || reply.code === "unsupported" || reply.code === "disconnected") return reply.code;
    return "refused";
  }
  return held > 0 && reply.generation > held ? "stale" : "ok";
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

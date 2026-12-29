// The Sandbox tab's calls: each page's and card's own API object, built from the panel API, and
// the wire rows as the tab keeps them. A method this Ducky doesn't serve yet answers
// `unsupported` with a fix, never a crash.
import { getApi } from "../../hooks/usePanelApi";
import type {
  SandboxCheck,
  SandboxInspection,
  SandboxJob,
  SandboxLogLine,
  SandboxPage,
  SandboxRefusal,
  SandboxReply,
  SandboxRow,
} from "../../types/panel";
import { CHAT_ATTACH_TARGET } from "../../utils/osFileDrag";
import { ActivityApiError, type ActivityApi, type ActivityJob, type DiagnosticPart, type RecoveryApi } from "./ActivityPane";
import type { AllLogsPageApi } from "./AllLogsPage";
import type { AllowedImagesCardApi } from "./AllowedImagesCard";
import type { BuildFieldApis, BuildRecord, BuildsApi, BuildsPageProps } from "./BuildsPage";
import type { CheckApi } from "./CheckDialog";
import type { ClusterOptionsApi } from "./ClusterOptions";
import type { ConnectionsCardApi } from "./ConnectionsCard";
import type { ActionResult, ApplyResult, ApplyStage, ComposeApi, ComposePreview, ServiceState } from "./ComposeProject";
import type { SandboxRules } from "./DetailsPane";
import type { DevicesAnswer, DevicesCardApi } from "./DevicesCard";
import type { DistroPickerApi } from "./DistroPicker";
import type { EditContainerApi } from "./EditContainer";
import type { GpuCardApi } from "./GpuCard";
import type { HelmCardApi } from "./HelmCard";
import type { ImageDetailApi } from "./ImageDetail";
import type { BaseUpdate, ImagesPageApi } from "./ImagesPage";
import type { InitProjectApi } from "./InitProject";
import type { Counted, HostPick, InspectApi, InspectWriteApi } from "./InspectPane";
import type { SetBudget, SetLimits } from "./LimitsPopover";
import type { LocationDialogApi } from "./LocationDialog";
import type { LogSaveReply, LogSaveRequest, LogsReply, LogsRequest } from "./LogsPane";
import type { MoveDialogApi } from "./MoveDialog";
import type { OsPickerApi, OwnMachineApi } from "./OsPicker";
import { logRow, plainCluster, plainImage, plainName } from "./plainName";
import type { PortsCardApi } from "./PortsCard";
import type { ProxyCardApi } from "./ProxyCard";
import type { ResetDialogApi } from "./ResetDialog";
import type { Revision, RevisionsCardApi } from "./RevisionsCard";
import type { RuntimesCardApi } from "./RuntimesCard";
import type { ScanPaneApi } from "./ScanPane";
import type { ScheduleCardApi } from "./ScheduleCard";
import type { SettingsPageApi } from "./SettingsPage";
import type { SignatureChipApi } from "./SignatureChip";
import type { SlowVmNoticeApi } from "./SlowVmNotice";
import type { SnapshotsCardApi } from "./SnapshotsCard";
import type { CreateRefusal, RunImageApi } from "./RunImage";
import type { MetricsFetch, PodFigure, PodsFetch } from "./StatsPane";
import type { StorageApi } from "./StoragePage";
import type { SyncCardApi } from "./SyncCard";
import type { TemplatesPageApi } from "./TemplatesPage";
import type { VolumesApi } from "./VolumesPage";

// ponytail: stops after 50 pages of 100 rows; page in the list itself if a PC ever holds more.
export const MAX_PAGES = 50;

export class CallError extends Error {
  fix?: string;
  constructor(refusal: Pick<SandboxRefusal, "error" | "fix">) {
    super(refusal.error);
    this.fix = refusal.fix;
  }
}

export type Refused = { ok: false; code?: string; error?: string; fix?: string };
export const refused = (r: unknown): r is Refused => !!r && typeof r === "object" && (r as { ok?: unknown }).ok === false;
/** A sandbox refusal (has a `code`), as opposed to a page result that is itself `ok: false`. */
const isRefusal = (r: unknown): r is SandboxRefusal => refused(r) && typeof r.code === "string";

export const isRunning = (r: SandboxRow) => r.state === "running" || r.state === "starting";

// ── Wire rows: `sandbox_rows` lists each container as a `service` row; what it belongs to is in `detail` ──

/** Id prefix of a project row the tab makes from its containers; `sandbox_action` takes it as one compose job. */
export const STACK_ID = "stack:";

export type Health = "healthy" | "unhealthy" | "starting";

/** A container on a network, as the network's row lists it. */
export interface NetMember {
  id: string;
  conv_id: string;
  container: string;
  /** Its compose project; '' for a lone container. */
  project: string;
  /** Its compose service; the container's name for a lone one. */
  name: string;
  running: boolean;
  ports: number[];
  /** Names other containers on this network reach it by. */
  aliases: string[];
  /** Ports it listens on inside, published or not. */
  containerPorts: number[];
  /** Compose services it starts after. */
  dependsOn: string[];
}
/** A row as the tab keeps it: a container's or project's health, a network's members. */
export type NetMemberRow = SandboxRow & { members?: NetMember[]; health?: Health; container?: string };

interface WireDetail {
  project?: string;
  service?: string;
  /** The name its chat gave a lone container. */
  given?: string;
  pod?: string;
  cluster?: string;
  box?: boolean;
  infra?: boolean;
  image?: string;
  ports?: number[];
  networks?: string[];
  health?: Health | null;
  network_details?: { name: string; aliases?: string[] }[];
  container_ports?: number[];
  depends_on?: string[];
}

/** A project's health from its containers': any unhealthy is unhealthy, then starting, then healthy. */
export function rollUpHealth(health: readonly (Health | undefined)[]): Health | undefined {
  return (["unhealthy", "starting", "healthy"] as const).find((h) => health.includes(h));
}

/** Podman's default bridge: every lone container is on it, so it says nothing about who talks to whom. */
const DEFAULT_NET = "podman";

/** A wire row as the tab keeps it. `sandbox_rows` sends `last_seen_ms`, never `updated` (a page that
 *  dated it threw "Invalid time value"), and `stale` is its list's age: a row the engine says runs
 *  is live, whatever that age. */
export function wireRow(r: SandboxRow): SandboxRow {
  const ms = (r as { last_seen_ms?: unknown }).last_seen_ms;
  const updated = Number.isFinite(r.updated) ? r.updated : typeof ms === "number" && Number.isFinite(ms) ? ms / 1000 : 0;
  return { ...r, updated, stale: !!r.stale && !isRunning(r) };
}

/** The rows as the tab shows them: a compose project is one `stack` row over its `container` rows
 *  (named by service, with image and ports), and each network is a row listing its members.
 *  Ducky's own box, a pod's or a cluster's containers stay as sent. */
export function fromWire(wire: readonly SandboxRow[]): SandboxRow[] {
  const items = wire.map(wireRow);
  const out: SandboxRow[] = [];
  const stacks = new Map<string, SandboxRow>();
  const nets = new Map<string, NetMember[]>();
  for (const r of items) {
    const raw = (r as { detail?: unknown }).detail;
    if (r.kind !== "service" || typeof raw !== "string") {
      // Its meter goes by the engine's name.
      out.push(r.kind === "cluster" ? ({ ...r, name: plainCluster(r.name), container: r.name } as NetMemberRow) : r);
      continue;
    }
    let d: WireDetail = {};
    try {
      d = (JSON.parse(raw) as WireDetail | null) ?? {};
    } catch {
      // ponytail: unreadable detail; the row shows as a lone container.
    }
    if (d.box || d.infra || d.pod || d.cluster) {
      out.push(r);
      continue;
    }
    const ports = d.ports ?? [];
    const row: NetMemberRow = {
      ...r, kind: "container", name: d.given || plainName(r.name, r.conv_id), container: r.name, image: d.image || undefined, ports, health: d.health ?? undefined,
    };
    if (d.project) {
      const id = `${STACK_ID}${r.conv_id ?? ""}/${d.project}`;
      const stack = stacks.get(id) ?? { ...r, id, kind: "stack", name: plainName(d.project, r.conv_id), project: d.project, image: undefined, ports: [], meter: undefined, limits: undefined };
      stack.ports = [...new Set([...(stack.ports ?? []), ...ports])].sort((a, b) => a - b);
      if (r.state === "running") stack.state = "running";
      stacks.set(id, stack);
      Object.assign(row, { parent_id: id, project: d.project, name: d.service || row.name });
    }
    out.push(row);
    for (const net of d.networks ?? []) {
      if (net === DEFAULT_NET) continue;
      const aliases = d.network_details?.find((n) => n.name === net)?.aliases ?? [];
      nets.set(net, [...(nets.get(net) ?? []), {
        id: r.id, conv_id: r.conv_id ?? "", container: r.name, project: d.project ?? "", name: row.name, running: r.state === "running", ports,
        aliases: aliases.filter((a) => a !== row.name && a !== r.name && !r.id.startsWith(a)), containerPorts: d.container_ports ?? [], dependsOn: d.depends_on ?? [],
      }]);
    }
  }
  for (const stack of stacks.values()) {
    const health = rollUpHealth(out.filter((c) => c.parent_id === stack.id).map((c) => (c as NetMemberRow).health));
    out.push(health ? ({ ...stack, health } as NetMemberRow) : stack);
  }
  for (const [name, members] of nets) {
    const convs = [...new Set(members.map((m) => m.conv_id))];
    const first = items.find((r) => r.id === members[0].id)!;
    const net: NetMemberRow = {
      id: name, kind: "network", name: plainName(name), state: "running", budget: first.budget, updated: first.updated, stale: first.stale,
      conv_id: convs.length === 1 ? convs[0] : undefined, members,
    };
    out.push(net);
  }
  return out;
}

/** Chats with a cluster or Kubernetes rows: a cluster row, or a container of a pod or a cluster. */
export function kubeChats(rows: readonly SandboxRow[]): string[] {
  const kube = (r: SandboxRow) => {
    if (r.kind === "cluster") return true;
    const raw = (r as { detail?: unknown }).detail;
    if (typeof raw !== "string") return false;
    try {
      const d = JSON.parse(raw) as WireDetail | null;
      return !!(d?.pod || d?.cluster);
    } catch {
      return false;
    }
  };
  return [...new Set(rows.filter(kube).map((r) => r.conv_id ?? "").filter(Boolean))];
}

// ── Calls ──

/** A Start / Stop / Restart answers its tab job at once (a restart can take 45 s, past the
 *  call's 30 s); this follows it with `sandbox_job` and answers how it ended. Any other
 *  answer is returned as it is. */
export async function followTabJob(
  answer: unknown,
  read: (id: string) => Promise<unknown>,
  waitMs = 1000,
  maxPolls = 600,
  signal?: AbortSignal,
): Promise<unknown> {
  const job = (answer as { job?: { id?: unknown; state?: string } } | null)?.job;
  if (!job || typeof job.id !== "string" || !job.id.startsWith("tab-") || job.state !== "running") return answer;
  for (let i = 0; i < maxPolls; i++) {
    await new Promise((done) => setTimeout(done, waitMs));
    // The tab closed: stop asking (it went on for up to 10 minutes); the job itself runs on.
    if (signal?.aborted) return { ok: true };
    const now = ((await read(job.id).catch(() => null)) as { job?: { state?: string; error?: string; result?: unknown } } | null)?.job;
    if (now && now.state !== "running") return now.result ?? { ok: now.state === "done", error: now.error };
  }
  return { ok: false, error: "It is still running; the rows show it when it ends." };
}

/** A phone's or browser's call answers `undefined` when the connection dropped (usePanelApi). */
const NO_ANSWER: Refused = { ok: false, code: "disconnected", error: "Ducky did not answer.", fix: "Check the connection to your PC, then try again." };

/** A browser's own words for a request that never arrived. */
const NO_CONNECTION = /failed to fetch|networkerror|load failed|network request failed/i;
/** A failed call as the pages show it: never the browser's raw text, always what to do next. */
export const plainFailure = (e: unknown): CallError | Error =>
  NO_CONNECTION.test(e instanceof Error ? e.message : String(e)) ? new CallError({ error: NO_ANSWER.error!, fix: NO_ANSWER.fix }) : e instanceof Error ? e : new Error(String(e));

/** {@link plainFailure} as the refusal a page keeps. */
export function failedCall(e: unknown): { ok: false; code: "disconnected"; error: string; fix?: string } {
  const why = plainFailure(e);
  return { ok: false, code: "disconnected", error: why.message, fix: why instanceof CallError ? why.fix : undefined };
}

/** Calls a panel method by name; one this build doesn't serve answers `unsupported`, a call that
 *  got no answer `disconnected`: a page never reads a field of nothing. */
export function panelCall<T>(name: string, ...args: unknown[]): Promise<T> {
  const fn = (getApi() as unknown as Record<string, unknown> | null)?.[name];
  if (typeof fn === "function") {
    return Promise.resolve((fn as (...a: unknown[]) => unknown)(...args)).then(
      (r) => (r === undefined ? NO_ANSWER : r) as T,
      (e: unknown) => {
        if (NO_CONNECTION.test(e instanceof Error ? e.message : String(e))) return NO_ANSWER as T;
        throw e;
      },
    );
  }
  const what = name.replace(/^(sandbox|walls|wsl)_/, "").replace(/_/g, " ");
  return Promise.resolve({ ok: false, code: "unsupported", error: `This Ducky can't do "${what}" yet.`, fix: "Update Ducky." } as T);
}

export async function unwrap<T>(p: Promise<unknown>): Promise<T> {
  const r = await p;
  if (refused(r)) throw new CallError({ error: r.error ?? "The sandbox refused.", fix: r.fix });
  return r as T;
}

/** The engine bar's Start. A VM still on its way (`setting_up`) is an answer, not a failed call. */
export async function startVm(): Promise<unknown> {
  const r = await panelCall<unknown>("sandbox_vm_start");
  return isRefusal(r) && r.code === "setting_up" ? r : unwrap(Promise.resolve(r));
}

/** Every row there is, page by page, as the tab keeps them. */
export async function fetchAllRows(): Promise<{ all: SandboxRow[]; gen: number }> {
  const all: SandboxRow[] = [];
  let cursor = "";
  let gen = 0;
  for (let page = 0; page < MAX_PAGES; page++) {
    const reply = await panelCall<SandboxReply<SandboxPage<SandboxRow>>>("sandbox_rows", cursor, 100, "");
    if (!reply.ok) throw new CallError(reply);
    all.push(...reply.items);
    gen = reply.generation;
    if (!reply.next_cursor) break;
    cursor = reply.next_cursor;
  }
  return { all: fromWire(all), gen };
}

const sleep = (ms: number, signal: AbortSignal) =>
  new Promise<void>((resolve) => {
    const t = setTimeout(resolve, ms);
    signal.addEventListener("abort", () => (clearTimeout(t), resolve()), { once: true });
  });

/** Lines asked per `sandbox_logs` call. */
export const LOGS_LIMIT = 500;

/** LogsPane's asks on `sandbox_logs(row_id, cursor, limit, since, until)`: the first ask
 * (`offset: -1`) is the tail (an empty cursor), `next` is the cursor, `from` and `until` are the
 * call's own two times (sent when one is set), and `since` drops lines already shown. */
export async function panelFetchLogs(req: LogsRequest, _signal?: AbortSignal): Promise<LogsReply> {
  const reply = await panelCall<SandboxReply<SandboxPage<SandboxLogLine>>>("sandbox_logs", logRow(req), req.next ?? "", LOGS_LIMIT,
    ...(req.from || req.until ? [req.from ?? "", req.until ?? ""] : []));
  if (!reply.ok) return { ok: false, error: reply.error };
  const since = req.since;
  return { ok: true, lines: since === undefined ? reply.items : reply.items.filter((l) => l.at > since), next: reply.next_cursor };
}

export const NO_STACK_CONTAINERS = "This project has no containers now, so there is no log to show. Start it first.";

/** A stack keeps no log of its own: its Logs are its services' containers', each asked by its own
 *  row. Copies of one service go by their container's name. */
export function stackLogs(services: readonly SandboxRow[]) {
  const names = services.map((s) =>
    services.some((o) => o !== s && o.name === s.name) ? plainName((s as NetMemberRow).container ?? s.id, s.conv_id) : s.name);
  const rowOf = (service?: string) => services[Math.max(0, names.indexOf(service ?? ""))]?.id;
  return {
    names,
    async fetchLogs({ service, ...req }: LogsRequest, signal?: AbortSignal): Promise<LogsReply> {
      const rowId = rowOf(service);
      return rowId ? panelFetchLogs({ ...req, rowId }, signal) : { ok: false, error: NO_STACK_CONTAINERS };
    },
    async saveLog({ service, ...req }: LogSaveRequest, signal: AbortSignal): Promise<LogSaveReply> {
      const rowId = rowOf(service);
      return rowId ? (await import("./LogsPane")).panelSaveLog({ ...req, rowId }, signal) : { ok: false, error: NO_STACK_CONTAINERS };
    },
  };
}

export const NO_CHAT_FOR_BUILD = "Pick a sandbox on the Sandboxes page first: a build reads its files from that chat's folder.";

/** The Builds page's calls; `chat` is whose sandbox a build reads its folder from. */
export const makeBuildsApi = (chat: () => string): BuildsApi => ({
  history: () => panelCall("sandbox_build_history", "", 100),
  async start(request) {
    const chatId = chat();
    if (!chatId) return { ok: false, code: "invalid", error: NO_CHAT_FOR_BUILD };
    return panelCall<SandboxReply<{ build: BuildRecord }>>("sandbox_build_start", request, chatId);
  },
  cancel: (jobId) => panelCall("sandbox_build_cancel", jobId),
  // ponytail: polls sandbox_build_watch every second; a push stream can replace it later.
  async watch(jobId, onUpdate, signal) {
    while (!signal.aborted) {
      const r = await panelCall<SandboxReply<{ build: BuildRecord }>>("sandbox_build_watch", jobId);
      if (!r.ok) throw new CallError(r);
      onUpdate(r.build);
      if (r.build.status !== "queued" && r.build.status !== "running") return;
      await sleep(1000, signal);
    }
  },
});

export const NO_CHAT_FOR_COMPOSE = "Pick a project, or open the Sandbox tab from a chat, to preview a Compose file.";

/** Asks of a preview that answers `setting_up` (3 s apart: about 10 minutes, a first compose download). */
const SETUP_ASKS = 200;

/** `sandbox_compose_apply`'s answer: one journaled job per changed service (`project_services::answer`). */
type ApplyJobs = { ok: true; jobs: { job: { id: number | string; resource: string; state: string } }[] };

/** The Compose page's API. Preview and apply carry the asking chat: the backend reads files only in
 * that chat's sandbox and refuses a preview without it. `chat_id` goes as the call's second argument
 * (the handler reads a top-level `chat_id`; it binds once the method table lists `chat_id=''`) and
 * inside `inputs` too. With no chat nothing is sent. */
export function makeComposeApi(chat: () => string, waitMs = 3000): ComposeApi {
  const noChat = () => new CallError({ error: NO_CHAT_FOR_COMPOSE });
  return {
    async preview(inputs, signal) {
      const chatId = chat();
      if (!chatId) throw noChat();
      // The first preview sets compose up in the machine and answers `setting_up` until it worked: ask again.
      for (let i = 0; ; i++) {
        const r = await panelCall<ComposePreview | SandboxRefusal>("sandbox_compose_preview", { ...inputs, chat_id: chatId }, chatId);
        if (!(isRefusal(r) && (r.code as string) === "setting_up") || i >= SETUP_ASKS || signal?.aborted) return unwrap(Promise.resolve(r));
        await sleep(waitMs, signal ?? new AbortController().signal);
      }
    },
    async apply(token, onStage) {
      const chatId = chat();
      if (!chatId) throw noChat();
      const r = await panelCall<ApplyResult | SandboxRefusal | ApplyJobs>("sandbox_compose_apply", token, chatId);
      // A stale preview is `stale_generation` with `stale: true`: the page previews again.
      if (isRefusal(r) && !(r as { stale?: boolean }).stale) throw new CallError(r);
      return r.ok && "jobs" in r ? followApplyJobs(r.jobs, onStage, waitMs) : (r as ApplyResult);
    },
    watch: {
      status: () => stacksApi.watch("", null, chat()),
      set: (project, on) => stacksApi.watch(project, on, chat()),
    },
    stackActions: {
      job: (project, service, command, chatId) => stacksApi.job(project, service, command, chatId ?? chat()),
      jobs: (action, project, job = "", chatId) => stacksApi.jobs(action, project, job, chatId ?? chat()),
      scale: (project, service, copies, chatId) => stacksApi.scale(project, service, copies, chatId ?? chat()),
      toKube: (project, chatId) => stacksApi.toKube(project, chatId ?? chat()),
    },
    services: async () => (await unwrap<{ services: ServiceState[] }>(panelCall("sandbox_compose_services"))).services,
    // `sandbox_compose_files(chat_id)`: the chat's compose files under its sandbox, chat last (and only).
    async files() {
      const chatId = chat();
      if (!chatId) throw noChat();
      const r = await unwrap<{ files?: { path: string }[]; truncated?: boolean }>(panelCall("sandbox_compose_files", chatId));
      return { files: (r.files ?? []).map((f) => f.path).filter(Boolean), truncated: !!r.truncated };
    },
    // The project's chat goes last (`service`, `action`, `chat_id=''`): the backend refuses a change with no chat.
    async serviceAction(service, action) {
      const chatId = chat();
      if (!chatId) throw noChat();
      const r = await panelCall<ActionResult | SandboxRefusal>("sandbox_service_action", service, action, chatId);
      if (isRefusal(r)) throw new CallError(r);
      return r;
    },
  };
}

/** Follows each service's job with `sandbox_job` to its end, telling the page as each starts and ends.
 *  The first that fails is the apply's failure. */
async function followApplyJobs(jobs: ApplyJobs["jobs"], onStage: (s: ApplyStage) => void, waitMs: number): Promise<ApplyResult> {
  for (const { job } of jobs) {
    let state = job.state;
    let error: string | undefined;
    onStage({ service: job.resource, step: "start", status: "running" });
    for (let i = 0; (state === "queued" || state === "running") && i < 600; i++) {
      await new Promise((done) => setTimeout(done, waitMs));
      const now = ((await panelCall<{ job?: { state?: string; error?: string } }>("sandbox_job", String(job.id)).catch(() => null))?.job);
      if (now?.state) ({ state, error } = { state: now.state, error: now.error ?? undefined });
    }
    const ok = state === "done" || state === "succeeded";
    onStage({ service: job.resource, step: "start", status: ok ? "done" : "failed" });
    if (!ok) {
      const message = state === "queued" || state === "running" ? "It is still running; the rows show it when it ends." : error || state;
      return { ok: false, failure: { service: job.resource, message, irreversible: [] } };
    }
  }
  return { ok: true };
}

/** An Inspect answer: its own fields with no `ok`, or `unavailable` with why it can't be read now. */
async function inspected<T>(p: Promise<unknown>): Promise<T> {
  const r = await unwrap<T & { unavailable?: unknown }>(p);
  if (typeof r?.unavailable === "string") throw new CallError({ error: `This can't be read now: ${r.unavailable}.` });
  return r;
}

const inspectApi: InspectApi = {
  async summary(rowId) {
    const s = await inspected<SandboxInspection>(panelCall("sandbox_inspect", rowId));
    return { image: plainImage(s.image ?? ""), digest: s.digest ?? "", health: s.health ?? "none", has_shell: s.has_shell !== false, mounts: s.mounts ?? [] };
  },
  processes: (rowId, cursor) => inspected(panelCall("sandbox_processes", rowId, cursor)),
  listDir: (rowId, path) => inspected(panelCall("sandbox_files", rowId, path)),
  readFile: (rowId, path) => inspected(panelCall("sandbox_files", rowId, path)),
  copyPreview: (rowId, path) => inspected(panelCall("sandbox_copy_out", rowId, path, true)),
  copyOut: (rowId, path) => inspected(panelCall("sandbox_copy_out", rowId, path, false)),
};

/** Changes inside a container, each the person's own click. */
function makeInspectWriteApi(chatId: string): InspectWriteApi {
  const picks = (r: { files?: { path: string; name: string; kind?: string }[] } | null): HostPick[] =>
    (r?.files ?? []).map((f) => ({ path: f.path, name: f.name, ...(f.kind === "folder" ? { dir: true } : {}) }));
  return {
    pickFiles: async () => picks(await unwrap(panelCall("pick_workflow_files", "any", true))),
    // The window's own drop handler opens or imports a file; this target tells it the page takes it.
    holdDrop: (over) => void panelCall("set_import_drop_target", over ? CHAT_ATTACH_TARGET : "").catch(() => undefined),
    droppedPaths: async (names) => picks(await unwrap(panelCall("consume_dropped_file_paths", names))),
    copyIn: (rowId, hostPath, guestPath, replace) => filesApi.copyIn(rowId, "in", hostPath, guestPath, replace || undefined),
    async copyFolder(rowId, hostPath, guestDir, confirm) {
      type Copy = Counted & { job?: { id: string; state: string; text?: string; result?: Counted | null } };
      let r = await filesApi.copyFolder<Copy>(rowId, "in", hostPath, guestDir, confirm || undefined);
      const id = r.ok ? r.job?.id : undefined;
      // Asked by its id until it ended: a big folder takes longer than one call may.
      while (id && r.ok && r.job?.state === "running") {
        await new Promise((done) => setTimeout(done, 1000));
        r = await filesApi.copyFolder<Copy>(rowId, "status", hostPath, guestDir, id, chatId);
      }
      if (!id || !r.ok) return r;
      return r.job?.result ?? { ok: true, text: r.job?.text ?? "" };
    },
    remove: (rowId, path, confirm) => filesApi.remove(rowId, path, confirm || undefined),
    mkdir: (rowId, path) => filesApi.mkdir(rowId, path),
    changes: (rowId) => unwrap(filesApi.changes(rowId)),
    editor: {
      open: (rowId, path) => unwrap(filesApi.open(rowId, path)),
      save: (rowId, path, text, seen) => unwrap(filesApi.write(rowId, path, text, seen)),
    },
  };
}

/** Why a row's processes aren't read: its chat isn't known. */
export const NO_ROW_CHAT = "This row's chat isn't known, so Ducky can't read inside it from here.";

/** Details' Inspect API for one row: `sandbox_processes` carries the row's chat last (`row_id`, `cursor=''`, `chat_id=''`). */
export function makeInspectApi(chatId: string): InspectApi {
  return {
    ...inspectApi,
    write: makeInspectWriteApi(chatId),
    processes: (rowId, cursor) =>
      chatId ? inspected(panelCall("sandbox_processes", rowId, cursor ?? "", chatId)) : Promise.reject(new CallError({ error: NO_ROW_CHAT })),
  };
}

/** The Volumes page's calls; `chat` is whose sandbox a volume made by hand belongs to. */
export const makeVolumesApi = (chat: () => string): VolumesApi => ({
  inventory: () => panelCall("sandbox_volumes"),
  backup: (volumeId) => panelCall("sandbox_backup", volumeId),
  restore_copy: (backupId, project, gen) => panelCall("sandbox_restore_copy", backupId, project, gen),
  job: (jobId) => panelCall("sandbox_job", jobId),
  cancel: (jobId) => panelCall("sandbox_job_cancel", jobId),
  cutover: (volumeId, copyId, gen) => panelCall("sandbox_volume_cutover", volumeId, copyId, gen),
  remove: (volumeId, identity, gen) => panelCall("sandbox_volume_remove", volumeId, identity, gen),
  attach: (volumeId, target, mode, chatId, path) => panelCall("sandbox_volume_attach", volumeId, target, mode, chatId, path),
  detach: (volumeId, target, chatId) => panelCall("sandbox_volume_detach", volumeId, target, chatId),
  restore: (backupId, gen) => volumeToolsApi.restore(backupId, gen),
  backups: (volumeId, cursor) => panelCall("sandbox_backups", volumeId, cursor),
  schedule: {
    all: () => volumeToolsApi.schedule("get"),
    get: (volumeId) => volumeToolsApi.schedule("get", volumeId),
    set: (volumeId, rule) => volumeToolsApi.schedule("set", volumeId, rule),
    tryNow: (volumeId) => volumeToolsApi.schedule("try", volumeId),
  },
  create: (name, project, note) => volumeToolsApi.create(name, project, chat(), note || undefined),
  files: {
    facts: (volumeId) => volumeToolsApi.files(volumeId),
    look: (volumeId, path) => volumeToolsApi.files(volumeId, path),
    save: (volumeId, path, text, seen) => volumeToolsApi.files(volumeId, path, "write", text, seen),
    remove: (volumeId, path) => volumeToolsApi.files(volumeId, path, "delete"),
    download: (volumeId, path) => volumeToolsApi.files(volumeId, path, "copy_out"),
    clone: (volumeId, name) => volumeToolsApi.clone(volumeId, name),
    // The backend keeps a backup unless told not to.
    empty: (volumeId, identity, backup) => volumeToolsApi.empty(volumeId, identity, backup ? undefined : false),
    exportFile: (volumeId) => volumeToolsApi.exportFile(volumeId),
    importFile: (volumeId, name) => volumeToolsApi.importFile(volumeId, name),
    backups: (volumeId) => panelCall("sandbox_backups", volumeId),
    job: (jobId) => panelCall("sandbox_job", jobId),
    cancel: (jobId) => panelCall("sandbox_job_cancel", jobId),
  },
});

export const makeStorageApi = (chat: () => string): StorageApi => ({
  ...makeVolumesApi(chat),
  vm_disk: {
    read: () => dataApi.disk("read"),
    resize: (gb) => dataApi.disk("resize", gb),
    shrink: () => dataApi.disk("shrink"),
  },
  storage_usage: () => panelCall("sandbox_storage_usage"),
  storage_preview: () => panelCall("sandbox_storage_preview"),
  storage_apply: (previewId, ids) => panelCall("sandbox_storage_apply", previewId, ids),
});

const RUN_IMAGE_METHODS = [
  "sandbox_image_preview", "sandbox_image_transfer", "sandbox_registry_connect", "sandbox_registry_revoke",
  "sandbox_container_create", "sandbox_job", "sandbox_job_cancel", "sandbox_preview",
  "sandbox_run_line", "sandbox_image_search", "sandbox_build_secrets", "sandbox_vm_start", "pick_workflow_files",
] as const;
/** The backend's words (`signatures.rs`) when a project's list doesn't have the image. */
const NOT_ALLOWED = /list of allowed images/;
export const NO_CHAT_FOR_CREATE = "Open the Sandbox tab from a chat to run an image.";

/** What Run image asks the shell for. */
export interface RunImageEnv {
  /** The chat it creates for ('' when none). */
  chatId(): string;
  generation(): number;
  reload(): void;
  /** The project's list of allowed images refused `image`: the shell offers to allow it. */
  notAllowed?(image: string): void;
}

/** RunImage's API. Create carries the owning chat (the backend refuses one without it) and maps the
 * backend's `{name, state}` to the row `sandbox_rows` lists for it; the rest pass straight through. */
export function makeRunImageApi(env: RunImageEnv): RunImageApi {
  const api = Object.fromEntries(
    RUN_IMAGE_METHODS.map((name) => [name, (...args: unknown[]) => panelCall(name, ...args)]),
  ) as unknown as RunImageApi;
  api.sandbox_env_file = (path) => runApi.envFile(path, env.chatId());
  api.sandbox_container_create = async (spec, generation) => {
    const chat = env.chatId();
    if (!chat) return { ok: false, code: "invalid", error: NO_CHAT_FOR_CREATE };
    const r = await panelCall<{ name?: string; state?: string } | CreateRefusal>("sandbox_container_create", { ...spec, chat_id: chat }, generation);
    if (refused(r)) {
      if (NOT_ALLOWED.test(r.error ?? "")) env.notAllowed?.(spec.image);
      return r as CreateRefusal;
    }
    const name = (r as { name?: string }).name ?? spec.name;
    const { all } = await fetchAllRows().catch(() => ({ all: [] as SandboxRow[] }));
    const containers = all.filter((x) => x.kind === "container" && (x.name === name || (x as NetMemberRow).container === name));
    const row = containers.find((x) => x.conv_id === chat) ?? containers[0];
    const rowId = row?.id ?? "";
    env.reload(); // list again so the new row shows
    const now = Date.now() / 1000;
    // RunImage tracks a job after create (it reads job.state); the backend's create is already settled.
    const job: SandboxJob = { id: `create:${rowId || name}`, row_id: rowId, action: "start", state: "done", started: now, ended: now };
    return { ok: true, generation: env.generation(), row_id: rowId, job };
  };
  return api;
}

/** The OS picker's calls for one chat, never without one. They go positionally (`sandbox_os_get(chat_id)`,
 * `sandbox_os_set(os, chat_id)`): the panel binds them by name. */
export const makeOsPickerApi = (chatId: string): OsPickerApi => ({
  get: () => panelCall("sandbox_os_get", chatId),
  set: (os) => panelCall("sandbox_os_set", os, chatId),
});

/** The Own machine switch's calls for one chat; `remove` names the deleted chat whose machine is left. */
export const makeOwnMachineApi = (chatId: string): OwnMachineApi => ({
  get: () => panelCall("sandbox_own_machine", "get", chatId),
  set: (own) => panelCall("sandbox_own_machine", "set", chatId, own),
  remove: (left) => panelCall("sandbox_own_machine", "remove", left),
});

export const checkApi: CheckApi = {
  start: (mode) => panelCall("sandbox_check", mode),
  result: (id) => panelCall("sandbox_check_result", id),
};

export const panelMetrics: MetricsFetch = (rowIds, since, range) => panelCall("sandbox_metrics", rowIds, since, range);
export const panelPods: PodsFetch = async (rowId) => (await unwrap<{ pods: PodFigure[] }>(panelCall("sandbox_pods", rowId))).pods;
export const panelRules = (convId: string) => unwrap<SandboxRules>(panelCall("sandbox_rules", convId));
export const panelSetBudget: SetBudget = (patch) => panelCall("sandbox_set_budget", patch);
export const panelSetLimits: SetLimits = (rowId, limits, force = false) => panelCall("sandbox_set_limits", rowId, limits, force);

const activityError = (r: Refused) => new ActivityApiError(r.code === "disconnected" ? "offline" : r.code === "not_found" ? "not_found" : "failed", r.error ?? "Failed");
async function activityUnwrap<T>(p: Promise<unknown>): Promise<T> {
  const r = await p;
  if (refused(r)) throw activityError(r);
  return r as T;
}
export function toActivityJob(j: SandboxJob): ActivityJob {
  const phase = j.state === "queued" ? "queued" : j.state === "running" ? "active" : "finished";
  return {
    id: j.id,
    kind: j.action,
    label: j.error ? `${j.action}: ${j.error}` : j.action,
    phase,
    queuedAt: j.started * 1000,
    startedAt: j.state === "queued" ? undefined : j.started * 1000,
    endedAt: j.ended ? j.ended * 1000 : undefined,
    progress: j.progress === undefined ? undefined : { done: Math.round(j.progress * 100), total: 100 },
    outcome: j.state === "done" ? "ok" : j.state === "failed" ? "failed" : j.state === "cancelled" ? "cancelled" : undefined,
    cancellable: phase !== "finished",
    retry: j.state === "failed" && j.row_id ? {} : undefined,
  };
}
/** Recovery (last healthy comparison): sandbox_change_* take the project too, so two chats with a
 * same-named service stay apart; the pane names only the service, the selected row gives the project. */
export function makeRecoveryApi(project: () => string): RecoveryApi {
  return {
    compare: (service) => activityUnwrap(panelCall("sandbox_change_compare", project(), service)),
    propose: (service, field) => activityUnwrap(panelCall("sandbox_change_propose", project(), service, field)),
    apply: (service, previewId) => activityUnwrap(panelCall("sandbox_change_apply", project(), service, previewId)),
    undo: (service) => activityUnwrap(panelCall("sandbox_change_undo", project(), service)),
  };
}
export function makeActivityApi(generation: () => number, project: () => string): ActivityApi {
  let jobs: SandboxJob[] = [];
  return {
    async jobs() {
      const page = await activityUnwrap<SandboxPage<SandboxJob>>(panelCall("sandbox_jobs", "", 100));
      jobs = page.items;
      return { jobs: jobs.map(toActivityJob), partial: page.next_cursor !== null };
    },
    async cancel(jobId) {
      await activityUnwrap(panelCall("sandbox_job_cancel", jobId));
    },
    // Runs the failed job's action again on its row; the backend refuses a second launch.
    async retry(jobId) {
      const job = jobs.find((j) => j.id === jobId);
      if (!job?.row_id || job.action === "recover") throw new ActivityApiError("not_found", "That job can't be retried here.");
      const r = await activityUnwrap<{ job: SandboxJob }>(panelCall("sandbox_action", job.row_id, job.action, generation()));
      return { jobId: r.job.id };
    },
    notices: {
      list: () => activityUnwrap(watchingApi.notices("list")),
      set: (id, on) => activityUnwrap(watchingApi.notices("set", { [id]: on })),
      clear: () => activityUnwrap(watchingApi.notices("clear")),
      front: (on) => watchingApi.notices("front", on),
    },
    diagnosticParts: async () => (await activityUnwrap<{ parts: DiagnosticPart[] }>(watchingApi.saveDiagnostics([]))).parts,
    saveDiagnostics: (parts) => activityUnwrap(watchingApi.saveDiagnostics(parts)),
    timeline: (jobId, filter) => activityUnwrap(panelCall("sandbox_timeline", jobId, filter)),
    diagnosticPreview: () => activityUnwrap(panelCall("sandbox_diagnostic_preview")),
    async checkPc() {
      const { checks } = await activityUnwrap<{ checks: SandboxCheck[] }>(panelCall("sandbox_checks"));
      return { items: checks.map((c) => ({ id: c.id, ok: c.status === "pass" || c.status === "skipped", text: c.detail ? `${c.label}: ${c.detail}` : c.label, fix: c.fix })) };
    },
    recovery: makeRecoveryApi(project),
  };
}

// ── One adapter per method group: arguments in `sandbox/panel.rs` CATALOG order, answers as sent ──
// (a refusal is `{ok: false, code, error, fix}`; a card hides itself on `unsupported`).

/** This PC's folder window; null = closed without a choice. */
export async function pickFolder(): Promise<string | null> {
  const r = await panelCall<{ folder?: string; error?: string }>("pick_workflow_folder");
  if (r?.error && !r.folder) throw new CallError({ error: r.error });
  return r?.folder || null;
}
/** This PC's file window, one file; null = closed without a choice. */
export async function pickFile(): Promise<string | null> {
  const r = await panelCall<{ files?: { path: string }[]; error?: string }>("pick_workflow_files", "any", false);
  if (r?.error && !r.files?.length) throw new CallError({ error: r.error });
  return r?.files?.[0]?.path || null;
}

/** A panel method as a function; `A` names its arguments in the catalog's order. Trailing ones
 *  left undefined aren't sent: the router refuses more arguments than the catalog lists. */
const method = <A extends unknown[]>(name: string) => <T = unknown>(...args: A): Promise<T> => {
  const given: unknown[] = [...args];
  while (given.length && given[given.length - 1] === undefined) given.pop();
  return panelCall<T>(name, ...given);
};

/** Follows a tab job a call answered to its end (an hour at most) and answers how it ended. */
const followed = async <T>(answer: Promise<unknown>): Promise<T> =>
  (await followTabJob(await answer, (id) => panelCall("sandbox_job", id), 1000, 3600)) as T;

type Values = Record<string, unknown>;

export const containersApi = {
  debugShell: method<[rowId: string]>("sandbox_debug_shell"),
  state: method<[rowId: string, action: string, signal?: string]>("sandbox_container_state"),
  rename: method<[rowId: string, name: string]>("sandbox_container_rename"),
  saveImage: method<[rowId: string, tag: string, changes?: unknown]>("sandbox_container_save_image"),
  edit: method<[rowId: string, spec: unknown, generation: number]>("sandbox_container_edit"),
  terminals: method<[rowId?: string]>("sandbox_terminals"),
};
export const filesApi = {
  write: method<[rowId: string, path: string, text: string, seen?: string]>("sandbox_file_write"),
  open: method<[rowId: string, path: string]>("sandbox_file_open"),
  remove: method<[rowId: string, path: string, confirm?: string]>("sandbox_file_delete"),
  mkdir: method<[rowId: string, path: string]>("sandbox_file_mkdir"),
  changes: method<[rowId: string]>("sandbox_file_changes"),
  copyIn: method<[rowId: string, direction: string, hostPath: string, guestPath: string, replace?: boolean]>("sandbox_transfer"),
  copyFolder: method<[rowId: string, direction: string, hostPath: string, guestPath: string, confirm?: string, chatId?: string]>("sandbox_folder_copy"),
};
export const portsApi = {
  publish: method<[rowIds: readonly string[], generation: number]>("sandbox_service_publish"),
  open: method<[action: string, rowId: string, port?: number]>("sandbox_open_port"),
};
export const runApi = {
  readLine: method<[line: string]>("sandbox_run_line"),
  envFile: method<[path: string, chatId?: string]>("sandbox_env_file"),
  search: method<[query: string]>("sandbox_image_search"),
};
export const imagesApi = {
  detail: method<[image: string]>("sandbox_image_detail"),
  tag: method<[action: string, image: string, tag?: string]>("sandbox_image_tag"),
  scan: method<[image: string]>("sandbox_image_scan"),
  sbom: method<[image: string, saveTo?: string]>("sandbox_image_sbom"),
  signature: method<[image: string]>("sandbox_image_signature"),
  signatureRules: method<[action: string, image?: string, identity?: string, chatId?: string]>("sandbox_signature_rules"),
  allowed: method<[action: string, pattern?: string, chatId?: string]>("sandbox_allowed_images"),
  baseUpdates: method<[refresh?: boolean]>("sandbox_base_updates"),
};
export const buildOptionsApi = {
  secrets: method<[action: string, name?: string, value?: string]>("sandbox_build_secrets"),
  ssh: method<[action: string, path?: string]>("sandbox_build_ssh"),
  cache: method<[action: string, repo?: string, chatId?: string]>("sandbox_build_cache"),
  insight: method<[jobId: string]>("sandbox_build_insight"),
  check: method<[request: unknown]>("sandbox_build_check"),
  bake: method<[action: string, request: unknown]>("sandbox_bake"),
};
export const stacksApi = {
  /** `on` null only looks; project '' = every started one of the chat. */
  watch: method<[project: string, on: boolean | null, chatId?: string]>("sandbox_watch"),
  job: method<[project: string, service: string, command: unknown, chatId?: string, startNeeded?: boolean]>("sandbox_stack_job"),
  jobs: method<[action: string, project: string, job?: string, chatId?: string]>("sandbox_stack_jobs"),
  scale: method<[project: string, service: string, copies: number, chatId?: string]>("sandbox_stack_scale"),
  init: method<[action: string, chatId?: string, choices?: unknown]>("sandbox_init_project"),
  toKube: method<[project: string, chatId?: string]>("sandbox_compose_kube"),
  revisions: method<[cursor?: string, limit?: number]>("sandbox_revisions"),
};
export const clusterApi = {
  helm: method<[action: string, args: object, chatId?: string]>("sandbox_helm"),
  options: method<[action: string, options?: object | null, chatId?: string]>("sandbox_cluster_options"),
  forward: method<[action: string, target?: string, chatId?: string]>("sandbox_cluster_forward"),
  kubeconfig: method<[action: string, chatId?: string]>("sandbox_kubeconfig"),
};
export const networkApi = {
  rules: method<[action: string, rules?: unknown, chatId?: string]>("sandbox_net_rules"),
  edit: method<[action: string, network: string, options?: Values | null]>("sandbox_network_edit"),
  proxy: method<[action: string, values?: Values | null]>("sandbox_proxy"),
  certs: method<[action: string, id?: string]>("sandbox_certs"),
  mirrors: method<[action: string, values?: Values | null]>("sandbox_mirrors"),
  /** With `check` (an address): whether the rules let it through; nothing connects. */
  connections: method<[chatId?: string, cursor?: string, check?: string]>("sandbox_connections"),
};
export const volumeToolsApi = {
  create: method<[name: string, project: string, chatId?: string, note?: string]>("sandbox_volume_create"),
  clone: method<[volumeId: string, name: string]>("sandbox_volume_clone"),
  empty: method<[volumeId: string, identity: string, backup?: boolean]>("sandbox_volume_empty"),
  files: method<[volumeId: string, path?: string, action?: string, text?: string, seen?: string]>("sandbox_volume_files"),
  exportFile: method<[volumeId: string]>("sandbox_volume_export"),
  importFile: method<[volumeId: string, identity: string]>("sandbox_volume_import"),
  restore: method<[backupId: string, generation: number]>("sandbox_restore"),
  schedule: method<[action: string, volumeId?: string, rule?: unknown]>("sandbox_backup_schedule"),
};
const place = method<[action: string, folder?: string]>("sandbox_place");
/** Where the data lives: `placeApi.move("D:/Ducky")` sends `["move", "D:/Ducky"]`. */
export const placeApi: LocationDialogApi = {
  state: () => place("state"),
  pick: () => pickFolder().then((folder) => folder ?? ""),
  check: (folder) => place("check", folder),
  move: (folder) => place("move", folder),
  cancel: () => place("cancel"),
  deleteOld: () => place("delete_old"),
};
export const dataApi = {
  disk: method<[action: string, gb?: number]>("sandbox_vm_disk"),
  sync: method<[action: string, folder?: string, chatId?: string]>("sandbox_sync"),
  moveProject: method<[action: string, project: string, target?: string]>("sandbox_project_move"),
  schedule: method<[action: string, rule?: unknown]>("sandbox_schedule"),
  autostart: method<[project: string, on: boolean]>("sandbox_autostart"),
  snapshots: method<[action: string, id?: string, label?: string]>("sandbox_snapshots"),
  templates: method<[action: string, args?: Values | null, chatId?: string]>("sandbox_templates"),
};
export const systemApi = {
  settings: method<[]>("sandbox_settings_get"),
  saveSettings: method<[settings: unknown, generation: number]>("sandbox_settings_set"),
  /** `project`: only Ducky's own models, which belong to no chat. */
  gpu: method<[action: string, chatId?: string, project?: string]>("sandbox_gpu"),
  devices: method<[action: string, device?: string, chatId?: string]>("sandbox_devices"),
  /** null only looks. */
  slowVm: method<[on: boolean | null]>("sandbox_slow_vm"),
  ownDistro: method<[action: string, distro?: string]>("sandbox_own_distro"),
  ownMachine: method<[action: string, chatId?: string, own?: boolean]>("sandbox_own_machine"),
  models: method<[action: string, args?: Values | null]>("sandbox_models"),
  migrate: method<[]>("sandbox_vm_migrate"),
  health: method<[]>("sandbox_health"),
  reset: method<[action: string]>("sandbox_reset"),
};
export const toolsApi = {
  runtimes: method<[action: string, language?: string, version?: string]>("sandbox_runtimes"),
  devcontainer: method<[action: string, args?: Values | null, chatId?: string]>("sandbox_devcontainer"),
  engineDoor: method<[action: string]>("sandbox_engine_door"),
  sshDoor: method<[action: string, chatId?: string]>("sandbox_ssh_door"),
  kit: method<[action: string, args?: Values | null, chatId?: string]>("sandbox_kit"),
};
export const safetyApi = {
  keys: method<[action: string, args?: Values | null, chatId?: string]>("sandbox_keys"),
  extraFolders: method<[action: string, folder?: string, chatId?: string]>("sandbox_extra_folders"),
  env: method<[action: string, args?: Values | null, chatId?: string]>("sandbox_env"),
  runFiles: method<[chatId?: string]>("sandbox_run_files"),
};
export const watchingApi = {
  allLogs: method<[cursor?: string, limit?: number, filter?: unknown]>("sandbox_all_logs"),
  saveLog: method<[rowId: string, options?: unknown]>("sandbox_log_save"),
  usage: method<[range?: string]>("sandbox_usage"),
  notices: method<[action: string, values?: unknown]>("sandbox_notices"),
  saveDiagnostics: method<[parts: unknown]>("sandbox_diagnostics_save"),
};

// ── The Settings page, its dialogs and the notice above the engine bar ──

export const settingsApi: Omit<SettingsPageApi, "open_dialog"> = {
  settings_get: () => systemApi.settings(),
  settings_set: (settings, generation) => systemApi.saveSettings(settings, generation),
};

export const moveApi: MoveDialogApi = {
  move: (action, project, target) => dataApi.moveProject(action, project, target),
  // ponytail: the panel has no 'Save as' window: a folder is picked and the name is kept.
  async pickSave(name) {
    const folder = await pickFolder();
    return folder && `${folder.replace(/[\\/]+$/, "")}${folder.includes("\\") ? "\\" : "/"}${name}`;
  },
  pickOpen: pickFile,
};

export const scheduleApi: ScheduleCardApi = {
  rule: () => dataApi.schedule("get"),
  setRule: (rule) => dataApi.schedule("set", rule),
  wouldGo: (rule) => dataApi.schedule("preview", rule),
  projects: () => dataApi.autostart("", false),
  setProject: (project, on) => dataApi.autostart(project, on),
};

export const distroApi: DistroPickerApi = {
  distros: () => systemApi.ownDistro("list"),
  link: (distro) => systemApi.ownDistro("link", distro),
  unlink: (distro) => systemApi.ownDistro("unlink", distro),
};

export const slowVmApi: SlowVmNoticeApi = {
  get: () => systemApi.slowVm(null),
  set: (on) => systemApi.slowVm(on),
};

export const proxyApi: ProxyCardApi = {
  proxy: (action, values) => networkApi.proxy(action, { ...values }),
  testProxy: (at) => networkApi.proxy("test", { place: at }),
  certs: (action, id = "") => networkApi.certs(action, id),
  mirrors: (action, values) => networkApi.mirrors(action, { ...values }),
  hubLimit: () => networkApi.mirrors("limit"),
  pickFile,
};

// ── The detail cards' calls, each bound to the row or chat it stands under ──

export const makePortsApi = (rowId: string): PortsCardApi => ({
  rowId,
  call: (action, port) => (port === undefined ? portsApi.open(action, rowId) : portsApi.open(action, rowId, port)),
});

export const makeGpuApi = (chatId: string, project: string): GpuCardApi => ({
  project,
  look: () => systemApi.gpu("look", chatId),
  set: (on) => systemApi.gpu(on ? "on" : "off", chatId),
});

/** What one chat's containers may use: the chips on its projects. */
export const devicesOf = (chatId: string): Promise<DevicesAnswer> => systemApi.devices("list", "", chatId);

export const makeDevicesApi = (chatId: string): DevicesCardApi => ({
  list: () => devicesOf(chatId),
  allow: (device) => systemApi.devices("allow", device, chatId),
  takeBack: (device) => systemApi.devices("take_back", device, chatId),
});

export const makeSyncApi = (chatId: string): SyncCardApi => ({
  list: () => dataApi.sync("list", "", chatId),
  add: (folder) => dataApi.sync("add", folder, chatId),
  pause: (folder) => dataApi.sync("pause", folder, chatId),
  resume: (folder) => dataApi.sync("resume", folder, chatId),
  remove: (folder) => dataApi.sync("remove", folder, chatId),
  keep: (path, whose) => dataApi.sync(whose === "mine" ? "keep_mine" : "keep_theirs", path, chatId),
});

export const makeConnectionsApi = (chatId: string): ConnectionsCardApi => ({
  list: (cursor = "") => networkApi.connections(chatId, cursor),
  would: (address) => networkApi.connections(chatId, "", address),
  setRule: (address, rule) => networkApi.rules(rule, { name: address }, chatId),
  keys: () => safetyApi.keys("list", null, chatId),
  saveKey: (key) => safetyApi.keys("save", { ...key }, chatId),
  allowKey: (id, seen, value) => safetyApi.keys("allow", { id, seen, value }, chatId),
  removeKey: (id) => safetyApi.keys("remove", { id }, chatId),
  folder: () => safetyApi.extraFolders("get", "", chatId),
  pickFolder,
  allowFolder: (path) => safetyApi.extraFolders("allow", path, chatId),
  takeBackFolder: () => safetyApi.extraFolders("take_back", "", chatId),
});

export const makeEditApi = (rowId: string): EditContainerApi => ({
  load: () => containersApi.edit(rowId, null, 0),
  apply: (patch, generation) => containersApi.edit(rowId, patch, generation),
  job: (id) => panelCall("sandbox_job", id),
});

// ── The pages' parts ──

/** `rebuild` leads to the build form, filled in from the build that made the image. */
export const makeImagesApi = (rebuild: (update: BaseUpdate) => void): ImagesPageApi => ({
  contents: (image, saveTo) => imagesApi.sbom(image, saveTo || undefined),
  baseUpdates: (refresh) => imagesApi.baseUpdates(refresh || undefined),
  rebuild,
});

export const makeImageDetailApi = (image: string): Pick<ImageDetailApi, "image" | "detail" | "tag"> => ({
  image,
  detail: () => imagesApi.detail(image),
  tag: (action, tag) => imagesApi.tag(action, image, tag),
});

export const makeScanApi = (image: string): ScanPaneApi => ({ image, scan: () => unwrap(imagesApi.scan(image)) });

export const makeSignatureApi = (image: string, chatId: string): SignatureChipApi => ({
  check: () => imagesApi.signatureRules("check", image, "", chatId),
  expect: (identity) => imagesApi.signatureRules("expect", image, identity, chatId),
  forget: () => imagesApi.signatureRules("forget", image, "", chatId),
});

export const makeAllowedImagesApi = (chatId: string): AllowedImagesCardApi => ({
  list: () => imagesApi.allowed("list", "", chatId),
  add: (pattern) => imagesApi.allowed("add", pattern, chatId),
  remove: (pattern) => imagesApi.allowed("remove", pattern, chatId),
});

/** The build form's Advanced fields; the cache is allowed per project, so it carries the chat. */
export const makeBuildFields = (chat: () => string): BuildFieldApis => ({
  ssh: { list: () => buildOptionsApi.ssh("list"), pick: pickFile, add: (path) => buildOptionsApi.ssh("add", path) },
  secrets: {
    list: () => buildOptionsApi.secrets("list"),
    add: (name, value) => buildOptionsApi.secrets("add", name, value),
    remove: (name) => buildOptionsApi.secrets("remove", name),
  },
  cache: {
    list: () => buildOptionsApi.cache("list", "", chat()),
    allow: (repo) => buildOptionsApi.cache("allow", repo, chat()),
    takeBack: (repo) => buildOptionsApi.cache("take_back", repo, chat()),
  },
  platforms: {},
});
export const checkDockerfile: NonNullable<BuildsPageProps["check"]> = (request) => buildOptionsApi.check(request);
export const buildInsightApi: NonNullable<BuildsPageProps["insight"]> = { insight: (jobId) => buildOptionsApi.insight(jobId) };

export const makeHelmApi = (chatId: string): HelmCardApi => ({
  list: () => clusterApi.helm("list", {}, chatId),
  history: (release) => clusterApi.helm("history", release, chatId),
  run: (action, given) => followed(clusterApi.helm(action, given, chatId)),
});

export const makeClusterOptionsApi = (chatId: string): ClusterOptionsApi => ({
  get: () => clusterApi.options("get", null, chatId),
  things: () => clusterApi.options("things", null, chatId),
  change: (action, given) => followed(clusterApi.options(action, given, chatId)),
  job: (id) => panelCall("sandbox_job", id),
  logs: (target) => clusterApi.options("logs", { target }, chatId),
  yaml: (target) => clusterApi.options("yaml_get", { target }, chatId),
  forward: (action, target = "") => clusterApi.forward(action, target, chatId),
  kubeconfig: (action) => clusterApi.kubeconfig(action, chatId),
});

export const makeInitProjectApi = (chatId: string): InitProjectApi => ({
  look: () => unwrap(stacksApi.init("look", chatId)),
  preview: (choices) => unwrap(stacksApi.init("preview", chatId, choices)),
  write: (choices) => unwrap(stacksApi.init("write", chatId, choices)),
});

export const snapshotsApi: SnapshotsCardApi = {
  list: () => dataApi.snapshots("list"),
  save: (label, stopsToken) => followed(dataApi.snapshots("save", stopsToken, label)),
  restore: (id) => followed(dataApi.snapshots("restore", id)),
  remove: (id) => followed(dataApi.snapshots("delete", id)),
};

export const makeTemplatesApi = (chatId: string, project: string): TemplatesPageApi => ({
  list: () => dataApi.templates("list", { project }),
  check: (folders) => dataApi.templates("check", { folders }, chatId),
  save: (ask) => followed(dataApi.templates("save", { ...ask, project }, chatId)),
  use: (name, again) => followed(dataApi.templates("use", { name, again, project }, chatId)),
  setDefault: (name) => dataApi.templates("default", { project, name }),
  exportTo: (name, file) => followed(dataApi.templates("export", { name, file })),
  importFrom: (file) => followed(dataApi.templates("import", { file })),
  remove: (name) => dataApi.templates("delete", { name }),
  recipe: (r) => followed(toolsApi.kit("recipe", { kit: r.kit, files: r.files, project }, chatId)),
  pickSave: moveApi.pickSave,
  pickOpen: pickFile,
});

export const runtimesApi: RuntimesCardApi = {
  list: () => toolsApi.runtimes("list"),
  add: (language, version) => toolsApi.runtimes("add", language, version),
  update: (language, version) => toolsApi.runtimes("update", language, version),
  remove: (language, version) => toolsApi.runtimes("remove", language, version),
  agree: (language) => toolsApi.runtimes("agree", language),
};

export const allLogsApi: AllLogsPageApi = { read: (cursor, limit, filter) => watchingApi.allLogs(cursor, limit, filter) };

export const resetApi: ResetDialogApi = {
  preview: () => systemApi.reset("preview"),
  run: (action) => followed(systemApi.reset(action)),
  exportVolume: (volumeId) => volumeToolsApi.exportFile(volumeId),
};

type RevisionsPage = Awaited<ReturnType<RevisionsCardApi["revisions"]>>;

/** One project's revisions: `sandbox_revisions` lists every project's together, so this reads on
 *  until a page has one of this project's (or the list ends). */
export function makeRevisionsApi(project: string, chatId: string): RevisionsCardApi {
  const own = (r: Revision) => r.row_project === project && r.chat_id === chatId;
  return {
    async revisions(cursor, limit) {
      let from = cursor;
      for (let page = 1; ; page++) {
        const r: RevisionsPage = await stacksApi.revisions(from, limit);
        if (!r.ok) return r;
        const items = r.items.filter(own);
        if (items.length || !r.next_cursor || page >= MAX_PAGES) return { ...r, items };
        from = r.next_cursor;
      }
    },
    propose: (rowProject, service, field) => panelCall("sandbox_change_propose", rowProject, service, field),
    apply: (rowProject, service, previewId) => panelCall("sandbox_change_apply", rowProject, service, previewId),
  };
}

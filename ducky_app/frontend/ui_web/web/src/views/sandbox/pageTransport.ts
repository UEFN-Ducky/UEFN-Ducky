// What the dashboard's pages get from the panel: the saved rows in each page's own shape, and
// the page's commands sent to the backend.
import type { SandboxOverview, SandboxRow } from "../../types/panel";
import { IMAGE_REMOVE_COMMAND, VM_START_COMMAND, type SandboxImageRow } from "./ImagesPage";
import { isRun, rowDetail } from "./listModel";
import { NETWORK_COMMANDS, type NetworkRow } from "./NetworksPage";
import type { SandboxCommand, SandboxPageId, SandboxRow as SandboxContractRow, SandboxTransport } from "./pageContract";
import { plainName } from "./plainName";
import { NO_PROJECT_CHAT, PROJECT_COMMANDS, type ProjectEngine, type ProjectRow, type ProjectSetup, type ProjectState } from "./ProjectList";
import { CallError, STACK_ID, fetchAllRows, followTabJob, isRunning, panelCall, refused, type NetMemberRow } from "./sandboxApi";
import type { RefusedImage } from "./shellPages";
import { chatTitle, type SandboxDetailTab } from "./viewModel";

/** Where the Projects page's create runs, from `sandbox_overview` (what the engine bar reads). */
export function projectSetup(ov: SandboxOverview | null): ProjectSetup | undefined {
  if (!ov) return undefined;
  const vm = ov.vm;
  if (!vm && ov.os === "linux") {
    return (ov.supports ?? []).includes("start")
      ? { target: "This PC (native walls)", sizeMb: 0, available: true }
      : { target: "This PC (native walls)", sizeMb: 0, available: false, reason: "Containers aren't available on this PC in this version of Ducky." };
  }
  // ponytail: the overview has no download size; the first start shows its own progress.
  if (!vm) return { target: "Ducky's Linux VM · not set up yet (set up on first use)", available: true };
  if (vm.state === "unavailable") return { target: "Ducky's Linux VM", available: false, reason: [vm.reason, vm.fix].filter(Boolean).join(" ") || undefined };
  const state = vm.state === "running" ? "ready" : vm.state === "setting_up" ? `setting up: ${vm.setup_step || "preparing"}` : vm.state;
  return { target: `Ducky's Linux VM · ${state}`, sizeMb: vm.state === "setting_up" ? undefined : 0, available: true };
}

/** The Projects page's word for the machine, from the same `vm` the engine bar shows. */
export function projectEngine(ov: SandboxOverview | null): ProjectEngine | undefined {
  if (!ov) return undefined;
  switch (ov.vm?.state) {
    case undefined: return { text: "Not set up yet", tone: "off" };
    case "running": return { text: "Engine ready", tone: "ready" };
    case "starting": return { text: "Starting", tone: "waiting" };
    case "setting_up": return { text: "Setting up", tone: "waiting" };
    case "stopping": return { text: "Stopping", tone: "waiting" };
    case "stopped": return { text: "Stopped, starts by itself", tone: "off" };
    default: return { text: "Can't run", tone: "failed" };
  }
}

// ── The panel transport: rows and commands for the pages that use the shell contract ──

/** What the transport asks the shell for: the generation it holds and where commands lead. */
export interface ShellEnv {
  generation(): number;
  overview(): SandboxOverview | null;
  rows(): readonly SandboxRow[];
  open(rowId: string, tab: SandboxDetailTab): void;
  openByName(name: string, tab: SandboxDetailTab): void;
  goTo(page: SandboxPageId): void;
  reload(): void;
  /** The chat of the selected row or sandbox ('' when none): Run image creates for it. */
  chatId(): string;
  /** The chat the tab was opened for while no row of it is listed ('' when none). */
  unlistedChat?(): string;
  /** The selected row's project ('' when none): recovery compares within it. */
  project(): string;
  /** Shows a row on the Sandboxes page, whatever page is open. */
  show(rowId: string, tab: SandboxDetailTab): void;
  /** Shows a chat's sandbox there. */
  showChat(convId: string): void;
  /** Start or Stop as the row's own button does it; a failure shows in the tab's alert. */
  act(rowId: string, action: "start" | "stop"): Promise<void>;
  /** The image a project's list refused last, until the person decided about it. */
  refusedImage(): RefusedImage | null;
  notAllowed(image: string): void;
  settleRefused(): void;
}
/** What the transport needs of it. */
type TransportEnv = Pick<ShellEnv, "generation" | "overview" | "rows" | "open" | "openByName" | "goTo" | "reload" | "chatId" | "project">;

/** The names in a detail's list; undefined when it has none. */
function namesIn(value: unknown): string[] | undefined {
  const names = Array.isArray(value) ? value.filter((v): v is string => typeof v === "string" && !!v) : [];
  return names.length ? names : undefined;
}

/** The states the Projects page has no word of its own for: shown as the engine says them. */
export const BETWEEN = new Set(["paused", "restarting"]);

/** What a container's row says beyond its state, for the Projects page's filters, search and order. */
function containerFacts(r: SandboxRow): Pick<ProjectRow, "engineState" | "exitCode" | "createdAt" | "networks" | "volumes" | "error"> {
  const d = rowDetail(r);
  return {
    // Why Ducky stopped it: over its own or its project's memory.
    error: typeof d.stopped_why === "string" && d.stopped_why && !isRunning(r) ? d.stopped_why : undefined,
    engineState: BETWEEN.has(r.state) ? r.state : undefined,
    exitCode: typeof d.exit_code === "number" && !isRunning(r) && !BETWEEN.has(r.state) ? d.exit_code : undefined,
    createdAt: typeof d.created === "number" && d.created > 0 ? d.created * 1000 : undefined,
    networks: namesIn(d.networks),
    volumes: namesIn(d.volumes),
  };
}

/** A project's facts from its containers': its own row is a copy of one of them. It is paused or
 *  restarting only when all of them are; each keeps its own exit code. */
function stackFacts(services: readonly SandboxRow[]): ReturnType<typeof containerFacts> {
  const all = services.map(containerFacts);
  const states = new Set(all.map((f) => f.engineState));
  const made = all.flatMap((f) => f.createdAt ?? []);
  const every = (key: "networks" | "volumes") => namesIn([...new Set(all.flatMap((f) => f[key] ?? []))]);
  return {
    error: all.find((f) => f.error)?.error,
    engineState: states.size === 1 ? [...states][0] : undefined,
    createdAt: made.length ? Math.min(...made) : undefined,
    networks: every("networks"),
    volumes: every("volumes"),
  };
}

/** An image's layers, when the listing knows them all. */
function layersIn(value: unknown): SandboxImageRow["layers"] {
  if (!Array.isArray(value) || !value.length) return undefined;
  const layers = value.filter((l): l is { digest: string; size_mb: number } => typeof l?.digest === "string" && typeof l?.size_mb === "number");
  return layers.length === value.length ? layers : undefined;
}

const projectState = (r: SandboxRow): ProjectState =>
  r.state === "running" || r.state === "starting" || r.state === "failed" ? r.state : "stopped";

/** Podman lists an image once per name, each time with all of them: one row per image. */
export const imagesOnce = (all: readonly SandboxRow[]): SandboxRow[] => [...new Map(all.filter((r) => r.kind === "image").map((r) => [r.id, r])).values()];
/** Names nobody gave an image: the tag of Ducky's build record, and a pull's digest. */
const OWN_TAG = /(^|\/)ducky-image-|@sha256:/;

/** The saved rows in each page's own row shape. */
export function rowsForPage(page: SandboxPageId, all: readonly SandboxRow[]): SandboxContractRow[] {
  const byId = new Map(all.map((r) => [r.id, r]));
  // A chat is shown by its name, never its id.
  const chats = new Map(all.flatMap((r) => (r.conv_id && chatTitle(r) ? [[r.conv_id, chatTitle(r)!] as const] : [])));
  switch (page) {
    case "images":
      // `sandbox_rows` sends an image's size and build time in its `detail` (podman's own answer), never a meter.
      return imagesOnce(all).map((r): SandboxImageRow => {
        const d = rowDetail(r);
        const names = namesIn(d.names);
        const name = OWN_TAG.test(r.name) ? names?.find((n) => !OWN_TAG.test(n)) ?? r.name : r.name;
        return {
          names, platform: typeof d.platform === "string" && d.platform ? d.platform : undefined, layers: layersIn(d.layers),
          id: r.id, name, size_mb: typeof d.size_mb === "number" && d.size_mb > 0 ? d.size_mb : null,
          created: typeof d.created === "number" && d.created > 0 ? d.created : 0, conv_id: r.conv_id, stale: r.stale, updated: r.updated,
          chat_title: chats.get(r.conv_id ?? ""),
          in_use_by: all.filter((c) => c.kind === "container" && !!c.image && (c.image === r.name || !!names?.includes(c.image))).map((c) => (c.project ? `${plainName(c.project, c.conv_id)} › ${c.name}` : c.name)),
        };
      });
    case "stacks":
      return all
        // A command run once in an image is no project: it stands under its chat, and can't be started.
        .filter((r) => r.kind === "stack" || (r.kind === "container" && !isRun(r) && (!r.parent_id || byId.get(r.parent_id)?.kind === "sandbox")))
        .map((r): ProjectRow => ({
          ...(r.kind === "stack" ? stackFacts(all.filter((s) => s.parent_id === r.id)) : containerFacts(r)),
          id: r.id,
          name: r.name,
          kind: r.kind === "stack" ? "compose" : "image",
          ownerChatId: r.conv_id,
          ownerChat: chats.get(r.conv_id ?? ""),
          state: projectState(r),
          health: (r as NetMemberRow).health,
          image: r.kind === "stack" ? undefined : r.image,
          endpoints: r.ports?.map((p) => `localhost:${p}`),
          cpuPct: r.meter?.cpu_percent,
          memMb: r.meter?.memory_mb,
          services: all.filter((s) => s.parent_id === r.id).map((s) => ({
            ...containerFacts(s), id: s.id, name: s.name, state: projectState(s), health: (s as NetMemberRow).health, image: s.image, endpoints: s.ports?.map((p) => `localhost:${p}`),
          })),
          lastSeen: r.updated > 0 ? new Date(r.updated * 1000).toISOString() : undefined,
          stale: r.stale,
        }));
    case "networks": {
      // depends_on names a service of the same project, on whichever network it shares.
      const every = all.flatMap((r) => (r as NetMemberRow).members ?? []);
      const idOf = (project: string, name: string) => every.find((m) => m.project === project && m.name === name)?.id;
      return all.filter((r) => r.kind === "network").map((r): NetworkRow => {
        const members = (r as NetMemberRow).members ?? [];
        const projects = [...new Set(members.map((m) => m.project || m.container))];
        return {
          id: r.id,
          name: r.name,
          kind: r.conv_id && !r.name.startsWith("ducky-net-") ? "project" : "shared",
          participants: members.length ? projects.map((project) => ({ project, joined: true })) : r.project ? [{ project: r.project, joined: true }] : [],
          sandboxes: [...new Set(members.map((m) => m.conv_id).filter(Boolean))].map((id) => chats.get(id) ?? "Chat sandbox"),
          services: members.map((m) => ({
            id: m.id, project: m.project || m.container, name: m.name, aliases: m.aliases, containerPort: m.containerPorts[0] ?? null, hostPort: m.ports[0] ?? null,
            owner: m.running ? m.container : null, state: m.running ? "reachable" : "last_known",
            dependsOn: m.project ? m.dependsOn.map((d) => idOf(m.project, d)).filter((id): id is string => !!id) : [],
          })),
        };
      });
    }
    case "clusters":
      return all.filter((r) => r.kind === "cluster");
    default:
      return all.filter((r) => r.kind !== "sandbox");
  }
}

/** The backend's word for a running engine is "ready" (`inventory::engine_word`): asking for "running"
 *  alone offered Start on an engine that runs. */
const engineUp = (engine: SandboxOverview["engine"]) => engine === "ready" || engine === "running";

/** The commands each page offers; the transport maps them to the backend. */
export function commandsFor(page: SandboxPageId, overview: SandboxOverview | null): SandboxCommand[] {
  switch (page) {
    case "images":
      return [
        { id: IMAGE_REMOVE_COMMAND, label: "Delete", destructive: true, needsSelection: true },
        ...(overview && !engineUp(overview.engine) ? [{ id: VM_START_COMMAND, label: "Start the engine" }] : []),
      ];
    case "networks":
      // No publish: a running container's ports can't change, and no backend recreates one for it yet.
      return [NETWORK_COMMANDS.join, NETWORK_COMMANDS.leave, NETWORK_COMMANDS.logs].map((id) => ({ id, label: id.replace(/_/g, " ") }));
    case "stacks":
      return Object.values(PROJECT_COMMANDS).map((id) => ({ id, label: id.replace(/-/g, " ") }));
    default:
      return [];
  }
}

export function panelTransport(env: TransportEnv): SandboxTransport {
  return {
    async list(page) {
      const got = await fetchAllRows();
      return rowsForPage(page, got.all);
    },
    async run(_page, commandId, rowIds) {
      const gen = env.generation();
      // A Start / Stop / Restart answers its tab job at once: follow it to its end, then list
      // again, so the row shows its new state then and not at the next poll (over 20 s).
      const each = async (call: (id: string) => Promise<unknown>) => {
        if (rowIds.some((id) => id.startsWith(`${STACK_ID}/`))) throw new CallError({ error: NO_PROJECT_CHAT });
        const ended = await Promise.all(rowIds.map(async (id) => followTabJob(await call(id), (job) => panelCall("sandbox_job", job))));
        env.reload();
        for (const r of ended) if (refused(r)) throw new CallError({ error: r.error ?? "Refused", fix: r.fix });
      };
      switch (commandId) {
        case "refresh":
          return env.reload();
        case "start":
        case "resume":
          return each((id) => panelCall("sandbox_action", id, "start", gen));
        case "stop":
        case "restart":
          return each((id) => panelCall("sandbox_action", id, commandId, gen));
        case "remove":
          return each((id) => panelCall("sandbox_action", id, "delete", gen));
        case IMAGE_REMOVE_COMMAND:
          return each((id) => panelCall("sandbox_image_remove", id));
        case "logs":
        case NETWORK_COMMANDS.logs:
          return env.open(rowIds[0], "logs");
        case "terminal":
        case "details":
        case "stats":
          return env.open(rowIds[0], commandId);
        case "run-image":
          return env.goTo("containers");
        case "build-dockerfile":
          return env.goTo("builds");
        case "open-compose":
          return env.goTo("stacks");
        default: {
          // clear, delete-volumes, vm_start, network_join/leave: the backend's own method.
          const r = await panelCall(`sandbox_${commandId.replace(/-/g, "_")}`, rowIds, gen);
          if (refused(r)) throw new CallError({ error: r.error ?? "Refused", fix: r.fix });
        }
      }
    },
  };
}

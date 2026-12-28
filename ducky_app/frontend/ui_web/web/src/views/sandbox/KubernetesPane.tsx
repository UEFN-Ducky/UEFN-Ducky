// Kubernetes page (S8.45): keeps "Kubernetes files" (a local simulation, no cluster
// memory) apart from a real isolated cluster that Ducky runs in its own machine.
// Nothing starts on its own: a cluster starts only after the person reviews its
// memory, what works and what doesn't. Ducky never uses the host's kube context.
import { useCallback, useEffect, useId, useMemo, useRef, useState, useSyncExternalStore, type KeyboardEvent, type ReactNode } from "react";
import { chatTitleFor, subscribeChatTitles } from "../../hooks/agentBackgroundActivity";
import { getApi } from "../../hooks/usePanelApi";
import type {
  SandboxBudget,
  SandboxErrorCode,
  SandboxMeter,
  SandboxReply,
  SandboxRowState,
} from "../../types/panel";
import ClusterOptions, { type ClusterOptionsApi } from "./ClusterOptions";
import HelmCard, { type HelmCardApi } from "./HelmCard";
import { followStart, START_POLL_MS, STARTING_TEXT } from "./clusterStart";
import type { SandboxPageProps } from "./pageContract";
import { plainCluster } from "./plainName";
import { failedCall } from "./sandboxApi";
import styles from "./KubernetesPane.module.css";

// ── Reply shapes for sandbox_kube_overview / sandbox_kube_action (served by sandbox/mod.rs). ──

/** "files" = manifests checked and simulated locally; "cluster" = a real isolated cluster. */
export type KubeMode = "files" | "cluster";

export type KubeAction =
  | "cluster_start"
  | "cluster_stop"
  | "cluster_remove"
  | "apply"
  | "workload_stop"
  | "image_load"
  | "logs"
  | "claim_delete";

/** A PersistentVolumeClaim: kept data an agent may not delete; a person does it here. */
export interface KubeClaim {
  namespace: string;
  name: string;
  /** e.g. "1Gi", when the backend says. */
  size?: string;
}

export interface KubePod {
  id: string;
  name: string;
  namespace: string;
  state: SandboxRowState | "pending" | "crashloop";
  restarts: number;
  /** Newest last; the backend keeps a short tail. */
  events: string[];
  meter?: SandboxMeter | null;
  containers?: KubeContainer[];
}

export interface KubeContainer {
  name: string;
  /** "running" | "waiting" | "terminated" */
  state: string;
  /** Why it waits or ended, e.g. CrashLoopBackOff. */
  reason?: string;
  restarts?: number;
}

export interface KubeWorkload {
  id: string;
  namespace: string;
  kind: string;
  name: string;
  project?: string;
  /** Real clusters only. */
  rollout?: { desired: number; ready: number; updated: number } | null;
  pods: KubePod[];
  /** The newest warning of the workload or one of its pods. */
  warning?: { reason: string; message: string } | null;
}

export interface KubeService {
  namespace: string;
  name: string;
  /** ClusterIP, NodePort, LoadBalancer, ExternalName */
  type: string;
  ports: { name?: string | null; port: number; target?: number | string | null; protocol?: string; node_port?: number | null }[];
}

export interface KubeNode {
  name: string;
  /** Ready | NotReady */
  state: string;
  /** Why it isn't ready. */
  reason?: string | null;
  role?: string;
  version?: string | null;
}

export interface KubeEvent {
  /** Empty for a node's event. */
  namespace: string;
  /** e.g. "Pod/web-1" */
  about: string;
  type?: string | null;
  reason?: string | null;
  message?: string | null;
  count?: number | null;
}

export interface KubeManifest {
  path: string;
  ok: boolean;
  /** "Deployment/web", "Service/web", … */
  objects: string[];
  problems: string[];
}

export interface KubeCluster {
  id: string;
  name: string;
  state: SandboxRowState;
  /** False = not a cluster Ducky made; the page refuses to touch it. */
  owned: boolean;
  memory_mb: number;
  cpus: number;
  meter?: SandboxMeter | null;
  /** What removing it throws away, in plain words. */
  discards: string[];
}

export interface KubeOverview {
  mode: KubeMode;
  /** Whether a machine that can hold a cluster exists (native or Ducky's Linux VM). */
  machine: "ready" | "none";
  machine_fix?: string;
  cluster: KubeCluster | null;
  /** A start goes on now, whoever began it: the page looks again until it ends. */
  starting?: boolean;
  /** What a real cluster commits before any workload runs. */
  required: { memory_mb: number; cpus: number };
  budget: SandboxBudget;
  supports: KubeAction[];
  unsupported: { feature: string; reason: string }[];
  workloads: KubeWorkload[];
  manifests: KubeManifest[];
  /** Local images that can be loaded into the cluster. */
  images: string[];
  /** Kept claims, when the backend lists them. */
  claims?: KubeClaim[];
  services?: KubeService[];
  nodes?: KubeNode[];
  /** Newest first. */
  events?: KubeEvent[];
  /** Why deployments, services and nodes couldn't be read; the pods still show. */
  objects_error?: string;
}

export interface KubeActionArgs {
  target?: string;
  manifest?: string;
  image?: string;
  /** `logs`: one container of a pod with several; none reads the pod's default one. */
  container?: string;
}

export interface PodUse {
  name: string;
  namespace?: string;
  memory_mb?: number;
  cpu_percent?: number;
}

/** An action's answer. A start that takes longer than the page's call answers early and goes on by
 *  itself: `starting` names its job, `setting_up` waits for Ducky's Linux VM first. */
export type KubeAnswer = SandboxReply<{ job?: { id: string | number }; lines?: string[]; state?: string }>;

/** `sandbox_job` for a cluster's start; `lines` is what it said, oldest first. */
export type KubeJobAnswer = { ok: true; job: { state: string; error?: string | null; lines?: string[] } } | { ok: false; code?: string; error?: string };

export interface KubeApi {
  /** What each pod of the running cluster uses now; read after the overview, which has no figures. */
  pods?(clusterId: string): Promise<PodUse[]>;
  overview(project?: string): Promise<SandboxReply<{ overview: KubeOverview }>>;
  action(
    action: KubeAction,
    args: KubeActionArgs,
    generation: number,
  ): Promise<KubeAnswer>;
  /** How a start that goes on by itself is getting on. */
  job?(id: string): Promise<KubeJobAnswer>;
}

export type KubeNavigate = { kind: "limits"; budget: "clusters" } | { kind: "project"; project: string };

export const MAX_LOG_LINES = 200;

const ACTION_LABEL: Record<KubeAction, string> = {
  cluster_start: "Start cluster",
  cluster_stop: "Stop cluster",
  cluster_remove: "Remove cluster",
  apply: "Start workload",
  workload_stop: "Stop workload",
  image_load: "Load image",
  logs: "Logs",
  claim_delete: "Delete claim",
};

/** The stop/remove refusal a cluster holding claims answers (`vm/cluster.rs` stop_cluster). */
export const holdsClaims = (r: { error?: string } | null): boolean => !!r?.error && /PersistentVolumeClaim/.test(r.error);

/** A claim id the backend takes: `namespace/name` (or `name` in `default`), Kubernetes' own characters. */
export const CLAIM_ID = /^(?:[a-z0-9.-]{1,253}\/)?[a-z0-9.-]{1,253}$/;

export const claimWarning = (name: string) => `This deletes the data in ${name}. It can't be undone.`;

/** Budget room left for a new cluster, or the shortfall message. */
export function budgetShortfall(o: KubeOverview): string | null {
  const freeMb = o.budget.memory_mb - (o.budget.used_memory_mb ?? 0);
  const freeCpus = o.budget.cpus - (o.budget.used_cpus ?? 0);
  if (freeMb >= o.required.memory_mb && freeCpus >= o.required.cpus) return null;
  return `A cluster needs ${mb(o.required.memory_mb)} and ${o.required.cpus} cores; the Clusters budget has ${mb(Math.max(0, freeMb))} and ${Math.max(0, freeCpus)} cores free.`;
}

function mb(n: number): string {
  return n >= 1024 ? `${(n / 1024).toFixed(n % 1024 ? 1 : 0)} GB` : `${n} MB`;
}

function meterText(m: SandboxMeter | null | undefined): string {
  return m ? `${mb(Math.round(m.memory_mb))} · ${Math.round(m.cpu_percent)}% CPU` : "use not measured yet";
}

const POD_BAD = new Set(["failed", "crashloop"]);

/** Panel methods not yet in PanelApi's type. Arguments bind by position, `chat_id` last
 *  (`project=''`, `chat_id=''` / `action`, `args`, `generation`, `chat_id=''`). */
interface KubePanelMethods {
  sandbox_pods?: (rowId: string) => Promise<unknown>;
  sandbox_job?: (jobId: string) => Promise<unknown>;
  sandbox_kube_overview?: (project: string, chatId: string) => Promise<unknown>;
  sandbox_kube_action?: (action: KubeAction, args: KubeActionArgs & { chat_id: string }, generation: number, chatId: string) => Promise<unknown>;
}

/** Why the Clusters page has no cluster or actions: no chat owns what it would show. */
export const NO_KUBE_CHAT = "A cluster belongs to one chat. Open the chat that uses it, then open the Sandbox tab from there.";

const disconnected = { ok: false as const, code: "disconnected" as const, error: "Ducky's backend is not answering" };

type WireEvent = { type?: string | null; reason?: string | null; message?: string | null; count?: number | null };

/** `sandbox_kube_overview` as the backend answers it: the chat's cluster and what runs in it. */
export interface KubeWire {
  ok: boolean;
  /** none | stopped | starting | running | unsupported | unreachable */
  state?: string;
  cluster?: string | null;
  reason?: string;
  error?: string;
  code?: SandboxErrorCode;
  fix?: string;
  generation?: number;
  workloads?: {
    name: string;
    namespace: string;
    kind: string;
    /** Deployments only. */
    rollout?: KubeWorkload["rollout"];
    events?: WireEvent[];
    pods: {
      name: string;
      state: string;
      restarts: number;
      containers?: KubeContainer[];
      events?: WireEvent[];
    }[];
  }[];
  claims?: KubeClaim[];
  services?: KubeService[];
  nodes?: KubeNode[];
  events?: KubeEvent[];
  objects_error?: string;
  /** The page's actions, when the backend lists them; else `KUBE_RUNS` for the state. */
  supports?: KubeAction[];
}

/** What `sandbox_kube_action` runs (`tools.rs` tab_kube_action) for a running cluster, a stopped one, and without one.
 *  `claim_delete` shows with the claims, not through this list. */
export const KUBE_RUNS: { running: KubeAction[]; stopped: KubeAction[]; idle: KubeAction[] } = {
  running: ["cluster_stop", "cluster_remove", "apply", "workload_stop", "image_load", "logs"],
  stopped: ["cluster_start", "cluster_remove"],
  idle: ["cluster_start"],
};

/** A cluster's size by default (Clusters budget, automatic): the overview doesn't send one. */
const CLUSTER_SIZE = { memory_mb: 4096, cpus: 2 };

const POD_STATE: Record<string, KubePod["state"]> = { Running: "running", Pending: "pending", Failed: "failed", Succeeded: "stopped", CrashLoopBackOff: "crashloop" };

/** The first warning in lists that are newest first; the workload's own come before its pods'. */
function newestWarning(events: WireEvent[]): KubeWorkload["warning"] {
  const w = events.find((e) => e.type === "Warning");
  return w ? { reason: w.reason || "Warning", message: w.message ?? "" } : null;
}

/** The overview with what each pod uses now (`sandbox_pods`), and the cluster with their sum. */
export function withPodUse(ov: KubeOverview, pods: readonly PodUse[]): KubeOverview {
  if (!ov.cluster || !pods.length) return ov;
  const at = Math.floor(Date.now() / 1000);
  const useOf = (p: KubePod) => {
    const hit = pods.find((x) => x.name === p.name && (!x.namespace || x.namespace === p.namespace));
    return hit?.memory_mb == null ? p.meter : { memory_mb: hit.memory_mb, cpu_percent: hit.cpu_percent ?? 0, at };
  };
  const sum = (key: "memory_mb" | "cpu_percent") => pods.reduce((n, p) => n + (p[key] ?? 0), 0);
  return {
    ...ov,
    cluster: { ...ov.cluster, meter: { memory_mb: sum("memory_mb"), cpu_percent: sum("cpu_percent"), at } },
    workloads: ov.workloads.map((w) => ({ ...w, pods: w.pods.map((p) => ({ ...p, meter: useOf(p) })) })),
  };
}

/** The backend's overview as the page's: a cluster it names is Ducky's own (it is found in Ducky's registry). */
export function fromKubeWire(w: KubeWire): SandboxReply<{ overview: KubeOverview }> {
  if (!w.ok) return { ok: false, code: w.code ?? "unavailable", error: w.error ?? "The cluster didn't answer.", fix: w.fix } as SandboxReply<{ overview: KubeOverview }>;
  const running = w.state === "running";
  const starting = w.state === "starting";
  const cluster: KubeCluster | null = w.cluster
    ? { id: w.cluster, name: w.cluster, state: running ? "running" : starting ? "starting" : "stopped", owned: true, ...CLUSTER_SIZE, meter: null, discards: ["Everything in it: workloads, services and loaded images"] }
    : null;
  const overview: KubeOverview = {
    mode: cluster ? "cluster" : "files",
    machine: w.state === "unsupported" ? "none" : "ready",
    machine_fix: w.reason,
    cluster,
    starting,
    required: CLUSTER_SIZE,
    budget: { kind: "clusters", auto: true, ...CLUSTER_SIZE },
    supports: starting ? [] : w.supports ?? KUBE_RUNS[running ? "running" : cluster ? "stopped" : "idle"],
    unsupported: [],
    workloads: (w.workloads ?? []).map((wl) => ({
      id: `${wl.namespace}/${wl.kind}/${wl.name}`,
      namespace: wl.namespace,
      kind: wl.kind,
      name: wl.name,
      rollout: wl.rollout ?? null,
      warning: newestWarning([...(wl.events ?? []), ...wl.pods.flatMap((p) => p.events ?? [])]),
      pods: wl.pods.map((p) => ({
        id: `${wl.namespace}/${p.name}`,
        name: p.name,
        namespace: wl.namespace,
        state: POD_STATE[p.state] ?? (p.state.toLowerCase() as KubePod["state"]),
        restarts: p.restarts,
        // The backend sends the newest first; the page shows the last as the newest.
        events: (p.events ?? []).map((e) => [e.reason, e.message].filter(Boolean).join(": ")).reverse(),
        containers: p.containers ?? [],
      })),
    })),
    manifests: [],
    images: [],
    claims: w.claims ?? [],
    services: w.services ?? [],
    nodes: w.nodes ?? [],
    events: w.events ?? [],
    objects_error: w.objects_error,
  };
  return { ok: true, generation: w.generation ?? 0, overview } as SandboxReply<{ overview: KubeOverview }>;
}

export function panelKubeApi(chatId = ""): KubeApi {
  const api = () => getApi() as unknown as KubePanelMethods | null;
  const noChat = { ok: false as const, code: "invalid" as const, error: NO_KUBE_CHAT };
  return {
    overview: async (project) => {
      if (!chatId) return noChat;
      const r = await api()?.sandbox_kube_overview?.(project ?? "", chatId);
      if (!r) return disconnected;
      const w = r as KubeWire & { overview?: KubeOverview };
      return w.overview ? (w as unknown as SandboxReply<{ overview: KubeOverview }>) : fromKubeWire(w);
    },
    pods: async (clusterId) => {
      const r = (await api()?.sandbox_pods?.(clusterId)) as { ok?: boolean; pods?: PodUse[] } | undefined;
      return r?.ok !== false ? r?.pods ?? [] : [];
    },
    action: async (a, args, g) => {
      if (!chatId) return noChat;
      const r = await api()?.sandbox_kube_action?.(a, { ...args, chat_id: chatId }, g, chatId);
      return (r ?? disconnected) as KubeAnswer;
    },
    job: async (id) => ((await api()?.sandbox_job?.(id)) ?? disconnected) as KubeJobAnswer,
  };
}

export interface KubernetesPaneProps {
  api: KubeApi;
  project?: string;
  narrow?: boolean;
  onNavigate?(to: KubeNavigate): void;
  captureFocus?(): () => void;
  /** The Helm card's and the cluster options' calls for this cluster's chat; each shows with its own. */
  helmApi?: HelmCardApi;
  optionsApi?: ClusterOptionsApi;
  /** Whose cluster this is, in words (`forChat`); the question before a start says it too. */
  owner?: string;
  /** The chat's name stands above the pane already: only the question says it. */
  ownerShown?: boolean;
}

/** Whose cluster it is. A chat without a known title is never named by its id. */
export const forChat = (title: string, lastOpen: boolean): string =>
  title ? `For the chat “${title}”` : lastOpen ? "For the chat you last had open" : "For a chat that has no title yet";

/** One line whatever the title's length; the tip has all of it. */
function Owner({ text }: { text: string }) {
  return (
    <p className={styles.muted} title={text} data-testid="kube-owner" style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
      {text}
    </p>
  );
}

type Refusal = { code: SandboxErrorCode; error: string; fix?: string };

export function KubernetesPane({ api, project, narrow = false, onNavigate, captureFocus, helmApi, optionsApi, owner, ownerShown = false }: KubernetesPaneProps) {
  const [ov, setOv] = useState<KubeOverview | null>(null);
  const [gen, setGen] = useState(0);
  const [refusal, setRefusal] = useState<Refusal | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [confirm, setConfirm] = useState<"start" | "remove" | null>(null);
  const [claimAsk, setClaimAsk] = useState<string | null>(null);
  const [reviewed, setReviewed] = useState(false);
  const [logs, setLogs] = useState<{ pod: string; container?: string; lines: string[] } | null>(null);
  const [reload, setReload] = useState(0);
  /** What a start that goes on by itself is doing; empty = none is followed. */
  const [starting, setStarting] = useState("");
  const closed = useRef(new AbortController());
  const restoreFocus = useRef<(() => void) | null>(null);

  useEffect(() => {
    let live = true;
    api.overview(project).then(
      (r) => {
        if (!live) return;
        if (r.ok) {
          setOv(r.overview);
          setGen(r.generation);
          setRefusal(null);
          const { cluster } = r.overview;
          if (cluster?.owned && cluster.state === "running") void api.pods?.(cluster.id).then((pods) => live && setOv((now) => now && withPodUse(now, pods)), () => undefined);
        } else setRefusal(r);
      },
      (e: unknown) => live && setRefusal(failedCall(e)),
    );
    return () => {
      live = false;
    };
  }, [api, project, reload]);

  // A start this page didn't begin (an agent's): looked at again until it has ended.
  useEffect(() => {
    if (!ov?.starting) return;
    const again = setInterval(() => document.hidden || setReload((n) => n + 1), START_POLL_MS);
    return () => clearInterval(again);
  }, [ov?.starting]);

  // No cluster yet: one an agent starts while the page is open shows too. Asked quietly, so an
  // answer without news changes nothing on the page.
  const idle = !!ov && !ov.cluster && !ov.starting && ov.machine !== "none" && busy === null;
  useEffect(() => {
    if (!idle) return;
    let live = true;
    const look = setInterval(() => {
      if (document.hidden) return;
      api.overview(project).then((r) => live && r.ok && (r.overview.starting || r.overview.cluster) && setReload((n) => n + 1), () => undefined);
    }, START_POLL_MS);
    return () => {
      live = false;
      clearInterval(look);
    };
  }, [idle, api, project]);

  // The page closed, or shows another chat's cluster: the start goes on, nobody asks after it here.
  useEffect(() => {
    const now = new AbortController();
    closed.current = now;
    setBusy(null);
    setStarting("");
    return () => now.abort();
  }, [api]);

  const run = useCallback(
    async (action: KubeAction, args: KubeActionArgs = {}) => {
      setBusy(`${action}:${args.target ?? args.image ?? args.manifest ?? ""}`);
      const { signal } = closed.current;
      try {
        const ask = () => api.action(action, args, gen);
        let r = await ask();
        if (action === "cluster_start" && r.ok) {
          setRefusal(null);
          r = await followStart(api, r, ask, (text) => signal.aborted || setStarting(text), signal);
        }
        if (signal.aborted) return;
        if (!r.ok) {
          setRefusal(r);
          if (r.code === "stale_generation") setReload((n) => n + 1);
          return;
        }
        setRefusal(null);
        if (action === "logs") setLogs({ pod: args.target ?? "", container: args.container, lines: (r.lines ?? []).slice(-MAX_LOG_LINES) });
        else setReload((n) => n + 1);
      } catch (e) {
        setRefusal(failedCall(e));
      } finally {
        if (!signal.aborted) {
          setBusy(null);
          setStarting("");
        }
      }
    },
    [api, gen],
  );

  const openConfirm = (which: "start" | "remove") => {
    restoreFocus.current = captureFocus?.() ?? null;
    setReviewed(false);
    setConfirm(which);
  };
  const closeConfirm = () => {
    setConfirm(null);
    setClaimAsk(null);
    restoreFocus.current?.();
    restoreFocus.current = null;
  };
  const askClaim = (id: string) => {
    restoreFocus.current = captureFocus?.() ?? null;
    setClaimAsk(id);
  };

  const shortfall = useMemo(() => (ov ? budgetShortfall(ov) : null), [ov]);

  if (!ov) {
    return (
      <section className={styles.pane} aria-label="Kubernetes">
        {refusal ? (
          <>
            <RefusalNote r={refusal} />
            <button type="button" onClick={() => setReload((n) => n + 1)}>Retry</button>
          </>
        ) : <p role="status" className={styles.muted}>Loading Kubernetes…</p>}
      </section>
    );
  }

  const cluster = ov.cluster;
  const foreign = cluster !== null && !cluster.owned;
  const real = ov.mode === "cluster" && cluster !== null && !foreign;
  const can = (a: KubeAction) => (ov.supports ?? []).includes(a) && !foreign;
  const startText = starting || (ov.starting ? STARTING_TEXT : "");
  const startBlock =
    ov.machine === "none"
      ? ov.machine_fix ?? "No machine here can hold a cluster."
      : shortfall ?? (!can("cluster_start") ? "Starting a cluster isn't supported here." : null);

  return (
    <section className={`${styles.pane}${narrow ? ` ${styles.narrow}` : ""}`} aria-label="Kubernetes">
      <header className={styles.head}>
        <span className={real ? styles.badgeCluster : styles.badgeFiles} data-testid="kube-mode">
          {real ? "Real cluster (isolated)" : "Kubernetes files (simulated)"}
        </span>
        <span className={styles.muted} data-testid="kube-cost">
          {real && cluster?.state === "running"
            ? `Cluster holds ${mb(cluster.memory_mb)} · ${cluster.cpus} cores · now ${meterText(cluster.meter)}`
            : "No cluster running: no cluster memory used"}
        </span>
        {onNavigate && (
          <button type="button" className={styles.link} onClick={() => onNavigate({ kind: "limits", budget: "clusters" })}>
            Clusters budget
          </button>
        )}
      </header>

      {foreign && (
        <p role="alert" className={styles.alert}>
          “{cluster!.name}” is not a cluster Ducky made, so this page won't touch it. Ducky only uses its own isolated
          cluster, never your computer's current Kubernetes context.
        </p>
      )}

      {refusal && <RefusalNote r={refusal} />}
      {startText && (
        <p role="status" className={styles.muted} data-testid="kube-starting">
          {startText}
        </p>
      )}

      {owner && !ownerShown && <Owner text={owner} />}

      {!real && !foreign && (
        <div className={styles.block}>
          <button type="button" disabled={startBlock !== null || busy !== null} onClick={() => openConfirm("start")}>
            Start a real cluster…
          </button>
          {startBlock && !startText && (
            <p className={styles.muted} data-testid="kube-start-block">
              {startBlock}
            </p>
          )}
        </div>
      )}

      {real && cluster && (
        <div className={`${styles.block} ${styles.buttons}`}>
          <span title={cluster.name}>
            {plainCluster(cluster.name)}: {cluster.state}
          </span>
          {can("cluster_stop") && cluster.state === "running" && (
            <button type="button" disabled={busy !== null} onClick={() => run("cluster_stop", { target: cluster.id })}>
              Stop cluster
            </button>
          )}
          {can("cluster_start") && cluster.state === "stopped" && (
            <button type="button" disabled={busy !== null} onClick={() => run("cluster_start", { target: cluster.id })}>
              Start cluster
            </button>
          )}
          {can("cluster_remove") && (
            <button type="button" disabled={busy !== null} onClick={() => openConfirm("remove")}>
              Remove cluster…
            </button>
          )}
        </div>
      )}

      {/* Both parts ask the cluster itself, which can't answer while it is made. */}
      {!foreign && !ov.starting && optionsApi && <ClusterOptions api={optionsApi} said={refusal?.error} onChanged={() => setReload((n) => n + 1)} />}

      {confirm === "start" && (
        <div role="dialog" aria-label="Start a real cluster" className={styles.dialog}>
          {owner && <Owner text={owner} />}
          <p>
            Commits <strong>{mb(ov.required.memory_mb)}</strong> and <strong>{ov.required.cpus} cores</strong> from the
            Clusters budget ({mb(ov.budget.memory_mb)}) while it runs. Compose stacks don't need it.
          </p>
          <p>Works: {ov.supports.map((a) => ACTION_LABEL[a]).join(", ") || "nothing"}</p>
          {ov.unsupported.length > 0 && (
            <ul aria-label="Not supported">
              {ov.unsupported.map((u) => (
                <li key={u.feature}>
                  {u.feature}: {u.reason}
                </li>
              ))}
            </ul>
          )}
          <button
            type="button"
            onClick={() => {
              closeConfirm();
              void run("cluster_start");
            }}
          >
            Start cluster
          </button>
          <button type="button" onClick={closeConfirm}>
            Cancel
          </button>
        </div>
      )}

      {confirm === "remove" && cluster && (
        <div role="dialog" aria-label="Remove cluster" className={styles.dialog}>
          <p>Removing “{plainCluster(cluster.name)}” throws away:</p>
          <ul aria-label="Discarded">
            {cluster.discards.map((d) => (
              <li key={d}>{d}</li>
            ))}
          </ul>
          <label>
            <input type="checkbox" checked={reviewed} onChange={(e) => setReviewed(e.target.checked)} /> I reviewed what is
            removed
          </label>
          <button
            type="button"
            disabled={!reviewed}
            onClick={() => {
              closeConfirm();
              void run("cluster_remove", { target: cluster.id });
            }}
          >
            Remove
          </button>
          <button type="button" onClick={closeConfirm}>
            Cancel
          </button>
        </div>
      )}

      {!foreign && ((ov.claims?.length ?? 0) > 0 || holdsClaims(refusal)) && (
        <Claims claims={ov.claims ?? []} busy={busy !== null} onDelete={askClaim} />
      )}

      {claimAsk && (
        <div role="dialog" aria-label="Delete claim" className={styles.dialog}>
          <p>{claimWarning(claimAsk)}</p>
          {/* Cancel first and focused: the destructive button is never the default. */}
          <button type="button" autoFocus onClick={closeConfirm}>
            Cancel
          </button>
          <button
            type="button"
            className={styles.bad}
            onClick={() => {
              const target = claimAsk;
              closeConfirm();
              void run("claim_delete", { target });
            }}
          >
            Delete data
          </button>
        </div>
      )}

      {!foreign && ov.manifests.length > 0 && (
        <div className={styles.block} aria-label="Manifests">
          <h4>Manifests</h4>
          {ov.manifests.map((m) => (
            <div key={m.path} className={styles.row}>
              <code>{m.path}</code>
              <span>{m.objects.join(", ")}</span>
              {m.problems.length > 0 && <span className={styles.bad}>{m.problems.join("; ")}</span>}
              <button
                type="button"
                disabled={!m.ok || !can("apply") || busy !== null}
                title={!can("apply") ? "Starting workloads isn't supported here" : !m.ok ? "Fix the manifest first" : undefined}
                onClick={() => run("apply", { manifest: m.path })}
              >
                {real ? "Start workload" : "Simulate"}
              </button>
            </div>
          ))}
        </div>
      )}

      {/* The overview lists no manifests or images: the person names one (a path from the sandbox folder, an image tag). */}
      {real && can("apply") && ov.manifests.length === 0 && (
        <Typed label="Manifest (path in the sandbox)" placeholder="k8s/web.yaml" button="Start workload" busy={busy !== null}
          onGo={(manifest) => run("apply", { manifest })} />
      )}
      {real && can("image_load") && ov.images.length === 0 && (
        <Typed label="Image (tag)" placeholder="shop-web:dev" button="Load image" busy={busy !== null}
          onGo={(image) => run("image_load", { image })} />
      )}

      {real && ov.images.length > 0 && can("image_load") && (
        <div className={styles.block} aria-label="Local images">
          <h4>Local images</h4>
          {ov.images.map((img) => (
            <div key={img} className={styles.row}>
              <code>{img}</code>
              <button type="button" disabled={busy !== null} onClick={() => run("image_load", { image: img })}>
                Load image
              </button>
            </div>
          ))}
        </div>
      )}

      {!foreign && (
        <Kinds
          ov={ov}
          real={real}
          canStop={can("workload_stop")}
          canLogs={can("logs")}
          busy={busy}
          run={run}
          onNavigate={onNavigate}
        />
      )}

      {real && !ov.starting && helmApi && <HelmCard api={helmApi} said={refusal?.error} />}

      {logs && (
        <div className={styles.block} aria-label={`Logs for ${logs.pod}`}>
          {(() => {
            // A pod with several containers: pick which one's lines (`kubectl logs -c`).
            const names = ov.workloads.flatMap((w) => w.pods).find((p) => p.id === logs.pod)?.containers?.map((c) => c.name) ?? [];
            return names.length > 1 ? (
              <label>
                Container{" "}
                <select value={logs.container ?? ""} disabled={busy !== null}
                  onChange={(e) => void run("logs", { target: logs.pod, ...(e.target.value ? { container: e.target.value } : {}) })}>
                  <option value="">Default</option>
                  {names.map((n) => <option key={n} value={n}>{n}</option>)}
                </select>
              </label>
            ) : null;
          })()}
          <pre className={styles.logs}>{logs.lines.join("\n") || "No log lines"}</pre>
          <button type="button" onClick={() => setLogs(null)}>
            Close logs
          </button>
        </div>
      )}
    </section>
  );
}

interface KindProps {
  real: boolean;
  canStop: boolean;
  canLogs: boolean;
  busy: string | null;
  run(a: KubeAction, args: KubeActionArgs): Promise<void>;
  onNavigate?(to: KubeNavigate): void;
}

const KINDS = ["Workloads", "Services", "Pods", "Events", "Nodes"] as const;
type Kind = (typeof KINDS)[number];

/** One namespace (or all) of the cluster, a tab per kind with its count. Nodes and their events
 *  belong to no namespace: the nodes always show, their events under "All namespaces". */
function Kinds({ ov, ...rest }: KindProps & { ov: KubeOverview }) {
  const [picked, setPicked] = useState("");
  const [kind, setKind] = useState<Kind>("Workloads");
  const id = useId();
  const tabs = useRef<Partial<Record<Kind, HTMLButtonElement | null>>>({});
  const [allServices, allEvents, nodes] = [ov.services ?? [], ov.events ?? [], ov.nodes ?? []];
  const namespaces = [...new Set([...ov.workloads, ...allServices, ...allEvents].map((r) => r.namespace).filter(Boolean))].sort();
  // A namespace that is gone after a refresh falls back to all of them.
  const ns = namespaces.includes(picked) ? picked : "";
  const here = <T extends { namespace: string }>(rows: T[]) => (ns ? rows.filter((r) => r.namespace === ns) : rows);
  const [workloads, services, events] = [here(ov.workloads), here(allServices), here(allEvents)];
  const pods = workloads.flatMap((w) => w.pods);
  const count: Record<Kind, number> = { Workloads: workloads.length, Services: services.length, Pods: pods.length, Events: events.length, Nodes: nodes.length };

  const onKey = (e: KeyboardEvent) => {
    const at = KINDS.indexOf(kind);
    const keys: Partial<Record<string, number>> = { ArrowRight: at + 1, ArrowLeft: at - 1 + KINDS.length, Home: 0, End: KINDS.length - 1 };
    const to = keys[e.key];
    if (to === undefined) return;
    e.preventDefault();
    const next = KINDS[to % KINDS.length];
    setKind(next);
    tabs.current[next]?.focus();
  };

  return (
    <>
      <div className={styles.row}>
        <label>
          Namespace{" "}
          <select value={ns} onChange={(e) => setPicked(e.target.value)}>
            <option value="">All namespaces</option>
            {namespaces.map((n) => (
              <option key={n} value={n}>
                {n}
              </option>
            ))}
          </select>
        </label>
        <div role="tablist" aria-label="Kinds" className={styles.row} onKeyDown={onKey}>
          {KINDS.map((k) => (
            <button
              key={k}
              ref={(el) => {
                tabs.current[k] = el;
              }}
              type="button"
              role="tab"
              id={`${id}-${k}`}
              aria-selected={k === kind}
              aria-controls={`${id}-panel`}
              tabIndex={k === kind ? 0 : -1}
              className={k === kind ? `${styles.link} ${styles.badgeCluster}` : styles.link}
              onClick={() => setKind(k)}
            >
              {k} {count[k]}
            </button>
          ))}
        </div>
      </div>
      {ov.objects_error && (
        <p role="status" className={styles.muted}>
          Deployments, services and nodes couldn't be read: {ov.objects_error}
        </p>
      )}
      <div role="tabpanel" id={`${id}-panel`} aria-labelledby={`${id}-${kind}`}>
        {kind === "Workloads" && <Workloads workloads={workloads} {...rest} />}
        {kind === "Services" && <Rows label="Services" none="No services." rows={services.map((s) => <ServiceRow key={`${s.namespace}/${s.name}`} s={s} />)} />}
        {kind === "Pods" && <Rows label="Pods" none="No pods." rows={pods.map((p) => <PodRow key={p.id} p={p} withNamespace {...rest} />)} />}
        {kind === "Events" && <Rows label="Events" none="No recent events." rows={events.map((e, i) => <EventRow key={i} e={e} />)} />}
        {kind === "Nodes" && <Rows label="Nodes" none="No nodes." rows={nodes.map((n) => <NodeRow key={n.name} n={n} />)} />}
      </div>
    </>
  );
}

function Rows({ label, none, rows }: { label: string; none: string; rows: ReactNode[] }) {
  if (rows.length === 0) return <p className={styles.muted}>{none}</p>;
  return (
    <div className={styles.block} aria-label={label}>
      {rows}
    </div>
  );
}

function ServiceRow({ s }: { s: KubeService }) {
  const ports = s.ports.map((p) => {
    const target = p.target != null && p.target !== p.port ? ` → ${p.target}` : "";
    return `${p.port}${target}/${p.protocol ?? "TCP"}${p.node_port ? ` (node port ${p.node_port})` : ""}`;
  });
  return (
    <div className={styles.row} data-testid={`service-${s.namespace}/${s.name}`}>
      <strong>{s.name}</strong>
      <span className={styles.muted}>{s.namespace}</span>
      <span>{s.type}</span>
      <span>{ports.join(", ") || "no ports"}</span>
    </div>
  );
}

function EventRow({ e }: { e: KubeEvent }) {
  return (
    <div className={styles.row} data-testid="kube-event">
      <span className={e.type === "Warning" ? styles.badgeFiles : styles.muted}>{e.reason || e.type || "Event"}</span>
      <strong>{e.about}</strong>
      {e.namespace && <span className={styles.muted}>{e.namespace}</span>}
      <span>{e.message}</span>
      {(e.count ?? 0) > 1 && <span className={styles.muted}>{e.count} times</span>}
    </div>
  );
}

function NodeRow({ n }: { n: KubeNode }) {
  return (
    <div className={styles.row} data-testid={`node-${n.name}`}>
      <strong>{n.name}</strong>
      <span className={n.state === "Ready" ? undefined : styles.bad}>{n.state === "Ready" ? "ready" : `not ready${n.reason ? `: ${n.reason}` : ""}`}</span>
      {n.role && <span>{n.role}</span>}
      {n.version && <span className={styles.muted}>{n.version}</span>}
    </div>
  );
}

function PodRow({ p, real, canLogs, busy, run, withNamespace = false }: KindProps & { p: KubePod; withNamespace?: boolean }) {
  return (
    <div className={`${styles.row} ${styles.pod}`} data-testid={`pod-${p.id}`}>
      <span className={POD_BAD.has(p.state) ? styles.bad : undefined}>
        {p.name}: {p.state}
      </span>
      {withNamespace && <span className={styles.muted}>{p.namespace}</span>}
      <span>{p.restarts} restarts</span>
      <span>{real ? meterText(p.meter) : "simulated"}</span>
      {p.events.length > 0 && <span className={styles.muted}>{p.events[p.events.length - 1]}</span>}
      {canLogs && (
        <button type="button" disabled={busy !== null} onClick={() => run("logs", { target: p.id })}>
          Logs
        </button>
      )}
      {p.containers && p.containers.length > 0 && (
        <ul aria-label={`Containers of ${p.name}`}>
          {p.containers.map((c) => (
            <li key={c.name} className={c.state === "running" ? undefined : styles.bad}>
              {c.name}: {c.state}
              {c.reason ? ` (${c.reason})` : ""}
              {c.restarts ? ` · ${c.restarts} restarts` : ""}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

function Workloads({ workloads, ...rest }: KindProps & { workloads: KubeWorkload[] }) {
  const { real, canStop, busy, run, onNavigate } = rest;
  const byNs = new Map<string, KubeWorkload[]>();
  for (const w of workloads) byNs.set(w.namespace, [...(byNs.get(w.namespace) ?? []), w]);
  if (byNs.size === 0) return <p className={styles.muted}>No workloads yet.</p>;
  return (
    <div className={styles.block} aria-label="Workloads">
      {[...byNs].map(([ns, list]) => (
        <div key={ns} aria-label={`Namespace ${ns}`}>
          <h4>{ns}</h4>
          {list.map((w) => (
            <div key={w.id} className={styles.workload}>
              <div className={styles.row}>
                <strong>
                  {w.kind}/{w.name}
                </strong>
                {real && w.rollout && (
                  <span data-testid={`rollout-${w.id}`}>
                    {w.rollout.ready}/{w.rollout.desired} ready · {w.rollout.updated} updated
                  </span>
                )}
                {w.warning && (
                  <span className={styles.badgeFiles} data-testid={`warning-${w.id}`} title={w.warning.message}>
                    Warning: {w.warning.reason}
                  </span>
                )}
                {w.project && (
                  <button type="button" className={styles.link} onClick={() => onNavigate?.({ kind: "project", project: w.project! })}>
                    {w.project}
                  </button>
                )}
                {canStop && (
                  <button type="button" disabled={busy !== null} onClick={() => run("workload_stop", { target: w.id })}>
                    Stop workload
                  </button>
                )}
              </div>
              {w.pods.map((p) => (
                <PodRow key={p.id} p={p} {...rest} />
              ))}
            </div>
          ))}
        </div>
      ))}
    </div>
  );
}

/** Kept claims with Delete; when the overview names none (a stop refused over claims), the
 *  person types the claim the refusal is about. */
function Claims({ claims, busy, onDelete }: { claims: KubeClaim[]; busy: boolean; onDelete(id: string): void }) {
  const [typed, setTyped] = useState("");
  const id = typed.trim();
  return (
    <div className={styles.block} aria-label="Kept claims">
      <h4>Kept data (PersistentVolumeClaims)</h4>
      <p className={styles.muted}>Agents can't delete these. Delete a claim's data here before the cluster is removed.</p>
      {claims.map((c) => (
        <div key={`${c.namespace}/${c.name}`} className={styles.row}>
          <code>
            {c.namespace}/{c.name}
          </code>
          {c.size && <span>{c.size}</span>}
          <button type="button" disabled={busy} aria-label={`Delete claim ${c.namespace}/${c.name}…`} onClick={() => onDelete(`${c.namespace}/${c.name}`)}>
            Delete…
          </button>
        </div>
      ))}
      {claims.length === 0 && (
        <div className={styles.row}>
          <label>
            Claim (namespace/name){" "}
            <input value={typed} onChange={(e) => setTyped(e.target.value)} placeholder="default/data-db-0" spellCheck={false} />
          </label>
          <button type="button" disabled={busy || !CLAIM_ID.test(id)} onClick={() => onDelete(id)}>
            Delete claim…
          </button>
        </div>
      )}
    </div>
  );
}

/** One typed value and its button: no spaces or quotes (the backend refuses them too). */
function Typed({ label, placeholder, button, busy, onGo }: { label: string; placeholder: string; button: string; busy: boolean; onGo(v: string): void }) {
  const [typed, setTyped] = useState("");
  const v = typed.trim();
  return (
    <div className={`${styles.block} ${styles.row} ${styles.typed}`}>
      <label>
        {label}{" "}
        <input value={typed} onChange={(e) => setTyped(e.target.value)} placeholder={placeholder} spellCheck={false} />
      </label>
      <button type="button" disabled={busy || !v || /[\s'"]/.test(v)} onClick={() => onGo(v)}>
        {button}
      </button>
    </div>
  );
}

function RefusalNote({ r }: { r: Refusal }) {
  return (
    <p role="alert" className={styles.alert}>
      {r.error}
      {r.fix ? ` — ${r.fix}` : ""}
    </p>
  );
}

/** The calls of the two parts for one chat's cluster (`sandboxApi.ts`); without them the parts stay away. */
export interface ClusterPartApis {
  helmApi?(chatId: string): HelmCardApi;
  optionsApi?(chatId: string): ClusterOptionsApi;
}

/** What the page knows of the chats' names. */
interface ChatNames {
  /** Titles by chat id, from the Sandbox tab's rows. */
  chatTitles?: Readonly<Record<string, string>>;
  /** The chat last shown in Ducky. */
  openChatId?: string;
}

/** `named`: several chats are listed, each under its own name. */
function ChatCluster({ chatId, narrow, captureFocus, helmApi, optionsApi, chatTitles, openChatId, named = false }: ClusterPartApis & ChatNames & { chatId: string; narrow?: boolean; named?: boolean; captureFocus?(): () => void }) {
  // A chat without a row yet: its title from the chat list Ducky's header keeps.
  const listed = useSyncExternalStore(subscribeChatTitles, () => chatTitleFor(chatId));
  const known = (chatTitles?.[chatId] || listed).trim();
  const title = known === chatId ? "" : known;
  const api = useMemo(() => panelKubeApi(chatId), [chatId]);
  const helm = useMemo(() => helmApi?.(chatId), [helmApi, chatId]);
  const options = useMemo(() => optionsApi?.(chatId), [optionsApi, chatId]);
  const pane = <KubernetesPane api={api} narrow={narrow} captureFocus={captureFocus} helmApi={helm} optionsApi={options} owner={forChat(title, chatId === openChatId)} ownerShown={named} />;
  if (!named) return pane;
  const heading = title || "A chat that has no title yet";
  return (
    <section aria-label={heading}>
      <h4>{heading}</h4>
      {pane}
    </section>
  );
}

/** The "clusters" slot's page: the shell imports this lazily when the tab opens. One pane per chat:
 *  the selected row's or the tab's chat, else each chat that has a cluster or Kubernetes rows, else
 *  the open chat (its first start has no row while Ducky's Linux VM is set up). */
export default function ClustersPage({ narrow, captureFocus, chatId = "", chatIds = [], ...parts }: SandboxPageProps & ClusterPartApis & ChatNames & { chatId?: string; chatIds?: readonly string[] }) {
  const chats = chatId ? [chatId] : [...new Set(chatIds.filter(Boolean))];
  if (!chats.length) return <section className={styles.pane} aria-label="Kubernetes"><p className={styles.muted} role="status">{NO_KUBE_CHAT}</p></section>;
  const { helmApi, optionsApi, chatTitles, openChatId } = parts;
  // Keyed by chat: a question open for one chat never stays open for the next one.
  return (
    <>
      {chats.map((c) => (
        <ChatCluster key={c} chatId={c} named={chats.length > 1} narrow={narrow} captureFocus={captureFocus}
          helmApi={helmApi} optionsApi={optionsApi} chatTitles={chatTitles} openChatId={openChatId} />
      ))}
    </>
  );
}

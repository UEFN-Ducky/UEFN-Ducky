// Kubernetes page (S8.45): keeps "Kubernetes files" (a local simulation, no cluster
// memory) apart from a real isolated cluster that Ducky runs in its own machine.
// Nothing starts on its own: a cluster starts only after the person reviews its
// memory, what works and what doesn't. Ducky never uses the host's kube context.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { getApi } from "../../hooks/usePanelApi";
import type {
  SandboxBudget,
  SandboxErrorCode,
  SandboxJob,
  SandboxMeter,
  SandboxReply,
  SandboxRowState,
} from "../../types/panel";
import type { SandboxPageProps } from "./pageContract";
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
}

export interface KubeActionArgs {
  target?: string;
  manifest?: string;
  image?: string;
  /** `logs`: one container of a pod with several; none reads the pod's default one. */
  container?: string;
}

export interface KubeApi {
  overview(project?: string): Promise<SandboxReply<{ overview: KubeOverview }>>;
  action(
    action: KubeAction,
    args: KubeActionArgs,
    generation: number,
  ): Promise<SandboxReply<{ job?: SandboxJob; lines?: string[] }>>;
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
  return m ? `${mb(m.memory_mb)} · ${Math.round(m.cpu_percent)}% CPU` : "use unavailable";
}

const POD_BAD = new Set(["failed", "crashloop"]);

/** Panel methods not yet in PanelApi's type. Arguments bind by position, `chat_id` last
 *  (`project=''`, `chat_id=''` / `action`, `args`, `generation`, `chat_id=''`). */
interface KubePanelMethods {
  sandbox_kube_overview?: (project: string, chatId: string) => Promise<unknown>;
  sandbox_kube_action?: (action: KubeAction, args: KubeActionArgs & { chat_id: string }, generation: number, chatId: string) => Promise<unknown>;
}

/** Why the Clusters page has no cluster or actions: no chat owns what it would show. */
export const NO_KUBE_CHAT = "Pick a row or open the Sandbox tab from a chat: a cluster belongs to one chat.";

const disconnected = { ok: false as const, code: "disconnected" as const, error: "Ducky's backend is not answering" };

/** `sandbox_kube_overview` as the backend answers it: the chat's cluster and what runs in it. */
export interface KubeWire {
  ok: boolean;
  /** none | stopped | running | unsupported | unreachable */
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
    pods: {
      name: string;
      state: string;
      restarts: number;
      containers?: KubeContainer[];
      events?: { type?: string; reason?: string; message?: string; count?: number }[];
    }[];
  }[];
  claims?: KubeClaim[];
  /** The page's actions, when the backend lists them; else `KUBE_RUNS` for the state. */
  supports?: KubeAction[];
}

/** What `sandbox_kube_action` runs (`tools.rs` tab_kube_action) for a running cluster, and for one that isn't.
 *  `claim_delete` shows with the claims, not through this list. */
export const KUBE_RUNS: { running: KubeAction[]; idle: KubeAction[] } = {
  running: ["cluster_stop", "cluster_remove", "apply", "workload_stop", "image_load", "logs"],
  idle: ["cluster_start"],
};

/** A cluster's size by default (Clusters budget, automatic): the overview doesn't send one. */
const CLUSTER_SIZE = { memory_mb: 4096, cpus: 2 };

const POD_STATE: Record<string, KubePod["state"]> = { Running: "running", Pending: "pending", Failed: "failed", Succeeded: "stopped", CrashLoopBackOff: "crashloop" };

/** The backend's overview as the page's: a cluster it names is Ducky's own (it is found in Ducky's registry). */
export function fromKubeWire(w: KubeWire): SandboxReply<{ overview: KubeOverview }> {
  if (!w.ok) return { ok: false, code: w.code ?? "unavailable", error: w.error ?? "The cluster didn't answer.", fix: w.fix } as SandboxReply<{ overview: KubeOverview }>;
  const running = w.state === "running";
  const cluster: KubeCluster | null = w.cluster
    ? { id: w.cluster, name: w.cluster, state: running ? "running" : "stopped", owned: true, ...CLUSTER_SIZE, meter: null, discards: [] }
    : null;
  const overview: KubeOverview = {
    mode: cluster ? "cluster" : "files",
    machine: w.state === "unsupported" ? "none" : "ready",
    machine_fix: w.reason,
    cluster,
    required: CLUSTER_SIZE,
    budget: { kind: "clusters", auto: true, ...CLUSTER_SIZE },
    supports: w.supports ?? (running ? KUBE_RUNS.running : KUBE_RUNS.idle),
    unsupported: [],
    workloads: (w.workloads ?? []).map((wl) => ({
      id: `${wl.namespace}/${wl.kind}/${wl.name}`,
      namespace: wl.namespace,
      kind: wl.kind,
      name: wl.name,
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
    action: async (a, args, g) => {
      if (!chatId) return noChat;
      const r = await api()?.sandbox_kube_action?.(a, { ...args, chat_id: chatId }, g, chatId);
      return (r ?? disconnected) as SandboxReply<{ job?: SandboxJob; lines?: string[] }>;
    },
  };
}

export interface KubernetesPaneProps {
  api: KubeApi;
  project?: string;
  narrow?: boolean;
  onNavigate?(to: KubeNavigate): void;
  captureFocus?(): () => void;
}

type Refusal = { code: SandboxErrorCode; error: string; fix?: string };

export function KubernetesPane({ api, project, narrow = false, onNavigate, captureFocus }: KubernetesPaneProps) {
  const [ov, setOv] = useState<KubeOverview | null>(null);
  const [gen, setGen] = useState(0);
  const [refusal, setRefusal] = useState<Refusal | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [confirm, setConfirm] = useState<"start" | "remove" | null>(null);
  const [claimAsk, setClaimAsk] = useState<string | null>(null);
  const [reviewed, setReviewed] = useState(false);
  const [logs, setLogs] = useState<{ pod: string; container?: string; lines: string[] } | null>(null);
  const [reload, setReload] = useState(0);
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
        } else setRefusal(r);
      },
      (e: Error) => live && setRefusal({ code: "disconnected", error: e.message }),
    );
    return () => {
      live = false;
    };
  }, [api, project, reload]);

  const run = useCallback(
    async (action: KubeAction, args: KubeActionArgs = {}) => {
      setBusy(`${action}:${args.target ?? args.image ?? args.manifest ?? ""}`);
      try {
        const r = await api.action(action, args, gen);
        if (!r.ok) {
          setRefusal(r);
          if (r.code === "stale_generation") setReload((n) => n + 1);
          return;
        }
        setRefusal(null);
        if (action === "logs") setLogs({ pod: args.target ?? "", container: args.container, lines: (r.lines ?? []).slice(-MAX_LOG_LINES) });
        else setReload((n) => n + 1);
      } catch (e) {
        setRefusal({ code: "disconnected", error: (e as Error).message });
      } finally {
        setBusy(null);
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
        {refusal ? <RefusalNote r={refusal} /> : <p className={styles.muted}>Loading Kubernetes…</p>}
      </section>
    );
  }

  const cluster = ov.cluster;
  const foreign = cluster !== null && !cluster.owned;
  const real = ov.mode === "cluster" && cluster !== null && !foreign;
  const can = (a: KubeAction) => (ov.supports ?? []).includes(a) && !foreign;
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
          {real && cluster
            ? `Cluster holds ${mb(cluster.memory_mb)} · ${cluster.cpus} cores · now ${meterText(cluster.meter)}`
            : "No cluster running: no cluster memory used"}
        </span>
        <button type="button" className={styles.link} onClick={() => onNavigate?.({ kind: "limits", budget: "clusters" })}>
          Clusters budget
        </button>
      </header>

      {foreign && (
        <p role="alert" className={styles.alert}>
          “{cluster!.name}” is not a cluster Ducky made, so this page won't touch it. Ducky only uses its own isolated
          cluster, never your computer's current Kubernetes context.
        </p>
      )}

      {refusal && <RefusalNote r={refusal} />}

      {!real && !foreign && (
        <div className={styles.block}>
          <button type="button" disabled={startBlock !== null || busy !== null} onClick={() => openConfirm("start")}>
            Start a real cluster…
          </button>
          {startBlock && (
            <p className={styles.muted} data-testid="kube-start-block">
              {startBlock}
            </p>
          )}
        </div>
      )}

      {real && cluster && (
        <div className={styles.block}>
          <span>
            {cluster.name}: {cluster.state}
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

      {confirm === "start" && (
        <div role="dialog" aria-label="Start a real cluster" className={styles.dialog}>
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
          <p>Removing “{cluster.name}” throws away:</p>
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
        <Workloads
          ov={ov}
          real={real}
          canStop={can("workload_stop")}
          canLogs={can("logs")}
          busy={busy}
          run={run}
          onNavigate={onNavigate}
        />
      )}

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

function Workloads({
  ov,
  real,
  canStop,
  canLogs,
  busy,
  run,
  onNavigate,
}: {
  ov: KubeOverview;
  real: boolean;
  canStop: boolean;
  canLogs: boolean;
  busy: string | null;
  run(a: KubeAction, args: KubeActionArgs): Promise<void>;
  onNavigate?(to: KubeNavigate): void;
}) {
  const byNs = new Map<string, KubeWorkload[]>();
  for (const w of ov.workloads) byNs.set(w.namespace, [...(byNs.get(w.namespace) ?? []), w]);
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
                <div key={p.id} className={`${styles.row} ${styles.pod}`} data-testid={`pod-${p.id}`}>
                  <span className={POD_BAD.has(p.state) ? styles.bad : undefined}>
                    {p.name}: {p.state}
                  </span>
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
      <p className={styles.muted}>Agents can't delete these. Delete a claim's data here before the cluster stops.</p>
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
    <div className={`${styles.block} ${styles.row}`}>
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

function ChatCluster({ chatId, narrow, captureFocus }: { chatId: string; narrow?: boolean; captureFocus?(): () => void }) {
  const api = useMemo(() => panelKubeApi(chatId), [chatId]);
  return <KubernetesPane api={api} narrow={narrow} captureFocus={captureFocus} />;
}

/** The "clusters" slot's page: the shell imports this lazily when the tab opens. One pane per chat:
 *  the selected row's or the tab's chat, else each chat that has a cluster or Kubernetes rows. */
export default function ClustersPage({ narrow, captureFocus, chatId = "", chatIds = [] }: SandboxPageProps & { chatId?: string; chatIds?: readonly string[] }) {
  const chats = chatId ? [chatId] : [...new Set(chatIds.filter(Boolean))];
  if (!chats.length) return <section className={styles.pane} aria-label="Kubernetes"><p className={styles.muted} role="status">{NO_KUBE_CHAT}</p></section>;
  if (chats.length === 1) return <ChatCluster chatId={chats[0]} narrow={narrow} captureFocus={captureFocus} />;
  return (
    <>
      {chats.map((c) => (
        <section key={c} aria-label={`Chat ${c}`}>
          <h4>Chat {c}</h4>
          <ChatCluster chatId={c} narrow={narrow} captureFocus={captureFocus} />
        </section>
      ))}
    </>
  );
}

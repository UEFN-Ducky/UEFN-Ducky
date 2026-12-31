// What a person changes about a cluster without typing a command: its Kubernetes version and
// nodes, copies, restarts, ports on this PC, one resource's YAML, their own kubectl, and a reset.
import { useCallback, useEffect, useRef, useState } from "react";
import { copyTextOrThrow } from "../../utils/copyText";
import { followStart } from "./clusterStart";
import type { KubeAnswer, KubeJobAnswer } from "./KubernetesPane";
import styles from "./KubernetesPane.module.css";

export interface ClusterRefusal {
  ok: false;
  error: string;
  /** "confirm" = ask first: `loses` says what goes. */
  code?: string;
  fix?: string;
  loses?: string[];
  /** The YAML line a refusal is about, from 1. */
  line?: number;
}
export type ClusterAnswer<T = object> = ({ ok: true } & T) | ClusterRefusal;

/** `sandbox_cluster_options("get")`. `need_mb[n - 1]` is what n nodes need. */
export interface ClusterChoice {
  version: string;
  nodes: number;
  versions: string[];
  max_nodes: number;
  need_mb: number[];
  budget_mb: number;
  cluster: string | null;
  running: boolean;
}

/** A workload, service or claim: `id` is "namespace/Kind/name". */
export interface ClusterThing {
  id: string;
  kind: string;
  namespace: string;
  name: string;
  copies?: number;
  ready?: number;
  ports?: number[];
}

export interface ClusterPort {
  /** "namespace/kind/name:port" */
  target: string;
  name: string;
  port: number;
  local: number;
  url: string;
}

export interface ClusterGiven {
  version?: string;
  nodes?: number;
  confirmed?: boolean;
  target?: string;
  copies?: number;
  yaml?: string;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. Each is one panel
 *  method for one chat: `sandbox_cluster_options(action, options, chat_id)`,
 *  `sandbox_cluster_forward(action, target, chat_id)` and `sandbox_kubeconfig(action, chat_id)`. */
export interface ClusterOptionsApi {
  get(): Promise<ClusterAnswer<ClusterChoice>>;
  things(): Promise<ClusterAnswer<{ things: ClusterThing[] }>>;
  change(
    action: "set" | "start" | "reset" | "scale" | "restart" | "yaml_check" | "yaml_apply",
    given: ClusterGiven,
  ): Promise<ClusterAnswer>;
  /** How a start that goes on by itself is getting on (`sandbox_job`). */
  job?(id: string): Promise<KubeJobAnswer>;
  logs(target: string): Promise<ClusterAnswer<{ lines?: string[] }>>;
  yaml(target: string): Promise<ClusterAnswer<{ yaml?: string }>>;
  forward(action: "open" | "close" | "list", target?: string): Promise<ClusterAnswer<{ ports: ClusterPort[] }>>;
  kubeconfig(action: "status" | "copy" | "add" | "remove"): Promise<ClusterAnswer<{ context?: string | null; kubeconfig?: string; note?: string }>>;
}

const gb = (mb: number) => `${Math.round((mb / 1024) * 10) / 10} GB`;

/** Why `nodes` can't be chosen, or null. */
export function tooManyNodes(choice: ClusterChoice, nodes: number): string | null {
  const need = choice.need_mb[nodes - 1] ?? 0;
  if (need <= choice.budget_mb) return null;
  return `${nodes} nodes need ${gb(need)}; the clusters may use ${gb(choice.budget_mb)}. Choose fewer nodes, or raise the Clusters budget under Limits.`;
}

const nodesText = (n: number) => (n === 1 ? "1 node" : `${n} nodes: 1 control, ${n - 1} ${n === 2 ? "worker" : "workers"}`);

const WORKLOADS = new Set(["Deployment", "StatefulSet", "DaemonSet"]);

type Ask = { title: string; loses: string[]; yes(): void };

export default function ClusterOptions({ api, said, onChanged }: { api: ClusterOptionsApi; /** An error the page shows already: not said again here. */ said?: string; /** The cluster changed: the page reads it again. */ onChanged?(): void }) {
  const [choice, setChoice] = useState<ClusterChoice | null>(null);
  const [version, setVersion] = useState("");
  const [nodes, setNodes] = useState(1);
  const [things, setThings] = useState<ClusterThing[]>([]);
  const [ports, setPorts] = useState<ClusterPort[]>([]);
  const [context, setContext] = useState<string | null>(null);
  const [refusal, setRefusal] = useState<ClusterRefusal | null>(null);
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const [ask, setAsk] = useState<Ask | null>(null);
  const [logs, setLogs] = useState<{ id: string; lines: string[] } | null>(null);
  const [editing, setEditing] = useState<{ id: string; yaml: string } | null>(null);
  const live = useRef(true);
  /** Aborted when the card closes or shows another chat's cluster: a start goes on, nobody asks after it here. */
  const closed = useRef(new AbortController());

  /** One read: its refusal is shown, its answer handed back. */
  const read = useCallback(async <T,>(work: () => Promise<ClusterAnswer<T>>): Promise<({ ok: true } & T) | null> => {
    try {
      const r = await work();
      if (!live.current) return null;
      if (r.ok) return r as { ok: true } & T;
      setRefusal(r as ClusterRefusal);
    } catch (e) {
      if (live.current) setRefusal({ ok: false, error: (e as Error).message });
    }
    return null;
  }, []);

  /** One click: the buttons wait for its answer. */
  const call = async <T,>(work: () => Promise<ClusterAnswer<T>>): Promise<({ ok: true } & T) | null> => {
    setBusy(true);
    setNote("");
    setRefusal(null);
    const r = await read(work);
    if (live.current) setBusy(false);
    return r;
  };

  const load = useCallback(async () => {
    const got = await read(() => api.get());
    if (!got) return null;
    setChoice(got);
    setVersion(got.version);
    setNodes(got.nodes);
    if (!got.running) {
      setThings([]);
      setPorts([]);
      return got;
    }
    const [inside, open, kubectl] = await Promise.all([read(() => api.things()), read(() => api.forward("list")), read(() => api.kubeconfig("status"))]);
    if (inside) setThings(inside.things);
    if (open) setPorts(open.ports);
    if (kubectl) setContext(kubectl.context ?? null);
    return got;
  }, [api, read]);

  useEffect(() => {
    live.current = true;
    const now = new AbortController();
    closed.current = now;
    setBusy(false);
    setNote("");
    void load();
    return () => {
      live.current = false;
      now.abort();
    };
  }, [load]);

  const changed = async (text: string) => {
    await load();
    setNote(text);
    onChanged?.();
  };

  /** A change that may first ask what is lost (`code: "confirm"`). Its start is followed to the end:
   *  `done` is said once the cluster runs. */
  const change = async (action: "set" | "start" | "reset", given: ClusterGiven, done: string, title: string) => {
    setBusy(true);
    setNote("");
    const { signal } = closed.current;
    let r: ClusterAnswer;
    try {
      r = await api.change(action, given);
      if (r.ok && !signal.aborted) {
        setRefusal(null);
        // Asked again as a plain start: the choice is saved, and a second reset would delete again.
        const again = async () => (await api.change("start", {})) as KubeAnswer;
        r = await followStart(api, r as KubeAnswer, again, (text) => signal.aborted || setNote(text), signal);
      }
    } catch (e) {
      r = { ok: false, error: (e as Error).message };
    }
    if (signal.aborted) return;
    setBusy(false);
    setNote("");
    if (r.ok) {
      setRefusal(null);
      const got = await load();
      if (signal.aborted) return;
      if (got?.running) setNote(done);
      onChanged?.();
    } else if (r.code === "confirm") {
      setRefusal(null);
      setAsk({ title, loses: r.loses ?? [], yes: () => void change(action, { ...given, confirmed: true }, done, title) });
    } else {
      setRefusal(r);
      // The old cluster may be gone though the new one did not start: both parts of the page look again.
      if (action !== "start") {
        void load();
        onChanged?.();
      }
    }
  };

  if (!choice) {
    return (
      <section className={styles.block} aria-label="Cluster options">
        {!refusal ? <p role="status" className={styles.muted}>Loading cluster options…</p> : refusal.error === said ? <p className={styles.muted}>The cluster options could not be read.</p> : <Refused r={refusal} />}
      </section>
    );
  }

  const tooMany = tooManyNodes(choice, nodes);
  const same = version === choice.version && nodes === choice.nodes;
  const workloads = things.filter((t) => WORKLOADS.has(t.kind));
  const services = things.filter((t) => t.kind === "Service");
  const openPort = (t: ClusterThing, port: number) =>
    void call(() => api.forward("open", `${t.id}:${port}`)).then((r) => r && setPorts(r.ports));
  const edit = (id: string) =>
    void call(() => api.yaml(id)).then((r) => r && setEditing({ id, yaml: r.yaml ?? "" }));

  return (
    <section className={styles.block} aria-label="Cluster options">
      <h4>Cluster options</h4>
      <div className={styles.row}>
        <label>
          Kubernetes{" "}
          <select value={version} disabled={busy} onChange={(e) => setVersion(e.target.value)}>
            {choice.versions.map((v) => (
              <option key={v} value={v}>
                {v}
              </option>
            ))}
          </select>
        </label>
        <label>
          Nodes{" "}
          <select value={nodes} disabled={busy} onChange={(e) => setNodes(Number(e.target.value))}>
            {Array.from({ length: choice.max_nodes }, (_, i) => i + 1).map((n) => (
              <option key={n} value={n}>
                {n}
              </option>
            ))}
          </select>
        </label>
        <span className={styles.muted} data-testid="cluster-need">
          {nodesText(nodes)}, {gb(choice.need_mb[nodes - 1] ?? 0)} together
        </span>
        {choice.cluster ? (
          <button type="button" disabled={busy || same || tooMany !== null} onClick={() => void change("set", { version, nodes }, "The cluster was made again and runs.", "Make the cluster again?")}>
            Change…
          </button>
        ) : (
          <button type="button" disabled={busy || tooMany !== null} onClick={() => void change("start", { version, nodes }, "The cluster runs.", "Start the cluster?")}>
            Start cluster
          </button>
        )}
        {choice.cluster && (
          <button type="button" disabled={busy} onClick={() => void change("reset", {}, "The cluster is empty again.", "Reset the cluster?")}>
            Reset…
          </button>
        )}
      </div>
      {tooMany && (
        <p role="alert" className={styles.alert}>
          {tooMany}
        </p>
      )}
      {refusal && !editing && refusal.error !== said && <Refused r={refusal} />}
      {note && (
        <p role="status" className={styles.muted}>
          {note}
        </p>
      )}

      {ask && (
        <div role="dialog" aria-label={ask.title} className={styles.dialog}>
          <p>{ask.title} This goes and can't be brought back:</p>
          <ul aria-label="What goes">
            {ask.loses.map((l) => (
              <li key={l}>{l}</li>
            ))}
          </ul>
          <div className={styles.row}>
            {/* Cancel first and focused: the destructive button is never the default. */}
            <button type="button" autoFocus onClick={() => setAsk(null)}>
              Cancel
            </button>
            <button
              type="button"
              className={styles.bad}
              onClick={() => {
                const { yes } = ask;
                setAsk(null);
                yes();
              }}
            >
              Delete and make again
            </button>
          </div>
        </div>
      )}

      {workloads.map((t) => (
        <Workload
          key={`${t.id}:${t.copies}`}
          thing={t}
          busy={busy}
          onScale={(copies) =>
            void call(() => api.change("scale", { target: t.id, copies })).then((r) => r && changed(`${t.name}: ${t.copies} → ${copies} copies`))
          }
          onRestart={() => void call(() => api.change("restart", { target: t.id })).then((r) => r && changed(`${t.name} restarts, one copy after the other.`))}
          onLogs={() => void call(() => api.logs(t.id)).then((r) => r && setLogs({ id: t.id, lines: r.lines ?? [] }))}
          onYaml={() => edit(t.id)}
          onPort={t.kind === "DaemonSet" ? undefined : (port) => openPort(t, port)}
        />
      ))}
      {services.map((t) => (
        <div key={t.id} className={styles.row} data-testid={`thing-${t.id}`}>
          <strong>{t.name}</strong>
          <span className={styles.muted}>Service · {t.namespace}</span>
          <Ports thing={t} busy={busy} onPort={(port) => openPort(t, port)} />
          <button type="button" disabled={busy} onClick={() => edit(t.id)}>
            YAML
          </button>
        </div>
      ))}

      {ports.length > 0 && (
        <ul aria-label="Open ports">
          {ports.map((p) => (
            <li key={p.target} className={styles.row}>
              <span>
                {p.name} → <a href={p.url} target="_blank" rel="noreferrer">{p.url}</a>
              </span>
              <button
                type="button"
                disabled={busy}
                aria-label={`Close ${p.target}`}
                onClick={() => void call(() => api.forward("close", p.target)).then((r) => r && setPorts(r.ports))}
              >
                Close
              </button>
            </li>
          ))}
        </ul>
      )}

      {logs && (
        <div aria-label={`Logs for ${logs.id}`}>
          <pre className={styles.logs}>{logs.lines.join("\n") || "No log lines"}</pre>
          <button type="button" onClick={() => setLogs(null)}>
            Close logs
          </button>
        </div>
      )}

      {editing && (
        <YamlEditor
          key={editing.id}
          id={editing.id}
          text={editing.yaml}
          busy={busy}
          refusal={refusal}
          onApply={async (yaml) => {
            // Checked first: a refused text never reaches the cluster.
            if (!(await call(() => api.change("yaml_check", { yaml })))) return;
            if (!(await call(() => api.change("yaml_apply", { yaml })))) return;
            setEditing(null);
            await changed(`${editing.id} was applied.`);
          }}
          onClose={() => {
            setRefusal(null);
            setEditing(null);
          }}
        />
      )}

      {choice.running && (
        <div className={styles.row} aria-label="Your own kubectl" role="group">
          <button
            type="button"
            disabled={busy}
            onClick={() =>
              void call(() => api.kubeconfig("copy")).then(async (r) => {
                if (!r) return;
                try {
                  await copyTextOrThrow(r.kubeconfig ?? "");
                  setNote("Copied. Whoever has this text can use the cluster.");
                } catch {
                  setRefusal({ ok: false, error: "The clipboard refused the text; nothing was copied." });
                }
              })
            }
          >
            Copy kubeconfig
          </button>
          {context ? (
            <>
              <code>kubectl --context {context} get pods</code>
              <button type="button" disabled={busy} onClick={() => void call(() => api.kubeconfig("remove")).then((r) => r && setContext(null))}>
                Remove from my kubectl
              </button>
            </>
          ) : (
            <button type="button" disabled={busy} onClick={() => void call(() => api.kubeconfig("add")).then((r) => r && setContext(r.context ?? null))}>
              Add to my kubectl
            </button>
          )}
          <span className={styles.muted}>
            {context ? "Any program of yours can use this cluster now." : "Off. Once added, any program of yours can use this cluster."}
          </span>
        </div>
      )}
    </section>
  );
}

function Ports({ thing, busy, onPort }: { thing: ClusterThing; busy: boolean; onPort(port: number): void }) {
  return (
    <>
      {(thing.ports ?? []).map((port) => (
        <button key={port} type="button" disabled={busy} aria-label={`Open port ${port} of ${thing.kind} ${thing.name}`} onClick={() => onPort(port)}>
          Open port {port}
        </button>
      ))}
    </>
  );
}

function Workload({ thing: t, busy, onScale, onRestart, onLogs, onYaml, onPort }: {
  thing: ClusterThing;
  busy: boolean;
  onScale(copies: number): void;
  onRestart(): void;
  onLogs(): void;
  onYaml(): void;
  onPort?(port: number): void;
}) {
  const [copies, setCopies] = useState(t.copies ?? 1);
  return (
    <div className={styles.row} data-testid={`thing-${t.id}`}>
      <strong>{t.name}</strong>
      <span className={styles.muted}>
        {t.kind} · {t.namespace}
        {t.copies != null ? ` · ${t.ready ?? 0} of ${t.copies} ready` : ""}
      </span>
      {t.copies != null && (
        <>
          <input type="number" min={0} max={50} value={copies} disabled={busy} aria-label={`Copies of ${t.name}`} onChange={(e) => setCopies(Number(e.target.value))} />
          {copies !== t.copies && (
            <button type="button" disabled={busy || !Number.isInteger(copies) || copies < 0 || copies > 50} onClick={() => onScale(copies)}>
              {t.copies} → {copies} copies
            </button>
          )}
        </>
      )}
      <button type="button" disabled={busy} aria-label={`Restart ${t.name}`} onClick={onRestart}>
        Restart
      </button>
      <button type="button" disabled={busy} aria-label={`Logs of ${t.name}`} onClick={onLogs}>
        Logs
      </button>
      {onPort && <Ports thing={t} busy={busy} onPort={onPort} />}
      <button type="button" disabled={busy} aria-label={`YAML of ${t.name}`} onClick={onYaml}>
        YAML
      </button>
    </div>
  );
}

function YamlEditor({ id, text, busy, refusal, onApply, onClose }: {
  id: string;
  text: string;
  busy: boolean;
  refusal: ClusterRefusal | null;
  onApply(yaml: string): Promise<void>;
  onClose(): void;
}) {
  const [yaml, setYaml] = useState(text);
  const area = useRef<HTMLTextAreaElement>(null);
  const line = refusal?.line;
  const lines = yaml.split("\n");

  // The refused line is selected, so it is in sight and can be typed over.
  useEffect(() => {
    const el = area.current;
    if (!el || !line) return;
    const all = el.value.split("\n");
    const start = all.slice(0, line - 1).join("\n").length + (line > 1 ? 1 : 0);
    el.focus();
    el.setSelectionRange(start, start + (all[line - 1] ?? "").length);
  }, [refusal, line]);

  return (
    <div role="dialog" aria-label={`YAML of ${id}`} className={styles.dialog}>
      <textarea ref={area} className={styles.logs} rows={18} spellCheck={false} value={yaml} aria-label="YAML" aria-invalid={!!refusal} onChange={(e) => setYaml(e.target.value)} />
      {refusal && (
        <>
          <Refused r={refusal} />
          {line ? (
            <code data-testid="yaml-line">
              {line}: {lines[line - 1]}
            </code>
          ) : null}
        </>
      )}
      <div className={styles.row}>
        <button type="button" disabled={busy || !yaml.trim()} onClick={() => void onApply(yaml)}>
          Check and apply
        </button>
        <button type="button" onClick={onClose}>
          Cancel
        </button>
      </div>
    </div>
  );
}

function Refused({ r }: { r: ClusterRefusal }) {
  return (
    <p role="alert" className={styles.alert}>
      {r.line ? `Line ${r.line}: ` : ""}
      {r.error}
      {r.fix ? ` ${r.fix}` : ""}
    </p>
  );
}

// The Helm releases of a cluster: what is installed, with Upgrade, Roll back and Uninstall,
// and a chart installed from the sandbox or an oci:// address.
import { useCallback, useEffect, useRef, useState } from "react";
import styles from "./KubernetesPane.module.css";

export interface HelmRefusal {
  ok: false;
  /** Helm's own words when helm failed. */
  error: string;
  code?: string;
  fix?: string;
}
export type HelmAnswer<T = object> = ({ ok: true } & T) | HelmRefusal;

export interface HelmRelease {
  name: string;
  namespace: string;
  chart: string;
  version: string;
  app_version?: string;
  /** "deployed", "failed", "pending-upgrade", … */
  state: string;
  revision: number;
  updated: string;
}

export interface HelmRevision {
  revision: number;
  state: string;
  version: string;
  updated: string;
  note?: string;
}

export interface HelmGiven {
  name: string;
  namespace?: string;
  /** A folder or archive in the sandbox, or an oci:// address. */
  chart?: string;
  /** A values file in the sandbox. */
  values?: string;
  revision?: number;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. Each is
 *  `sandbox_helm(action, args, chat_id)` for one chat. */
export interface HelmCardApi {
  list(): Promise<HelmAnswer<{ releases: HelmRelease[] }>>;
  history(release: HelmGiven): Promise<HelmAnswer<{ revisions: HelmRevision[] }>>;
  run(action: "install" | "upgrade" | "rollback" | "uninstall", given: HelmGiven): Promise<HelmAnswer>;
}

type Open =
  | { kind: "install" }
  | { kind: "upgrade"; release: HelmRelease }
  | { kind: "rollback"; release: HelmRelease; revisions: HelmRevision[] }
  | { kind: "uninstall"; release: HelmRelease };

const idOf = (r: HelmRelease) => `${r.namespace}/${r.name}`;

export default function HelmCard({ api, said, onChanged }: { api: HelmCardApi; /** An error the page shows already: not said again here. */ said?: string; /** The workloads changed: the page reads them again. */ onChanged?(): void }) {
  const [releases, setReleases] = useState<HelmRelease[] | null>(null);
  const [refusal, setRefusal] = useState<HelmRefusal | null>(null);
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const [open, setOpen] = useState<Open | null>(null);
  const live = useRef(true);

  const load = useCallback(async () => {
    try {
      const r = await api.list();
      if (!live.current) return;
      if (r.ok) setReleases(r.releases);
      else setRefusal(r);
    } catch (e) {
      if (live.current) setRefusal({ ok: false, error: (e as Error).message });
    }
  }, [api]);

  useEffect(() => {
    live.current = true;
    void load();
    return () => {
      live.current = false;
    };
  }, [load]);

  const run = async (action: "install" | "upgrade" | "rollback" | "uninstall", given: HelmGiven, done: string) => {
    setBusy(true);
    setRefusal(null);
    setNote("");
    try {
      const r = await api.run(action, given);
      if (!live.current) return;
      if (r.ok) {
        setOpen(null);
        setNote(done);
        onChanged?.();
      } else setRefusal(r);
      // A failed install or upgrade leaves a release in the state "failed": show it too.
      await load();
    } catch (e) {
      if (live.current) setRefusal({ ok: false, error: (e as Error).message });
    } finally {
      if (live.current) setBusy(false);
    }
  };

  const askRollback = async (release: HelmRelease) => {
    setBusy(true);
    setRefusal(null);
    setNote("");
    try {
      const r = await api.history({ name: release.name, namespace: release.namespace });
      if (!live.current) return;
      if (r.ok) setOpen({ kind: "rollback", release, revisions: r.revisions.filter((v) => v.revision !== release.revision) });
      else setRefusal(r);
    } catch (e) {
      if (live.current) setRefusal({ ok: false, error: (e as Error).message });
    } finally {
      if (live.current) setBusy(false);
    }
  };

  const show = (next: Open) => {
    setRefusal(null);
    setNote("");
    setOpen(next);
  };
  const close = () => setOpen(null);

  return (
    <section className={styles.block} aria-label="Helm releases">
      <div className={styles.row}>
        <h4>Helm releases</h4>
        <button type="button" disabled={busy} onClick={() => show({ kind: "install" })}>
          Install a chart…
        </button>
      </div>

      {refusal && refusal.error !== said && (
        <pre role="alert" className={`${styles.alert} ${styles.logs}`}>
          {refusal.error}
          {refusal.fix ? `\n${refusal.fix}` : ""}
        </pre>
      )}
      {note && (
        <p role="status" className={styles.muted}>
          {note}
        </p>
      )}

      {releases === null
        ? !refusal && <p role="status" className={styles.muted}>Loading releases…</p>
        : releases.length === 0 && <p className={styles.muted}>No Helm releases in this cluster.</p>}
      {(releases ?? []).map((r) => (
        <div key={idOf(r)} className={styles.row} data-testid={`release-${idOf(r)}`}>
          <strong>{r.name}</strong>
          <span>
            {r.chart} {r.version}
          </span>
          <span className={r.state === "failed" ? styles.bad : undefined}>{r.state}</span>
          <span className={styles.muted}>
            {r.namespace} · revision {r.revision} · {r.updated.slice(0, 16)}
          </span>
          <button type="button" disabled={busy} aria-label={`Upgrade ${r.name}…`} onClick={() => show({ kind: "upgrade", release: r })}>
            Upgrade…
          </button>
          <button type="button" disabled={busy || r.revision < 2} aria-label={`Roll back ${r.name}…`} title={r.revision < 2 ? "There is no earlier revision" : undefined} onClick={() => void askRollback(r)}>
            Roll back…
          </button>
          <button type="button" disabled={busy} aria-label={`Uninstall ${r.name}…`} onClick={() => show({ kind: "uninstall", release: r })}>
            Uninstall…
          </button>
        </div>
      ))}

      {open?.kind === "install" && (
        <ChartForm title="Install a chart" button="Install" busy={busy} onCancel={close} onGo={(given) => void run("install", given, `${given.name} was installed.`)} />
      )}
      {open?.kind === "upgrade" && (
        <ChartForm
          key={idOf(open.release)}
          title={`Upgrade ${open.release.name}`}
          button="Upgrade"
          release={open.release}
          busy={busy}
          onCancel={close}
          onGo={(given) => void run("upgrade", given, `${given.name} was upgraded.`)}
        />
      )}
      {open?.kind === "rollback" && (
        <div role="dialog" aria-label={`Roll back ${open.release.name}`} className={styles.dialog}>
          {open.revisions.length === 0 && <p className={styles.muted}>Helm keeps no earlier revision of {open.release.name}.</p>}
          {open.revisions.map((v) => (
            <div key={v.revision} className={styles.row}>
              <button
                type="button"
                disabled={busy}
                onClick={() => void run("rollback", { name: open.release.name, namespace: open.release.namespace, revision: v.revision }, `${open.release.name} is back on revision ${v.revision}.`)}
              >
                Roll back {open.release.name} to revision {v.revision}
              </button>
              <span className={styles.muted}>
                {v.version} · {v.state} · {v.updated.slice(0, 16)}
                {v.note ? ` · ${v.note}` : ""}
              </span>
            </div>
          ))}
          <div className={styles.row}>
            <button type="button" onClick={close}>
              Cancel
            </button>
          </div>
        </div>
      )}
      {open?.kind === "uninstall" && (
        <div role="dialog" aria-label={`Uninstall ${open.release.name}`} className={styles.dialog}>
          <p>
            Uninstall {open.release.name}? Everything the chart made in the cluster goes, data in its own claims included, and so does its history. It
            can't be brought back with Roll back.
          </p>
          <div className={styles.row}>
            {/* Cancel first and focused: the destructive button is never the default. */}
            <button type="button" autoFocus onClick={close}>
              Cancel
            </button>
            <button
              type="button"
              className={styles.bad}
              disabled={busy}
              onClick={() => void run("uninstall", { name: open.release.name, namespace: open.release.namespace }, `${open.release.name} was uninstalled.`)}
            >
              Uninstall
            </button>
          </div>
        </div>
      )}
    </section>
  );
}

function ChartForm({ title, button, release, busy, onGo, onCancel }: {
  title: string;
  button: string;
  /** An upgrade: its name and namespace stay. */
  release?: HelmRelease;
  busy: boolean;
  onGo(given: HelmGiven): void;
  onCancel(): void;
}) {
  const [name, setName] = useState(release?.name ?? "");
  const [namespace, setNamespace] = useState(release?.namespace ?? "default");
  const [chart, setChart] = useState("");
  const [values, setValues] = useState("");
  return (
    <form
      role="dialog"
      aria-label={title}
      className={styles.dialog}
      onSubmit={(e) => {
        e.preventDefault();
        const file = values.trim();
        onGo({ name: name.trim(), namespace: namespace.trim() || "default", chart: chart.trim(), ...(file ? { values: file } : {}) });
      }}
    >
      {!release && (
        <div className={styles.row}>
          <label>
            Name <input value={name} onChange={(e) => setName(e.target.value)} placeholder="web" spellCheck={false} />
          </label>
          <label>
            Namespace <input value={namespace} onChange={(e) => setNamespace(e.target.value)} spellCheck={false} />
          </label>
        </div>
      )}
      <div className={styles.row}>
        <label>
          Chart <input value={chart} onChange={(e) => setChart(e.target.value)} placeholder="charts/web or oci://…" spellCheck={false} />
        </label>
        <label>
          Values file (optional) <input value={values} onChange={(e) => setValues(e.target.value)} placeholder="values.yaml" spellCheck={false} />
        </label>
      </div>
      <p className={styles.muted}>
        A folder in this sandbox or an oci:// address.
        {release ? " Without a values file the release keeps the values it has." : ""}
      </p>
      <div className={styles.row}>
        <button type="submit" disabled={busy || !name.trim() || !chart.trim()}>
          {button}
        </button>
        <button type="button" onClick={onCancel}>
          Cancel
        </button>
      </div>
    </form>
  );
}

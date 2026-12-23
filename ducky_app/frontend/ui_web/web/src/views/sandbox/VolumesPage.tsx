// Sandbox volumes (S8.40): saved data stays findable after its chat is gone, apart from
// bind-mounted files and disposable cache. Backup, restore-as-copy with explicit cutover,
// and a deletion that refuses while the volume is mounted, offline, unverified or referenced.
import { useCallback, useEffect, useRef, useState } from "react";
import type { SandboxJob, SandboxReply } from "../../types/panel";
import styles from "./VolumesPage.module.css";

export interface VolumeMount {
  row_id: string;
  name: string;
  /** True while that row has the volume open for writing. */
  writing: boolean;
}

export interface VolumeBackupInfo {
  id: string;
  created: number;
  size_mb: number;
  /** true = restore-tested; false = check failed; null = never checked. */
  verified: boolean | null;
}

/** Another stack's service or a lone container of the same chat that mounts the volume too. */
export interface VolumeAttach {
  /** `<stack>/<service>` or `container:<name>`. */
  target: string;
  mode: "ro" | "rw";
  /** Where it appears inside the target. */
  path: string;
}

export interface VolumeInfo {
  id: string;
  name: string;
  /** Engine identity (volume id + creation time). Changes when a different volume takes the name. */
  identity: string;
  /** `known: false`: found in the Linux VM with no record of its chat or project. */
  owner: { person?: string; project?: string; conv_id?: string; chat_exists: boolean; known?: boolean };
  mounts: VolumeMount[];
  /** Kept after its chat or project was removed. */
  retained: boolean;
  /** null = not measured yet. */
  size_mb: number | null;
  latest_backup?: VolumeBackupInfo | null;
  /** Stacks or files that still name this volume. */
  references?: string[];
  /** Attached elsewhere in its chat (`sandbox_volume_attach`). */
  attached_to?: VolumeAttach[];
}

export type BindLifecycle = "deleted_with_chat" | "kept_with_project" | "yours";

/** A host folder mounted into a row: the files live on the PC, not in a volume. */
export interface BindFiles {
  id: string;
  /** Redacted host label from the backend, never a raw path. */
  host_label: string;
  guest_path: string;
  row_name: string;
  lifecycle: BindLifecycle;
}

export interface VolumesInventory {
  /** False = engine not answering; the lists are the last saved inventory. */
  online: boolean;
  /** Unix seconds the inventory was last confirmed live. */
  at: number;
  volumes: VolumeInfo[];
  binds: BindFiles[];
}

export interface VolumeJob extends SandboxJob {
  /** Set when a restore finished its integrity check. */
  integrity?: "pass" | "fail";
  /** The restored copy's volume id (restore-as-copy only). */
  copy_id?: string;
}

/** What the page needs from Ducky-Backend. Ducky-Backend's sandbox_* methods serve it once
 * they carry these fields; tests pass fakes. */
export interface VolumesApi {
  inventory(): Promise<SandboxReply<VolumesInventory>>;
  backup(volume_id: string): Promise<SandboxReply<{ job: VolumeJob }>>;
  /** Restores into a new volume; the original is never touched. */
  restore_copy(backup_id: string, target_project: string, generation: number): Promise<SandboxReply<{ job: VolumeJob }>>;
  job(job_id: string): Promise<SandboxReply<{ job: VolumeJob }>>;
  cancel(job_id: string): Promise<SandboxReply<object>>;
  /** Points the owner at the copy. The original stays until deleted on its own. */
  cutover(volume_id: string, copy_id: string, generation: number): Promise<SandboxReply<object>>;
  /** Refused by the backend when `identity` no longer matches. */
  remove(volume_id: string, identity: string, generation: number): Promise<SandboxReply<object>>;
  /** Mounts the volume into another target of its own chat; absent = no Attach on this Ducky. */
  attach?(volume_id: string, target: string, mode: "ro" | "rw", chat_id: string, path: string): Promise<SandboxReply<object>>;
  /** Takes it off that target again; the data stays. */
  detach?(volume_id: string, target: string, chat_id: string): Promise<SandboxReply<object>>;
}

const LIFECYCLE: Record<BindLifecycle, string> = {
  deleted_with_chat: "Deleted with its chat",
  kept_with_project: "Kept with the project",
  yours: "Your files: Ducky never deletes them",
};

const DONE = new Set(["done", "failed", "cancelled"]);

const when = (t: number) => (t > 0 ? new Date(t * 1000).toLocaleString() : "an unknown time");
const mb = (n: number) => (n >= 1024 ? `${(n / 1024).toFixed(1)} GB` : `${Math.round(n)} MB`);

function age(t: number, now: number): string {
  const s = Math.max(0, now - t);
  if (s < 3600) return `${Math.round(s / 60)} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  const d = Math.round(s / 86400);
  return `${d} day${d === 1 ? "" : "s"} ago`;
}

function verification(b: VolumeBackupInfo | null | undefined): string {
  if (!b) return "No backup";
  if (b.verified === true) return "Verified";
  if (b.verified === false) return "Check failed";
  return "Not verified";
}

/** Why this volume can't be deleted now; empty = it can. */
export function deleteBlockers(v: VolumeInfo, online: boolean): string[] {
  const out: string[] = [];
  if (v.mounts.length) out.push(`mounted by ${v.mounts.map((m) => m.name).join(", ")}`);
  if (!online) out.push("engine offline");
  if (v.latest_backup?.verified !== true) out.push("no verified backup");
  if (v.references?.length) out.push(`referenced by ${v.references.join(", ")}`);
  if (v.attached_to?.length) out.push(`attached to ${v.attached_to.map((a) => a.target).join(", ")}: detach it first`);
  return out;
}

const writers = (v: VolumeInfo) => v.mounts.filter((m) => m.writing).map((m) => m.name);

interface Props {
  api: VolumesApi;
  /** How often a running job is polled, ms. */
  pollMs?: number;
  /** Unix seconds now (tests pin it). */
  now?: () => number;
  /** Each fresh inventory, for the storage page's migration list. */
  onInventory?: (inv: VolumesInventory) => void;
}

export function VolumesPage({ api, pollMs = 1000, now = () => Date.now() / 1000, onInventory }: Props) {
  const [inv, setInv] = useState<VolumesInventory | null>(null);
  const [generation, setGeneration] = useState(0);
  const [error, setError] = useState("");

  const load = useCallback(async () => {
    const r = await api.inventory();
    if (!r.ok) {
      setError(r.fix ? `${r.error} ${r.fix}` : r.error);
      return;
    }
    const { ok: _ok, generation: g, ...rest } = r;
    setError("");
    setInv(rest);
    setGeneration(g);
    onInventory?.(rest);
  }, [api, onInventory]);

  useEffect(() => {
    void load();
  }, [load]);

  if (!inv) return <div className={styles.page}>{error ? <p role="alert">{error}</p> : <p>Loading volumes…</p>}</div>;

  const t = now();
  const retained = inv.volumes.filter((v) => v.retained);
  const live = inv.volumes.filter((v) => !v.retained);

  return (
    <div className={styles.page}>
      {error && <p role="alert">{error}</p>}
      {!inv.online && (
        <p role="status" className={styles.offline}>
          Engine offline: showing the saved inventory from {when(inv.at)}. Backup and delete wait until it is back.
        </p>
      )}
      <div className={styles.toolbar}>
        <button type="button" onClick={() => void load()}>
          Refresh
        </button>
      </div>

      <section aria-label="Data volumes">
        <h3>Data volumes</h3>
        {live.length === 0 && <p className={styles.muted}>No volumes in use.</p>}
        {live.map((v) => (
          <VolumeCard key={v.id} v={v} online={inv.online} generation={generation} api={api} pollMs={pollMs} now={t} reload={load} />
        ))}
      </section>

      <section aria-label="Kept data">
        <h3>Kept data</h3>
        <p className={styles.muted}>Volumes whose chat or project is gone. Nothing here is deleted on its own.</p>
        {retained.length === 0 && <p className={styles.muted}>Nothing kept.</p>}
        {retained.map((v) => (
          <VolumeCard key={v.id} v={v} online={inv.online} generation={generation} api={api} pollMs={pollMs} now={t} reload={load} />
        ))}
      </section>

      <section aria-label="Bind-mounted files">
        <h3>Bind-mounted files</h3>
        <p className={styles.muted}>Folders on this PC mounted into a sandbox. They are not volumes and are not backed up here.</p>
        {inv.binds.length === 0 && <p className={styles.muted}>No bind mounts.</p>}
        <ul className={styles.binds}>
          {inv.binds.map((b) => (
            <li key={b.id}>
              <span className={styles.name}>{b.host_label}</span> → <code>{b.guest_path}</code> in {b.row_name}
              <span className={styles.badge}>{LIFECYCLE[b.lifecycle]}</span>
            </li>
          ))}
        </ul>
      </section>
    </div>
  );
}

interface CardProps {
  v: VolumeInfo;
  online: boolean;
  generation: number;
  api: VolumesApi;
  pollMs: number;
  now: number;
  reload: () => Promise<void>;
}

function VolumeCard({ v, online, generation, api, pollMs, now, reload }: CardProps) {
  const [job, setJob] = useState<VolumeJob | null>(null);
  const [kind, setKind] = useState<"backup" | "restore" | null>(null);
  const [msg, setMsg] = useState("");
  const [target, setTarget] = useState(v.owner.project ?? "");
  const [typed, setTyped] = useState("");
  const [attachTarget, setAttachTarget] = useState("");
  const [attachMode, setAttachMode] = useState<"ro" | "rw">("ro");
  const [attachPath, setAttachPath] = useState("");
  const [busy, setBusy] = useState(false);
  const [confirmedFor, setConfirmedFor] = useState(v.identity);
  const alive = useRef(true);
  useEffect(() => () => void (alive.current = false), []);

  // A different volume under the same id/name: drop any confirmation typed for the old one.
  if (confirmedFor !== v.identity) {
    setConfirmedFor(v.identity);
    setTyped("");
    setMsg("This volume changed since you looked. Check it again before deleting.");
  }

  const running = job !== null && !DONE.has(job.state);
  const w = writers(v);
  const blockers = deleteBlockers(v, online);

  const failed = (e: unknown) => String((e as Error)?.message ?? e);

  async function follow(first: VolumeJob) {
    let j = first;
    setJob(j);
    while (!DONE.has(j.state)) {
      await new Promise((r) => setTimeout(r, pollMs));
      if (!alive.current) return;
      let r: Awaited<ReturnType<typeof api.job>>;
      try {
        r = await api.job(j.id);
      } catch (e) {
        r = { ok: false, error: `Could not check the job: ${failed(e)}` } as Awaited<ReturnType<typeof api.job>>;
      }
      if (!alive.current) return;
      if (!r.ok) {
        // The job is unknown now: let go of it so Back up, Restore and Delete work again.
        setMsg(r.error);
        setJob(null);
        setKind(null);
        return;
      }
      j = r.job;
      setJob(j);
    }
    void reload();
  }

  async function start(which: "backup" | "restore") {
    setMsg("");
    setKind(which);
    let r: Awaited<ReturnType<typeof api.backup>>;
    try {
      r = which === "backup" ? await api.backup(v.id) : await api.restore_copy(v.latest_backup!.id, target.trim(), generation);
    } catch (e) {
      setMsg(failed(e));
      setKind(null);
      return;
    }
    if (!r.ok) {
      setMsg(r.error);
      setKind(null);
      return;
    }
    await follow(r.job);
  }

  async function cancel() {
    if (!job) return;
    const r = await api.cancel(job.id);
    if (!r.ok) setMsg(r.error);
  }

  async function cutover() {
    if (!job?.copy_id) return;
    const r = await api.cutover(v.id, job.copy_id, generation).catch((e: unknown) => ({ ok: false as const, error: failed(e) }));
    if (!r.ok) return setMsg(r.error);
    setMsg(`Now using the restored copy. ${v.name} is kept until you delete it.`);
    setJob(null);
    void reload();
  }

  async function attach() {
    if (!api.attach) return;
    setBusy(true);
    setMsg("");
    const r = await api
      .attach(v.id, attachTarget.trim(), attachMode, v.owner.conv_id ?? "", attachPath.trim())
      .catch((e: unknown) => ({ ok: false as const, error: failed(e) }));
    setBusy(false);
    if (!r.ok) return setMsg(r.error);
    setAttachTarget("");
    setAttachPath("");
    setMsg(`Attached to ${attachTarget.trim()} (${attachMode === "rw" ? "read-write" : "read-only"}).`);
    void reload();
  }

  async function detach(target: string) {
    if (!api.detach) return;
    setBusy(true);
    setMsg("");
    const r = await api.detach(v.id, target, v.owner.conv_id ?? "").catch((e: unknown) => ({ ok: false as const, error: failed(e) }));
    setBusy(false);
    if (!r.ok) return setMsg(r.error);
    setMsg(`Detached from ${target}. ${v.name} and its data stay.`);
    void reload();
  }

  async function remove() {
    const r = await api.remove(v.id, v.identity, generation).catch((e: unknown) => ({ ok: false as const, error: failed(e) }));
    setTyped("");
    if (!r.ok) return setMsg(r.error);
    void reload();
  }

  const b = v.latest_backup;
  const owner = [v.owner.person, v.owner.project].filter(Boolean).join(" · ") || "No owner";
  const unknown = v.owner.known === false;
  const unknownTip = `Found in the Linux VM without a record. You can export or delete it.${v.owner.conv_id ? ` Chat: ${v.owner.conv_id}` : ""}`;

  return (
    <article className={styles.card} aria-label={`Volume ${v.name}`} id={`volume-${v.id}`}>
      <header className={styles.head}>
        <span className={styles.name}>{v.name}</span>
        <span className={styles.muted}>{v.size_mb == null ? "Size not measured yet" : mb(v.size_mb)}</span>
        {v.retained && <span className={styles.badge}>Kept</span>}
      </header>
      <dl className={styles.facts}>
        <dt>Owner</dt>
        <dd>
          {unknown ? (
            <span className={styles.muted} title={unknownTip}>
              Owner unknown
            </span>
          ) : (
            owner
          )}
          {!unknown && v.owner.conv_id && !v.owner.chat_exists && <span className={styles.warn}> (chat removed: data kept)</span>}
        </dd>
        <dt>Mounts</dt>
        <dd>
          {v.mounts.length === 0
            ? "Not mounted"
            : v.mounts.map((m) => `${m.name}${m.writing ? " (writing)" : ""}`).join(", ")}
        </dd>
        <dt>Attached to</dt>
        <dd>
          {!v.attached_to?.length ? (
            "Nowhere else"
          ) : (
            <ul className={styles.binds}>
              {v.attached_to.map((a) => (
                <li key={a.target}>
                  {a.target} at <code>{a.path}</code> ({a.mode === "rw" ? "read-write" : "read-only"}){" "}
                  {api.detach && (
                    <button type="button" disabled={busy || !online} onClick={() => void detach(a.target)} aria-label={`Detach from ${a.target}`}>
                      Detach
                    </button>
                  )}
                </li>
              ))}
            </ul>
          )}
        </dd>
        <dt>Identity</dt>
        <dd>
          <code>{v.identity}</code>
        </dd>
        <dt>Latest backup</dt>
        <dd>
          {b ? `${age(b.created, now)} · ${mb(b.size_mb)} · ${verification(b)}` : "No backup"}
        </dd>
      </dl>

      <div className={styles.actions}>
        <button
          type="button"
          disabled={running || !online || w.length > 0}
          title={w.length ? `Stop ${w.join(", ")} first: they are writing` : undefined}
          onClick={() => void start("backup")}
        >
          Back up
        </button>
        <label>
          Restore into project{" "}
          <input aria-label="Restore into project" value={target} onChange={(e) => setTarget(e.target.value)} />
        </label>
        <button
          type="button"
          disabled={running || !online || b?.verified !== true || !target.trim()}
          onClick={() => void start("restore")}
        >
          Restore as copy
        </button>
        {running && (
          <button type="button" onClick={() => void cancel()}>
            Cancel
          </button>
        )}
      </div>
      {w.length > 0 && <p className={styles.warn}>Writing now: {w.join(", ")}. Stop them before backing up or switching.</p>}

      {api.attach && !v.retained && (
        <div className={styles.actions} aria-label={`Attach ${v.name}`}>
          <label>
            Attach to{" "}
            <input
              aria-label="Attach to"
              placeholder="stack/service or container"
              value={attachTarget}
              onChange={(e) => setAttachTarget(e.target.value)}
            />
          </label>
          <label>
            Mode{" "}
            <select aria-label="Attach mode" value={attachMode} onChange={(e) => setAttachMode(e.target.value as "ro" | "rw")}>
              <option value="ro">Read-only</option>
              <option value="rw">Read-write</option>
            </select>
          </label>
          <label>
            Path{" "}
            <input
              aria-label="Attach path"
              placeholder={`/mnt/${v.owner.project ?? "project"}/${v.name}`}
              value={attachPath}
              onChange={(e) => setAttachPath(e.target.value)}
            />
          </label>
          <button type="button" disabled={busy || !online || !attachTarget.trim()} onClick={() => void attach()}>
            Attach
          </button>
        </div>
      )}

      {job && (
        <div role="status" className={styles.job}>
          {!DONE.has(job.state) && (
            <>
              {kind === "backup" ? "Backing up" : "Restoring"}… <progress max={1} value={job.progress ?? 0} />
            </>
          )}
          {job.state === "cancelled" && <span>Cancelled. {v.name} is untouched.</span>}
          {job.state === "failed" && (
            <span className={styles.warn}>
              {kind === "backup" ? "Backup" : "Restore"} failed{job.error ? `: ${job.error}` : ""}. {v.name} is untouched.
            </span>
          )}
          {job.state === "done" && kind === "backup" && <span>Backup done{job.integrity === "pass" ? " and verified" : ""}.</span>}
          {job.state === "done" && kind === "restore" && job.integrity !== "pass" && (
            <span className={styles.warn}>Restored copy failed its integrity check. {v.name} is untouched.</span>
          )}
          {job.state === "done" && kind === "restore" && job.integrity === "pass" && (
            <span>
              Copy restored and verified.{" "}
              <button type="button" disabled={w.length > 0 || !online} onClick={() => void cutover()}>
                Switch to the copy
              </button>
            </span>
          )}
        </div>
      )}
      {msg && <p role="alert">{msg}</p>}

      <details className={styles.danger}>
        <summary>Delete this volume</summary>
        {blockers.length > 0 ? (
          <p>Can't delete: {blockers.join("; ")}.</p>
        ) : (
          <p>
            Deletes <code>{v.identity}</code> only. Latest backup: {b ? `${when(b.created)} (verified)` : "none"}.
          </p>
        )}
        <label>
          Type {v.name} to confirm{" "}
          <input
            aria-label={`Type ${v.name} to confirm`}
            value={typed}
            disabled={blockers.length > 0}
            onChange={(e) => setTyped(e.target.value)}
          />
        </label>
        <button type="button" disabled={blockers.length > 0 || typed !== v.name || running} onClick={() => void remove()}>
          Delete volume
        </button>
      </details>
    </article>
  );
}

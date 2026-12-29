// Sandbox volumes (S8.40): saved data stays findable after its chat is gone, apart from
// bind-mounted files and disposable cache. Backup, restore in place with an undo,
// restore-as-copy with explicit cutover, and a deletion that refuses while the volume is
// mounted, offline, unverified or referenced.
import { useCallback, useEffect, useRef, useState } from "react";
import type { SandboxBackup, SandboxJob, SandboxPage, SandboxReply } from "../../types/panel";
import BackupSchedule, { type BackupScheduleApi, type VolumeSchedule } from "./BackupSchedule";
import { plainName } from "./plainName";
import VolumeFiles, { doneText, type VolumeFilesApi, type VolumeToolJob } from "./VolumeFiles";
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
  /** Unix seconds of its last use; absent = not known. */
  last_used?: number;
}

/** One of a volume's backups, checked when listed. */
export interface VolumeBackupRow extends SandboxBackup {
  verified?: boolean;
  /** Made by the volume's schedule. */
  scheduled?: boolean;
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
  /** The backup of the data a restore in place replaced: restoring it is the undo. */
  kept_id?: string;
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
  // Each is absent on a Ducky without it: its button is not shown.
  /** Puts a backup back into its own volume; the present data is kept as a backup (`kept_id`). */
  restore?(backup_id: string, generation: number): Promise<SandboxReply<{ job: VolumeJob }>>;
  /** Every backup of a volume, newest first, each one checked. */
  backups?(volume_id: string, cursor: string): Promise<SandboxReply<SandboxPage<VolumeBackupRow>>>;
  /** Backups by the clock, per volume. */
  schedule?: BackupScheduleApi;
  /** An empty volume for the chat the tab was opened from. */
  create?(name: string, project: string, note: string): Promise<SandboxReply<object>>;
  /** A volume's own page and its tools (Clone, Empty, Export, Import), which the menu shares. */
  files?: VolumeFilesApi;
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
  if (v.mounts.length) out.push(`mounted by ${v.mounts.map((m) => mountName(v, m.name)).join(", ")}`);
  if (!online) out.push("engine offline");
  if (v.latest_backup?.verified !== true) out.push("no verified backup");
  if (v.references?.length) out.push(`referenced by ${v.references.join(", ")}`);
  if (v.attached_to?.length) out.push(`attached to ${v.attached_to.map((a) => a.target).join(", ")}: detach it first`);
  return out;
}

/** Anything holds it: a container, a stack that names it, or an attach. */
export const inUse = (v: VolumeInfo) => v.mounts.length > 0 || !!v.references?.length || !!v.attached_to?.length;

/** A container that mounts the volume, by its plain name (`ducky-1a2b3c4d-shop-db` is `db`). */
export function mountName(v: VolumeInfo, name: string): string {
  const bare = plainName(name, v.owner.conv_id);
  const own = `${plainName(v.owner.project ?? "", v.owner.conv_id)}-`;
  return bare !== name && own !== "-" && bare.startsWith(own) && bare.length > own.length ? bare.slice(own.length) : bare;
}

/** What a restore in place stops, in plain names. */
export function stopsFor(v: VolumeInfo): string[] {
  return [...new Set([...v.mounts.map((m) => mountName(v, m.name)), ...(v.attached_to ?? []).map((a) => a.target)])];
}

export type VolumeSort = "name" | "size" | "age";

/** Name A to Z, biggest first, or longest unused first; what is not known comes last. */
export function sortVolumes(list: readonly VolumeInfo[], by: VolumeSort): VolumeInfo[] {
  const name = (a: VolumeInfo, b: VolumeInfo) => a.name.localeCompare(b.name);
  return [...list].sort((a, b) => {
    if (by === "size") return (b.size_mb ?? -1) - (a.size_mb ?? -1) || name(a, b);
    if (by === "age") return (a.last_used || Infinity) === (b.last_used || Infinity) ? name(a, b) : (a.last_used || Infinity) - (b.last_used || Infinity);
    return name(a, b);
  });
}

const failed = (e: unknown) => String((e as Error)?.message ?? e);
/** A call that threw reads like a refusal. */
const thrown = (e: unknown) => ({ ok: false as const, error: failed(e) });
const isStale = (r: object) => (r as { code?: string }).code === "stale_generation";

const writers = (v: VolumeInfo) => v.mounts.filter((m) => m.writing).map((m) => mountName(v, m.name));

interface Props {
  api: VolumesApi;
  /** How often a running job is polled, ms. */
  pollMs?: number;
  /** Unix seconds now (tests pin it). */
  now?: () => number;
  /** Each fresh inventory, for the storage page's migration list. */
  onInventory?: (inv: VolumesInventory) => void;
  /** An error the page around it shows already: not said again here. */
  said?: string;
}

/** Cards drawn in a list before "Show more": a card holds some 40 elements. */
export const VOLUMES_DRAWN = 50;

export function VolumesPage({ api, pollMs = 1000, now = () => Date.now() / 1000, onInventory, said: outside = "" }: Props) {
  const [drawn, setDrawn] = useState(VOLUMES_DRAWN);
  const [inv, setInv] = useState<VolumesInventory | null>(null);
  const [generation, setGeneration] = useState(0);
  const [error, setError] = useState("");
  const [sort, setSort] = useState<VolumeSort>("name");
  const [filter, setFilter] = useState<"all" | "used" | "unused">("all");
  const [ticked, setTicked] = useState<ReadonlySet<string>>(new Set());
  const [asking, setAsking] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [said, setSaid] = useState("");
  const [schedules, setSchedules] = useState<ReadonlyMap<string, VolumeSchedule>>(new Map());

  const load = useCallback(async () => {
    void api.schedule
      ?.all()
      .then((r) => {
        if (r?.ok) setSchedules(new Map(r.schedules.map((s) => [s.volume_id, s])));
      })
      .catch(() => {}); // the list's own error says it already
    const r = await api.inventory().catch((e: unknown) => ({ ...thrown(e), fix: undefined }));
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

  const retry = (
    <button type="button" onClick={() => void load()}>
      Retry
    </button>
  );
  if (!inv) {
    return (
      <div className={styles.page}>
        {!error ? <p role="status">Loading volumes…</p> : error === outside ? <p>The volumes could not be read. {retry}</p> : <p role="alert">{error} {retry}</p>}
      </div>
    );
  }

  const t = now();
  const shown = sortVolumes(inv.volumes.filter((v) => filter === "all" || inUse(v) === (filter === "used")), sort);
  const retained = shown.filter((v) => v.retained);
  const live = shown.filter((v) => !v.retained);
  const [liveDrawn, retainedDrawn] = [live.slice(0, drawn), retained.slice(0, drawn)];
  const more = (all: readonly VolumeInfo[]) =>
    all.length > drawn ? (
      <button type="button" onClick={() => setDrawn(drawn + VOLUMES_DRAWN)}>
        Show {Math.min(VOLUMES_DRAWN, all.length - drawn)} more of {all.length - drawn}
      </button>
    ) : null;
  // Only what is still there, unused and on screen: never a volume the person can't see.
  const chosen = [...liveDrawn, ...retainedDrawn].filter((v) => ticked.has(v.id) && !inUse(v));
  const frees = chosen.reduce((sum, v) => sum + (v.size_mb ?? 0), 0);
  const unmeasured = chosen.some((v) => v.size_mb == null);
  const unsaved = chosen.filter((v) => v.latest_backup?.verified !== true);
  const count = `${chosen.length} volume${chosen.length === 1 ? "" : "s"}`;

  function tick(id: string) {
    const next = new Set(ticked);
    if (!next.delete(id)) next.add(id);
    setTicked(next);
    setAsking(false); // a changed selection needs a fresh list of names
  }

  /** One by one: each delete changes the page's generation, so the list is read again between
   * two, and a volume that changed meanwhile ends it. */
  async function removeChosen() {
    setDeleting(true);
    setSaid("");
    const done: string[] = [];
    let gen = generation;
    let why = "";
    for (const [i, v] of chosen.entries()) {
      if (i > 0) {
        const fresh = await api.inventory().catch(thrown);
        const now = fresh.ok ? fresh.volumes.find((x) => x.id === v.id) : undefined;
        if (!fresh.ok) why = fresh.error;
        else if (!now || now.identity !== v.identity || inUse(now)) why = `${v.name} changed meanwhile.`;
        else gen = fresh.generation;
        if (why) break;
      }
      const r = await api.remove(v.id, v.identity, gen).catch(thrown);
      if (!r.ok) {
        why = `${v.name}: ${r.error}`;
        break;
      }
      done.push(v.name);
    }
    setSaid([done.length ? `Deleted: ${done.join(", ")}.` : "", why && `${why} The rest were kept.`].filter(Boolean).join(" "));
    setTicked(new Set());
    setAsking(false);
    setDeleting(false);
    await load();
  }

  const card = (v: VolumeInfo) => (
    <VolumeCard
      key={v.id}
      v={v}
      online={inv.online}
      generation={generation}
      api={api}
      pollMs={pollMs}
      now={t}
      reload={load}
      ticked={ticked.has(v.id) && !inUse(v)}
      onTick={deleting ? undefined : () => tick(v.id)}
      schedule={schedules.get(v.id)}
      onSchedule={(s) => setSchedules((all) => new Map(all).set(s.volume_id, s))}
    />
  );

  return (
    <div className={styles.page}>
      {error && error !== outside && <p role="alert">{error} {retry}</p>}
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

      <div className={styles.actions} role="group" aria-label="Sort and filter">
        <label>
          Sort by{" "}
          <select aria-label="Sort by" value={sort} onChange={(e) => setSort(e.target.value as VolumeSort)}>
            <option value="name">Name</option>
            <option value="size">Size, biggest first</option>
            <option value="age">Last use, oldest first</option>
          </select>
        </label>
        {([["all", "All"], ["used", "In use"], ["unused", "Unused"]] as const).map(([id, label]) => (
          <button key={id} type="button" aria-pressed={filter === id} onClick={() => setFilter(id)}>
            {label}
          </button>
        ))}
      </div>
      {api.create && <NewVolume create={api.create} online={inv.online} project={inv.volumes[0]?.owner.project ?? ""} reload={load} />}
      {chosen.length > 0 && (
        <div className={styles.card} role="group" aria-label="Ticked volumes">
          {!asking ? (
            <div className={styles.actions}>
              <span>{count} ticked</span>
              <button type="button" disabled={!inv.online} onClick={() => setAsking(true)}>
                Delete ticked
              </button>
              <button type="button" onClick={() => setTicked(new Set())}>
                Untick all
              </button>
            </div>
          ) : (
            <>
              <p>
                {count}, frees {unmeasured ? "at least " : ""}
                {mb(frees)}: {chosen.map((v) => v.name).join(", ")}. The data is gone for good.
              </p>
              {unsaved.length > 0 && <p className={styles.warn}>No checked backup: {unsaved.map((v) => v.name).join(", ")}.</p>}
              <div className={styles.actions}>
                <button type="button" disabled={deleting || !inv.online} onClick={() => void removeChosen()}>
                  {deleting ? "Deleting…" : `Delete ${count}`}
                </button>
                <button type="button" disabled={deleting} onClick={() => setAsking(false)}>
                  Not now
                </button>
              </div>
            </>
          )}
        </div>
      )}
      {said && <p role="status">{said}</p>}

      <section aria-label="Data volumes">
        <h3>Data volumes</h3>
        {live.length === 0 && <p className={styles.muted}>{filter === "all" ? "No volumes in use." : "No volume matches."}</p>}
        {liveDrawn.map(card)}
        {more(live)}
      </section>

      <section aria-label="Kept data">
        <h3>Kept data</h3>
        <p className={styles.muted}>Volumes whose chat or project is gone. Nothing here is deleted on its own.</p>
        {retained.length === 0 && <p className={styles.muted}>{filter === "all" ? "Nothing kept." : "No kept volume matches."}</p>}
        {retainedDrawn.map(card)}
        {more(retained)}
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

function NewVolume({ create, online, project: first, reload }: { create: NonNullable<VolumesApi["create"]>; online: boolean; project: string; reload: () => Promise<void> }) {
  const [open, setOpen] = useState(false);
  const [name, setName] = useState("");
  const [project, setProject] = useState(first);
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState("");

  async function make() {
    setBusy(true);
    setMsg("");
    const r = await create(name.trim(), project.trim(), note.trim()).catch(thrown);
    setBusy(false);
    if (!r.ok) return setMsg(r.error);
    setMsg(`${name.trim()} is ready, empty. Pick it when you run an image, or attach it.`);
    setName("");
    setNote("");
    setOpen(false);
    void reload();
  }

  return (
    <div>
      {!open ? (
        <button type="button" disabled={!online} onClick={() => setOpen(true)}>
          New volume
        </button>
      ) : (
        <div className={styles.card} role="dialog" aria-label="New volume">
          <div className={styles.actions}>
            <label>
              Name <input aria-label="Volume name" placeholder="shop-uploads" value={name} onChange={(e) => setName(e.target.value)} />
            </label>
            <label>
              Project <input aria-label="Volume project" placeholder="shop" value={project} onChange={(e) => setProject(e.target.value)} />
            </label>
            <label>
              Note <input aria-label="Volume note" placeholder="optional" maxLength={200} value={note} onChange={(e) => setNote(e.target.value)} />
            </label>
            <button type="button" disabled={busy || !online || !name.trim() || !project.trim()} onClick={() => void make()}>
              Create volume
            </button>
            <button type="button" onClick={() => setOpen(false)}>
              Not now
            </button>
          </div>
        </div>
      )}
      {msg && <p role="status">{msg}</p>}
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
  ticked: boolean;
  /** Absent while a delete runs. */
  onTick?: () => void;
  schedule?: VolumeSchedule;
  onSchedule: (state: VolumeSchedule) => void;
}

type JobKind = "backup" | "restore" | "inplace";
type Tool = "clone" | "empty" | "export" | "import";

function VolumeCard({ v: listed, online, generation, api, pollMs, now, reload, ticked, onTick, schedule, onSchedule }: CardProps) {
  const [backups, setBackups] = useState<VolumeBackupRow[] | null>(null);
  // The list never checks a backup, "All backups" does: what it found counts for this card.
  const checked = backups?.find((x) => x.id === listed.latest_backup?.id)?.verified;
  const v = listed.latest_backup && checked !== undefined ? { ...listed, latest_backup: { ...listed.latest_backup, verified: checked } } : listed;
  const [asked, setAsked] = useState<{ id: string; created: number } | null>(null);
  const [undoId, setUndoId] = useState("");
  const [restoredTo, setRestoredTo] = useState("");
  const [menu, setMenu] = useState(false);
  const [tool, setTool] = useState<Tool | null>(null);
  const [cloneName, setCloneName] = useState("");
  const [working, setWorking] = useState("");
  const [filesOpen, setFilesOpen] = useState(false);
  const [job, setJob] = useState<VolumeJob | null>(null);
  const [kind, setKind] = useState<JobKind | null>(null);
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
    setAsked(null);
    setTool(null);
    setBackups(null);
    setUndoId("");
    setMsg("This volume changed since you looked. Check it again before deleting.");
  }

  const running = job !== null && !DONE.has(job.state);
  const w = writers(v);
  const blockers = deleteBlockers(v, online);

  /** A refusal's words; a stale page is read again first. */
  async function refused(r: { error: string }) {
    if (isStale(r)) {
      await reload();
      if (alive.current) setMsg(`${r.error} The list is up to date now: look again, then retry.`);
    } else setMsg(r.error);
  }

  /** The job's last word; null when it was lost. */
  async function follow(first: VolumeJob): Promise<VolumeJob | null> {
    let j = first;
    setJob(j);
    while (!DONE.has(j.state)) {
      await new Promise((r) => setTimeout(r, pollMs));
      if (!alive.current) return null;
      let r: Awaited<ReturnType<typeof api.job>>;
      try {
        r = await api.job(j.id);
      } catch (e) {
        r = { ok: false, error: `Could not check the job: ${failed(e)}` } as Awaited<ReturnType<typeof api.job>>;
      }
      if (!alive.current) return null;
      if (!r.ok) {
        // The job is unknown now: let go of it so Back up, Restore and Delete work again.
        setMsg(r.error);
        setJob(null);
        setKind(null);
        return null;
      }
      j = r.job;
      setJob(j);
    }
    setBackups(null); // a backup may have been made: listed again when asked
    await reload(); // the next click (Undo) needs the generation after this job
    return j;
  }

  /** Into the volume itself, after the confirm; `Undo` is the same with the kept backup. */
  async function restoreInPlace(id: string, to: string) {
    if (!api.restore) return;
    setAsked(null);
    setMsg("");
    setUndoId("");
    setJob(null);
    setKind("inplace");
    setBusy(true);
    const r = await api.restore(id, generation).catch(thrown);
    if (!r.ok) {
      setKind(null);
      await refused(r);
    } else {
      const done = await follow(r.job);
      if (done?.state === "done") {
        setRestoredTo(to);
        setUndoId(done.kept_id ?? "");
      }
    }
    setBusy(false);
  }

  async function showBackups() {
    if (!api.backups) return;
    if (backups) return setBackups(null);
    setBusy(true);
    setMsg("");
    const all: VolumeBackupRow[] = [];
    let cursor: string | null = "";
    while (cursor !== null) {
      const r: Awaited<ReturnType<NonNullable<VolumesApi["backups"]>>> | { ok: false; error: string } = await api.backups(v.id, cursor).catch(thrown);
      if (!r.ok) {
        setBusy(false);
        return setMsg(r.error);
      }
      all.push(...r.items);
      cursor = r.next_cursor;
    }
    setBusy(false);
    setBackups(all);
  }

  /** One of the menu's tools: started, followed to its end, and what it did said in its own words. */
  async function runTool(files: VolumeFilesApi, which: Tool) {
    const call = {
      clone: () => files.clone(v.id, cloneName.trim()),
      empty: () => files.empty(v.id, v.identity, true),
      export: () => files.exportFile(v.id),
      import: () => files.importFile(v.id, v.name),
    }[which];
    setTool(null);
    setMenu(false);
    setMsg("");
    setBusy(true);
    setWorking({ clone: "Cloning", empty: "Emptying", export: "Exporting", import: "Importing" }[which]);
    let r: Awaited<ReturnType<VolumeFilesApi["job"]>> | { ok: false; error: string } = await call().catch(thrown);
    let done: VolumeToolJob | null = null;
    while (r.ok) {
      done = r.job;
      if (DONE.has(done.state)) break;
      await new Promise((next) => setTimeout(next, pollMs));
      if (!alive.current) return;
      r = await files.job(done.id).catch(thrown);
    }
    if (!alive.current) return;
    setBusy(false);
    setWorking("");
    if (!r.ok) return refused(r);
    setMsg(done?.state === "done" ? doneText(which, done.result) : done?.error || "It did not finish.");
    setBackups(null);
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
      setKind(null);
      await refused(r);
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
    const r = await api.cutover(v.id, job.copy_id, generation).catch(thrown);
    if (!r.ok) return refused(r);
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
    const r = await api.remove(v.id, v.identity, generation).catch(thrown);
    setTyped("");
    if (!r.ok) return refused(r);
    void reload();
  }

  const b = v.latest_backup;
  const stops = stopsFor(v);
  const used = inUse(v);
  const locked = running || busy || !online;
  const files = api.files;
  const owner = [v.owner.person, v.owner.project && plainName(v.owner.project, v.owner.conv_id)].filter(Boolean).join(" · ") || "No owner";
  const unknown = v.owner.known === false;
  const unknownTip = `Found in the Linux VM without a record. You can export or delete it.${v.owner.conv_id ? ` Chat: ${v.owner.conv_id}` : ""}`;

  return (
    <article className={styles.card} aria-label={`Volume ${v.name}`} id={`volume-${v.id}`}>
      <header className={styles.head}>
        <input
          type="checkbox"
          aria-label={`Tick ${v.name}`}
          title={used ? "In use: it can't be deleted" : undefined}
          checked={ticked}
          disabled={used || !onTick}
          onChange={() => onTick?.()}
        />
        {files ? (
          <button type="button" className={styles.name} aria-expanded={filesOpen} title="Look at its files" onClick={() => setFilesOpen(!filesOpen)}>
            {v.name}
          </button>
        ) : (
          <span className={styles.name}>{v.name}</span>
        )}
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
            : v.mounts.map((m) => `${mountName(v, m.name)}${m.writing ? " (writing)" : ""}`).join(", ")}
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
        {api.restore && (
          <button type="button" disabled={locked || !b || b.verified === false} onClick={() => b && setAsked({ id: b.id, created: b.created })}>
            Restore
          </button>
        )}
        <label>
          Restore into project{" "}
          <input aria-label="Restore into project" value={target} onChange={(e) => setTarget(e.target.value)} />
        </label>
        <button
          type="button"
          // Not checked yet is fine: the restore checks the backup before it makes anything.
          disabled={running || !online || !b || b.verified === false || !target.trim()}
          onClick={() => void start("restore")}
        >
          Restore as copy
        </button>
        {api.backups && (
          <button type="button" disabled={busy || running} aria-expanded={backups !== null} onClick={() => void showBackups()}>
            All backups
          </button>
        )}
        {files && (
          <button type="button" aria-haspopup="menu" aria-expanded={menu} aria-label={`More for ${v.name}`} onClick={() => setMenu(!menu)}>
            More
          </button>
        )}
        {running && (
          <button type="button" onClick={() => void cancel()}>
            Cancel
          </button>
        )}
      </div>
      {w.length > 0 && <p className={styles.warn}>Writing now: {w.join(", ")}. Stop them before backing up or switching.</p>}

      {files && menu && (
        <div className={styles.actions} role="menu" aria-label={`Tools for ${v.name}`}>
          {([["clone", "Clone"], ["empty", "Empty"], ["export", "Export"], ["import", "Import"]] as const).map(([id, label]) => (
            <button key={id} type="button" role="menuitem" disabled={locked} onClick={() => setTool(id)}>
              {label}
            </button>
          ))}
        </div>
      )}
      {files && tool && (
        <div className={styles.actions} role="alertdialog" aria-label={`${{ clone: "Clone", empty: "Empty", export: "Export", import: "Import into" }[tool]} ${v.name}`}>
          {tool === "clone" && (
            <label>
              Name of the clone <input aria-label="Name of the clone" value={cloneName} onChange={(e) => setCloneName(e.target.value)} />
            </label>
          )}
          <span>
            {tool === "empty" && "Deletes everything in it, after a backup; the volume stays. "}
            {tool === "import" && "Replaces everything in it with the file you pick. "}
            {stops.length ? `Stops ${stops.join(", ")} for that time.` : "Nothing uses it now."}
          </span>
          <button type="button" disabled={locked || (tool === "clone" && !cloneName.trim())} onClick={() => void runTool(files, tool)}>
            {{ clone: "Make the clone", empty: "Empty it", export: "Export it", import: "Pick a file" }[tool]}
          </button>
          <button type="button" onClick={() => setTool(null)}>
            Not now
          </button>
        </div>
      )}
      {working && <p role="status">{working}…</p>}

      {backups && (
        <ul className={styles.binds} aria-label={`Backups of ${v.name}`}>
          {backups.length === 0 && <li className={styles.muted}>No backups yet.</li>}
          {backups.map((x) => (
            <li key={x.id}>
              {when(x.created)} · {mb(x.size_mb)} · {verification({ id: x.id, created: x.created, size_mb: x.size_mb, verified: x.verified ?? null })}{x.scheduled ? " · by schedule" : ""}{" "}
              {api.restore && (
                <button type="button" disabled={locked || x.verified === false} aria-label={`Restore ${when(x.created)}`} onClick={() => setAsked({ id: x.id, created: x.created })}>
                  Restore
                </button>
              )}
            </li>
          ))}
        </ul>
      )}

      {api.schedule && (
        <BackupSchedule api={api.schedule} volumeId={v.id} name={v.name} state={schedule} uses={stops} now={now} pollMs={pollMs} onChange={onSchedule} onEnded={() => void reload()} />
      )}

      {asked && (
        <div className={styles.actions} role="alertdialog" aria-label={`Restore ${v.name}`}>
          <span>
            Restores {v.name} to {when(asked.created)}. {stops.length ? `Stops ${stops.join(", ")} for a moment.` : "Nothing uses it now."} The data in it now is kept as a backup, so you can undo this.
          </span>
          <button type="button" disabled={locked} onClick={() => void restoreInPlace(asked.id, when(asked.created))}>
            Restore it
          </button>
          <button type="button" onClick={() => setAsked(null)}>
            Not now
          </button>
        </div>
      )}
      {kind === "inplace" && !job && <p role="status">Restoring…</p>}
      {files && filesOpen && <VolumeFiles api={files} volumeId={v.id} pollMs={pollMs} onBack={() => setFilesOpen(false)} onChanged={() => void reload()} />}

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
          {job.state === "cancelled" && <span>Cancelled.{kind === "inplace" ? "" : ` ${v.name} is untouched.`}</span>}
          {/* This writes the volume itself: the error says what became of the data. */}
          {job.state === "failed" && kind === "inplace" && (
            <span className={styles.warn}>Restore failed{job.error ? `: ${job.error}` : ""}.</span>
          )}
          {job.state === "done" && kind === "inplace" && (
            <span>
              Restored to {restoredTo || "the backup"}.{" "}
              {undoId && (
                <>
                  The data from before is kept as a backup.{" "}
                  <button type="button" disabled={locked} onClick={() => void restoreInPlace(undoId, "what it was before")}>
                    Undo
                  </button>
                </>
              )}
            </span>
          )}
          {job.state === "failed" && kind !== "inplace" && (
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

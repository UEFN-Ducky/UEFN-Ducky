// Sandbox storage (S8.40/S8.41): where the disk goes, a selective cleanup preview, and kept
// data. Cleanup never offers volumes, source files or backups: a volume is deleted only from
// its own card, and removing a project keeps its volumes under Kept data.
import { Fragment, useCallback, useEffect, useRef, useState } from "react";
import { setVisibleInterval } from "../../utils/visibleInterval";
import type { SandboxAnswer, SandboxReply } from "../../types/panel";
import { plainImage, plainUsers } from "./plainName";
import { VolumesPage, type VolumeInfo, type VolumesApi, type VolumesInventory } from "./VolumesPage";
import styles from "./StoragePage.module.css";

export interface StorageUsage {
  host_free_mb: number;
  host_total_mb: number;
  /** Disk the Linux VM has taken on the host; null where sandboxes run natively. */
  vm_allocated_mb: number | null;
  active_data_mb: number;
  /** Image layers, each shared layer counted once. */
  image_layers_mb: number;
  /** Part of image_layers_mb used by more than one image. */
  shared_layers_mb: number;
  cache_mb: number;
  backups_mb: number;
  /** The languages Ducky installed, on this PC's own disk; absent while it is still measured. */
  runtimes_mb?: number;
}

export type CleanupKind = "cache" | "build_cache" | "image" | "stopped_container" | "log";

export interface CleanupItem {
  id: string;
  kind: CleanupKind;
  label: string;
  project?: string;
  size_mb: number;
  /** What removing this alone frees: size minus layers other images still use. */
  unique_mb: number;
  /** Unix seconds last used. */
  last_used: number;
  /** Why it can't be removed now (e.g. "Shop is running"); absent = removable. */
  protected?: string;
}

export interface CleanupPreview {
  /** Pass back to apply; a stale one is refused item by item. */
  preview_id: string;
  items: CleanupItem[];
  /** Unix seconds the sizes were measured; null before the first measure. */
  measured_at: number | null;
  /** True when sizes may be out of date (engine was busy or offline). */
  stale: boolean;
}

export interface CleanupOutcome {
  id: string;
  state: "removed" | "failed" | "changed";
  freed_mb: number;
  error?: string;
}

export interface CleanupResult {
  outcomes: CleanupOutcome[];
  /** Measured change inside the sandbox store (negative = freed). */
  store_delta_mb: number;
  /** Measured change in the host's free space (positive = more free). */
  host_free_delta_mb: number;
}

/** `sandbox_vm_disk`'s answer to "read". An unknown figure is null. */
export interface VmDiskState {
  disk: {
    /** The most the disk may hold. */
    size_mb: number | null;
    used_mb: number | null;
    /** What the disk file takes on this PC. */
    file_mb: number | null;
    /** What can come back: file minus used. */
    slack_mb: number | null;
    measured_at: number | null;
    /** False: the last look, the VM is asleep or being changed. */
    live: boolean;
  };
  /** The running containers a change stops for a moment. */
  containers: string[];
  /** False on Linux: giving space back stops nothing there. */
  shrink_stops: boolean;
  setting_gb: number;
  min_gb: number | null;
  max_gb: number;
  job: { what: "resize" | "shrink"; step: string; running: boolean; error: string | null; note: string | null } | null;
}

/** The answer to "resize" and "shrink": the work goes on, "read" follows it. */
export interface VmDiskStarted {
  started: boolean;
  note?: string;
}

/** sandbox_storage_preview / sandbox_storage_apply once Ducky-Backend serves them; tests pass fakes. */
export interface StorageApi extends VolumesApi {
  /** `unknown` names each usage figure never measured (sent as 0). `measuring`: a newer
   *  measurement runs, ask again for it. */
  storage_usage(): Promise<SandboxReply<{ usage: StorageUsage; unknown?: string[]; measuring?: boolean }>>;
  storage_preview(): Promise<SandboxReply<{ preview: CleanupPreview; measuring?: boolean }>>;
  /** Removes only the named preview items; the backend re-checks each one. */
  storage_apply(preview_id: string, ids: string[]): Promise<SandboxReply<{ result: CleanupResult }>>;
  /** `sandbox_vm_disk`. */
  vm_disk?: {
    read(): Promise<SandboxAnswer<VmDiskState>>;
    resize(gb: number): Promise<SandboxAnswer<VmDiskStarted>>;
    shrink(): Promise<SandboxAnswer<VmDiskStarted>>;
  };
}

const mb = (n: number) => {
  const a = Math.abs(n);
  if (a >= 1024 * 1000) return `${(a / 1024 / 1024).toFixed(1).replace(/\.0$/, "")} TB`;
  return a >= 1024 ? `${(a / 1024).toFixed(1).replace(/\.0$/, "")} GB` : `${Math.round(a)} MB`;
};

const KIND: Record<CleanupKind, string> = {
  cache: "Cache",
  build_cache: "Build cache",
  image: "Image",
  stopped_container: "Stopped container",
  log: "Logs",
};

function age(t: number, now: number): string {
  if (!(t > 0)) return "at an unknown time";
  const d = Math.round(Math.max(0, now - t) / 86400);
  return d < 1 ? "today" : d === 1 ? "yesterday" : `${d} days ago`;
}

/** Bytes freed by removing these items: shared layers are not counted. */
export function reclaimable(items: readonly CleanupItem[]): number {
  return items.reduce((s, i) => s + (i.protected ? 0 : i.unique_mb), 0);
}

/** Recovery status of kept data, for the list shown before a migration. */
export function recoveryStatus(v: VolumeInfo): "safe" | "unverified" | "no_backup" {
  if (!v.latest_backup) return "no_backup";
  return v.latest_backup.verified === true ? "safe" : "unverified";
}

/** The parts of the disk bar, in order. */
const PARTS = [
  { key: "active_data_mb", label: "Active data", tone: "data" },
  { key: "image_layers_mb", label: "Image layers", tone: "layers" },
  { key: "cache_mb", label: "Cache", tone: "cache" },
  { key: "backups_mb", label: "Backups", tone: "backups" },
] as const satisfies readonly { key: keyof StorageUsage; label: string; tone: string }[];

/** How often a running change of the VM disk is looked at. */
const DISK_POLL_MS = 2000;
/** While the engine still measures: how often the sizes are asked for again. */
export const MEASURE_POLL_MS = 5000;

/** Less than this is not worth stopping anything for (as the backend's own limit). */
const LEAST_SLACK_MB = 1024;

/** "12 of 60 GB used", or "900 MB of 60 GB used" when the units differ. */
function usedOf(used: number, size: number): string {
  const [a, b] = [mb(used).split(" "), mb(size).split(" ")];
  return `${a[1] === b[1] ? a[0] : a.join(" ")} of ${b.join(" ")} used`;
}

/** The sentence that names what a change of the disk stops. */
function stops(containers: readonly string[]): string {
  if (containers.length === 0) return "The Linux VM stops for a few minutes. No container is running.";
  return `The Linux VM stops for a few minutes, and with it ${containers.join(", ")}. Ducky starts ${containers.length === 1 ? "it" : "them"} again.`;
}

/** The VM disk: used, slack and free in one bar, its size, and the way to give space back. */
function DiskCard({ api, state, reload, now }: { api: NonNullable<StorageApi["vm_disk"]>; state: VmDiskState; reload: () => Promise<void>; now: number }) {
  const [open, setOpen] = useState<"" | "resize" | "shrink">("");
  const [gb, setGb] = useState("");
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<{ bad: boolean; text: string } | null>(null);
  const { disk, job } = state;
  const working = busy || !!job?.running;
  const slack = disk.slack_mb ?? 0;
  const wanted = Number(gb);
  const whole = gb.trim() !== "" && Number.isInteger(wanted);
  const least = state.min_gb;
  const wrong = !whole
    ? "Type a whole number of GB."
    : least !== null && wanted < least
      ? disk.used_mb !== null && wanted * 1024 <= disk.used_mb
        ? `${mb(disk.used_mb)} are used: choose ${least} GB or more.`
        : `This disk can't get smaller than ${least} GB.`
      : wanted > state.max_gb
        ? `${state.max_gb} GB is the most.`
        : "";

  async function start(call: () => Promise<SandboxAnswer<VmDiskStarted>>) {
    setBusy(true);
    setMsg(null);
    const r = await call();
    if (r.ok) {
      setOpen("");
      if (r.note) setMsg({ bad: false, text: r.note });
    } else setMsg({ bad: true, text: r.fix ? `${r.error} ${r.fix}` : r.error });
    await reload();
    setBusy(false);
  }

  return (
    <section aria-label="Linux VM disk" className={styles.card}>
      <div className={styles.cardHead}>
        <h3>Linux VM disk</h3>
        <span className={styles.right}>
          {disk.used_mb !== null && disk.size_mb !== null ? usedOf(disk.used_mb, disk.size_mb) : "Not measured yet"}
          {disk.file_mb !== null && ` · file ${mb(disk.file_mb)}`}
        </span>
      </div>
      {disk.used_mb !== null && disk.size_mb !== null && (
        <>
          <div className={styles.bar} aria-hidden="true">
            <i className={styles.data} style={{ flexGrow: disk.used_mb }} />
            {slack > 0 && <i className={styles.backups} style={{ flexGrow: slack }} />}
            <i style={{ flexGrow: Math.max(0, disk.size_mb - disk.used_mb - slack) }} />
          </div>
          <dl className={styles.usage}>
            <div>
              <dt>
                <i className={styles.data} aria-hidden="true" />
                Used
              </dt>
              <dd>{mb(disk.used_mb)}</dd>
            </div>
            <div>
              <dt>
                <i className={styles.backups} aria-hidden="true" />
                Can come back
              </dt>
              <dd>{disk.slack_mb === null ? "—" : mb(disk.slack_mb)}</dd>
            </div>
            <div>
              <dt>Free inside</dt>
              <dd>{mb(Math.max(0, disk.size_mb - disk.used_mb))}</dd>
            </div>
          </dl>
        </>
      )}
      {!disk.live && !working && (
        <p className={styles.muted}>
          {disk.measured_at ? `The Linux VM is asleep; measured ${age(disk.measured_at, now)}.` : "Start the Linux VM once to see its disk."}
        </p>
      )}
      {!working && (
        <div className={styles.apply}>
          <button
            type="button"
            aria-expanded={open === "resize"}
            onClick={() => {
              setGb(String(state.setting_gb));
              setOpen(open === "resize" ? "" : "resize");
            }}
          >
            Change size…
          </button>
          <button
            type="button"
            disabled={slack < LEAST_SLACK_MB}
            title={slack < LEAST_SLACK_MB ? "Less than 1 GB could come back." : undefined}
            onClick={() => (state.shrink_stops ? setOpen(open === "shrink" ? "" : "shrink") : void start(() => api.shrink()))}
          >
            {slack < LEAST_SLACK_MB ? "Give space back" : `Give ${mb(slack)} back`}
          </button>
        </div>
      )}
      {!working && open === "resize" && (
        <div role="group" aria-label="Change the disk's size" className={styles.result}>
          <label>
            Size in GB{" "}
            <input
              type="number"
              min={least ?? undefined}
              max={state.max_gb}
              value={gb}
              aria-invalid={wrong !== ""}
              aria-describedby="vm-disk-size-note"
              onChange={(e) => setGb(e.target.value)}
            />
          </label>
          <p id="vm-disk-size-note" className={wrong ? styles.warn : styles.muted}>
            {wrong || stops(state.containers)}
          </p>
          <div className={styles.apply}>
            <button type="button" onClick={() => setOpen("")}>
              Cancel
            </button>
            <button type="button" disabled={wrong !== ""} onClick={() => void start(() => api.resize(wanted))}>
              Change to {whole ? wanted : "…"} GB
            </button>
          </div>
        </div>
      )}
      {!working && open === "shrink" && (
        <div role="group" aria-label="Give space back" className={styles.result}>
          <p className={styles.muted}>{stops(state.containers)} Your volumes and images stay.</p>
          <div className={styles.apply}>
            <button type="button" onClick={() => setOpen("")}>
              Cancel
            </button>
            <button type="button" onClick={() => void start(() => api.shrink())}>
              Stop and give back
            </button>
          </div>
        </div>
      )}
      {job?.running && <p role="status">{job.step}…</p>}
      {!working && !msg && job?.note && <p role="status">{job.note}</p>}
      {!working && !msg && job?.error && <p role="alert">{job.error}</p>}
      {msg && <p role={msg.bad ? "alert" : "status"}>{msg.text}</p>}
    </section>
  );
}

const STATUS_TEXT = { safe: "Verified backup", unverified: "Backup not verified", no_backup: "No backup" } as const;

interface Props {
  api: StorageApi;
  pollMs?: number;
  now?: () => number;
}

export function StoragePage({ api, pollMs, now = () => Date.now() / 1000 }: Props) {
  const [usage, setUsage] = useState<StorageUsage | null>(null);
  const [unknown, setUnknown] = useState<ReadonlySet<string>>(new Set());
  /** Which answers said that a newer measurement still runs. */
  const [running, setRunning] = useState({ usage: false, preview: false });
  const takeUsage = (u: { usage: StorageUsage; unknown?: string[]; measuring?: boolean }) => {
    setUsage(u.usage);
    setUnknown(new Set(u.unknown ?? []));
    setRunning((r) => ({ ...r, usage: !!u.measuring }));
  };
  /** A figure the backend never measured: "—", never "0 MB". */
  const fig = (key: keyof StorageUsage) => (unknown.has(key) ? "—" : mb(Number(usage?.[key] ?? 0)));
  const [preview, setPreview] = useState<CleanupPreview | null>(null);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [confirmed, setConfirmed] = useState(false);
  const [result, setResult] = useState<CleanupResult | null>(null);
  /** null until the volumes were read: "none left behind" is only said when it is known. */
  const [kept, setKept] = useState<VolumeInfo[] | null>(null);
  const [msg, setMsg] = useState("");
  /** Why the figures couldn't be read; the next good read clears it. */
  const [loadError, setLoadError] = useState("");
  const [busy, setBusy] = useState(false);
  const [disk, setDisk] = useState<VmDiskState | null>(null);
  const diskApi = api.vm_disk;

  // A PC without a VM of its own refuses: no card, and no error on a page that works.
  const loadDisk = useCallback(async () => {
    const r = await diskApi?.read();
    if (r?.ok) setDisk(r);
  }, [diskApi]);

  useEffect(() => {
    void loadDisk();
  }, [loadDisk]);

  // Follows a running change; when it ends the other figures are measured again.
  const changing = !!disk?.job?.running;
  const wasChanging = useRef(false);
  useEffect(() => {
    if (wasChanging.current && !changing) {
      void api.storage_usage().then((u) => {
        if (u.ok) takeUsage(u);
      });
    }
    wasChanging.current = changing;
    if (!changing) return;
    return setVisibleInterval(() => void loadDisk(), DISK_POLL_MS);
  }, [api, changing, loadDisk]);

  const load = useCallback(async () => {
    const failed = (e: unknown) => ({ ok: false as const, error: e instanceof Error ? e.message : String(e), fix: undefined });
    const [u, p] = await Promise.all([api.storage_usage().catch(failed), api.storage_preview().catch(failed)]);
    const why = !u.ok ? u : !p.ok ? p : null;
    setLoadError(why ? [why.error, why.fix].filter(Boolean).join(" ") : "");
    if (u.ok) takeUsage(u);
    if (p.ok) {
      setPreview(p.preview);
      setRunning((r) => ({ ...r, preview: !!p.measuring }));
      setPicked(new Set());
      setConfirmed(false);
    }
  }, [api]);

  useEffect(() => {
    void load();
  }, [load]);

  // The engine measures in the background after the first ask: look again until the sizes are in.
  // A figure that is only unknown (the VM is asleep) comes with no measurement to wait for.
  // Not once something is ticked: a fresh list takes the ticks away.
  const measuring = loadError === "" && picked.size === 0 && (running.usage || running.preview);
  useEffect(() => (measuring ? setVisibleInterval(() => void load(), MEASURE_POLL_MS) : undefined), [measuring, load]);

  const onInventory = useCallback((inv: VolumesInventory) => setKept(inv.volumes.filter((v) => v.retained)), []);

  function toggle(id: string) {
    const next = new Set(picked);
    if (!next.delete(id)) next.add(id);
    setPicked(next);
    setConfirmed(false); // a changed selection needs a fresh confirmation
  }

  async function apply() {
    if (!preview) return;
    setBusy(true);
    setMsg("");
    const r = await api.storage_apply(preview.preview_id, [...picked]);
    setBusy(false);
    setConfirmed(false);
    if (!r.ok) return setMsg(r.error);
    setResult(r.result);
    setPicked(new Set());
    const u = await api.storage_usage();
    if (u.ok) takeUsage(u);
  }

  const t = now();
  const items = preview?.items ?? [];
  const free = items.filter((i) => !i.protected);
  const guarded = items.filter((i) => i.protected);
  const chosen = free.filter((i) => picked.has(i.id));
  const total = reclaimable(chosen);
  const groups = new Map<string, CleanupItem[]>();
  for (const i of free) groups.set(i.project ?? "No project", [...(groups.get(i.project ?? "No project") ?? []), i]);
  const atRisk = (kept ?? []).filter((v) => recoveryStatus(v) !== "safe");
  const changed = result?.outcomes.filter((o) => o.state === "changed") ?? [];
  const taken = disk?.disk.file_mb ?? usage?.vm_allocated_mb ?? null;
  const labelOf = (id: string) => items.find((i) => i.id === id)?.label ?? id;

  return (
    <div className={styles.page}>
      {loadError && (
        <p role="alert">
          {loadError}{" "}
          <button type="button" onClick={() => void load()}>
            Retry
          </button>
        </p>
      )}
      <section aria-label="Disk usage" className={styles.card}>
        <div className={styles.cardHead}>
          <h3>Disk usage</h3>
          {usage && (
            <span className={styles.right}>
              {taken !== null && (
                <>
                  Linux VM disk <b>{mb(taken)}</b> taken on this PC ·{" "}
                </>
              )}
              Free on this PC <b>{fig("host_free_mb")}</b>
              {unknown.has("host_total_mb") || !usage.host_total_mb ? "" : ` of ${mb(usage.host_total_mb)}`}
            </span>
          )}
        </div>
        {!usage ? (
          <p role={loadError ? undefined : "status"}>{loadError ? "The sizes could not be read." : "Loading…"}</p>
        ) : (
          <>
            <div className={styles.bar} aria-hidden="true">
              {PARTS.filter((x) => !unknown.has(x.key) && Number(usage[x.key]) > 0).map((x) => (
                <i key={x.key} className={styles[x.tone]} style={{ flexGrow: Number(usage[x.key]) }} />
              ))}
            </div>
            <dl className={styles.usage}>
              {PARTS.map((x) => (
                <div key={x.key}>
                  <dt>
                    <i className={styles[x.tone]} aria-hidden="true" />
                    {x.label}
                  </dt>
                  <dd>{fig(x.key)}</dd>
                </div>
              ))}
            </dl>
            {usage.shared_layers_mb > 0 && !unknown.has("shared_layers_mb") && (
              <p className={styles.muted}>
                {mb(usage.shared_layers_mb)} of image layers are shared between images and counted once.
              </p>
            )}
            {usage.vm_allocated_mb !== null && (
              <p className={styles.muted}>The rows above live inside the VM disk; they are not added to it.</p>
            )}
            {!!usage.runtimes_mb && <p className={styles.muted}>Installed languages take {mb(usage.runtimes_mb)} on this PC, outside the VM disk.</p>}
          </>
        )}
      </section>

      {disk && diskApi && <DiskCard api={diskApi} state={disk} reload={loadDisk} now={t} />}

      <section aria-label="Cleanup" className={styles.card}>
        <h3>Cleanup</h3>
        <p className={styles.muted}>Volumes, your source files and backups are never offered here.</p>
        {preview?.stale && (
          <p className={styles.warn}>
            {preview.measured_at ? `Sizes measured ${age(preview.measured_at, t)} may be out of date.` : "Sizes are not measured yet. They show here as soon as they are."}{" "}
            <button type="button" onClick={() => void load()}>
              Measure again
            </button>
          </p>
        )}
        {preview && free.length === 0 && <p>Nothing to clean up.</p>}
        {[...groups].map(([project, list]) => (
          <Fragment key={project}>
            <h4>{project}</h4>
            <ul className={styles.list}>
              {list.map((i) => (
                <li key={i.id}>
                  <label>
                    <input type="checkbox" checked={picked.has(i.id)} onChange={() => toggle(i.id)} />
                    <span className={styles.badge}>{KIND[i.kind]}</span> <span title={i.label}>{plainImage(i.label)}</span>
                  </label>{" "}
                  <span className={styles.muted}>
                    {i.size_mb > 0 ? `frees ${mb(i.unique_mb)}` : "size not measured"}
                    {i.size_mb > 0 && i.unique_mb < i.size_mb ? ` of ${mb(i.size_mb)} (rest shared)` : ""}
                    {i.last_used > 0 ? ` · used ${age(i.last_used, t)}` : ""}
                  </span>
                </li>
              ))}
            </ul>
          </Fragment>
        ))}
        {guarded.length > 0 && (
          <>
            <h4>Kept</h4>
            <ul className={styles.list}>
              {guarded.map((i) => (
                <li key={i.id}>
                  <span className={styles.badge}>{KIND[i.kind]}</span> <span title={i.label}>{plainImage(i.label)}</span> <span className={styles.muted}>{plainUsers(i.protected ?? "")}</span>
                </li>
              ))}
            </ul>
          </>
        )}
        {free.length > 0 && (
          <div className={styles.apply}>
            <label>
              <input
                type="checkbox"
                aria-label="Confirm cleanup"
                checked={confirmed}
                disabled={chosen.length === 0 || preview?.stale}
                onChange={(e) => setConfirmed(e.target.checked)}
              />{" "}
              Remove {chosen.length} item{chosen.length === 1 ? "" : "s"}{total > 0 ? `, about ${mb(total)}` : ""}
            </label>
            <button type="button" disabled={!confirmed || busy || chosen.length === 0 || preview?.stale} onClick={() => void apply()}>
              Clean up
            </button>
          </div>
        )}
        {result && (
          <div role="status" className={styles.result}>
            <ul className={styles.list}>
              {result.outcomes.map((o) => (
                <li key={o.id}>
                  {labelOf(o.id)}:{" "}
                  {o.state === "removed"
                    ? `removed, ${mb(o.freed_mb)} freed`
                    : o.state === "changed"
                      ? "changed since the preview, skipped"
                      : `failed${o.error ? `: ${o.error}` : ""}`}
                </li>
              ))}
            </ul>
            <p>
              Sandbox store: {result.store_delta_mb <= 0 ? "−" : "+"}
              {mb(result.store_delta_mb)} · This PC: {result.host_free_delta_mb >= 0 ? "+" : "−"}
              {mb(result.host_free_delta_mb)} free
            </p>
            {result.host_free_delta_mb < -result.store_delta_mb && (
              <p className={styles.muted}>
                The VM disk keeps its size on this PC; the freed space is ready inside it for sandboxes.
              </p>
            )}
            {changed.length > 0 && (
              <button type="button" onClick={() => void load()}>
                Refresh the preview
              </button>
            )}
          </div>
        )}
        {msg && <p role="alert">{msg}</p>}
      </section>

      <section aria-label="Before you migrate" className={styles.card}>
        <h3>Before you migrate</h3>
        {kept === null ? (
          <p className={styles.muted}>Shown once the volumes below are read.</p>
        ) : kept.length === 0 ? (
          <p className={styles.muted}>No kept data left behind.</p>
        ) : (
          <>
            <p className={atRisk.length ? styles.warn : styles.muted}>
              {kept.length} kept volume{kept.length === 1 ? "" : "s"}
              {atRisk.length ? `, ${atRisk.length} without a verified backup` : ", all with a verified backup"}.
            </p>
            <ul className={styles.list}>
              {kept.map((v) => (
                <li key={v.id}>
                  <a href={`#volume-${v.id}`}>{v.name}</a> <span className={`${styles.badge} ${recoveryStatus(v) === "safe" ? styles.safe : styles.risk}`}>{STATUS_TEXT[recoveryStatus(v)]}</span>
                </li>
              ))}
            </ul>
          </>
        )}
      </section>

      <p className={styles.muted}>Removing a project keeps its volumes under Kept data. Delete a volume from its own card below.</p>
      <VolumesPage api={api} pollMs={pollMs} now={now} onInventory={onInventory} said={loadError} />
    </div>
  );
}

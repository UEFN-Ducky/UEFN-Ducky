// Sandbox storage (S8.40/S8.41): where the disk goes, a selective cleanup preview, and kept
// data. Cleanup never offers volumes, source files or backups: a volume is deleted only from
// its own card, and removing a project keeps its volumes under Kept data.
import { Fragment, useCallback, useEffect, useState } from "react";
import type { SandboxReply } from "../../types/panel";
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

/** sandbox_storage_preview / sandbox_storage_apply once Ducky-Backend serves them; tests pass fakes. */
export interface StorageApi extends VolumesApi {
  /** `unknown` names each usage figure never measured (sent as 0). */
  storage_usage(): Promise<SandboxReply<{ usage: StorageUsage; unknown?: string[] }>>;
  storage_preview(): Promise<SandboxReply<{ preview: CleanupPreview }>>;
  /** Removes only the named preview items; the backend re-checks each one. */
  storage_apply(preview_id: string, ids: string[]): Promise<SandboxReply<{ result: CleanupResult }>>;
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

const STATUS_TEXT = { safe: "Verified backup", unverified: "Backup not verified", no_backup: "No backup" } as const;

interface Props {
  api: StorageApi;
  pollMs?: number;
  now?: () => number;
}

export function StoragePage({ api, pollMs, now = () => Date.now() / 1000 }: Props) {
  const [usage, setUsage] = useState<StorageUsage | null>(null);
  const [unknown, setUnknown] = useState<ReadonlySet<string>>(new Set());
  const takeUsage = (u: { usage: StorageUsage; unknown?: string[] }) => {
    setUsage(u.usage);
    setUnknown(new Set(u.unknown ?? []));
  };
  /** A figure the backend never measured: "—", never "0 MB". */
  const fig = (key: keyof StorageUsage) => (unknown.has(key) ? "—" : mb(Number(usage?.[key] ?? 0)));
  const [preview, setPreview] = useState<CleanupPreview | null>(null);
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const [confirmed, setConfirmed] = useState(false);
  const [result, setResult] = useState<CleanupResult | null>(null);
  const [kept, setKept] = useState<VolumeInfo[]>([]);
  const [msg, setMsg] = useState("");
  const [busy, setBusy] = useState(false);

  const load = useCallback(async () => {
    const [u, p] = await Promise.all([api.storage_usage(), api.storage_preview()]);
    if (u.ok) takeUsage(u);
    else setMsg(u.error);
    if (p.ok) {
      setPreview(p.preview);
      setPicked(new Set());
      setConfirmed(false);
    } else setMsg(p.error);
  }, [api]);

  useEffect(() => {
    void load();
  }, [load]);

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
  const atRisk = kept.filter((v) => recoveryStatus(v) !== "safe");
  const changed = result?.outcomes.filter((o) => o.state === "changed") ?? [];
  const labelOf = (id: string) => items.find((i) => i.id === id)?.label ?? id;

  return (
    <div className={styles.page}>
      <section aria-label="Disk usage" className={styles.card}>
        <div className={styles.cardHead}>
          <h3>Disk usage</h3>
          {usage && (
            <span className={styles.right}>
              {usage.vm_allocated_mb !== null && (
                <>
                  Linux VM disk <b>{mb(usage.vm_allocated_mb)}</b> taken on this PC ·{" "}
                </>
              )}
              Free on this PC <b>{fig("host_free_mb")}</b>
              {unknown.has("host_total_mb") || !usage.host_total_mb ? "" : ` of ${mb(usage.host_total_mb)}`}
            </span>
          )}
        </div>
        {!usage ? (
          <p>Loading…</p>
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
          </>
        )}
      </section>

      <section aria-label="Cleanup" className={styles.card}>
        <h3>Cleanup</h3>
        <p className={styles.muted}>Volumes, your source files and backups are never offered here.</p>
        {preview?.stale && (
          <p className={styles.warn}>
            {preview.measured_at ? `Sizes measured ${age(preview.measured_at, t)} may be out of date.` : "Sizes are not measured yet."}{" "}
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
                    <span className={styles.badge}>{KIND[i.kind]}</span> {i.label}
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
                  <span className={styles.badge}>{KIND[i.kind]}</span> {i.label} <span className={styles.muted}>{i.protected}</span>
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
        {kept.length === 0 ? (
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
      <VolumesPage api={api} pollMs={pollMs} now={now} onInventory={onInventory} />
    </div>
  );
}

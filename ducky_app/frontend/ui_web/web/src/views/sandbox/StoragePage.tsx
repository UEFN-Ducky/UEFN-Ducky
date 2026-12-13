// Sandbox storage (S8.40/S8.41): disposable cache, kept data and volumes, each with its own
// cleanup. Bulk cleanup only ever clears cache; removing a project keeps its volumes (they
// show under Kept data); a volume is deleted only from its own card.
import { useCallback, useEffect, useState } from "react";
import type { SandboxReply } from "../../types/panel";
import { VolumesPage, type VolumeInfo, type VolumesApi, type VolumesInventory } from "./VolumesPage";
import styles from "./StoragePage.module.css";

export interface CacheItem {
  id: string;
  /** e.g. "Image layers", "Package downloads". */
  label: string;
  size_mb: number;
}

export interface StorageApi extends VolumesApi {
  cache(): Promise<SandboxReply<{ items: CacheItem[] }>>;
  /** Clears cache only: the backend refuses any id that is not a cache item. */
  clear_cache(ids: string[]): Promise<SandboxReply<{ freed_mb: number }>>;
}

const mb = (n: number) => (n >= 1024 ? `${(n / 1024).toFixed(1)} GB` : `${Math.round(n)} MB`);

/** Recovery status of kept data, for the list shown before a migration. */
export function recoveryStatus(v: VolumeInfo): "safe" | "unverified" | "no_backup" {
  if (!v.latest_backup) return "no_backup";
  return v.latest_backup.verified === true ? "safe" : "unverified";
}

const STATUS_TEXT = { safe: "Verified backup", unverified: "Backup not verified", no_backup: "No backup" } as const;

interface Props {
  api: StorageApi;
  pollMs?: number;
  now?: () => number;
}

export function StoragePage({ api, pollMs, now }: Props) {
  const [cache, setCache] = useState<CacheItem[] | null>(null);
  const [kept, setKept] = useState<VolumeInfo[]>([]);
  const [msg, setMsg] = useState("");
  const [busy, setBusy] = useState(false);

  const loadCache = useCallback(async () => {
    const r = await api.cache();
    if (r.ok) setCache(r.items);
    else setMsg(r.error);
  }, [api]);

  useEffect(() => {
    void loadCache();
  }, [loadCache]);

  const onInventory = useCallback((inv: VolumesInventory) => setKept(inv.volumes.filter((v) => v.retained)), []);

  async function clear() {
    if (!cache?.length) return;
    setBusy(true);
    const r = await api.clear_cache(cache.map((c) => c.id));
    setBusy(false);
    setMsg(r.ok ? `Freed ${mb(r.freed_mb)}. Volumes and kept data were not touched.` : r.error);
    void loadCache();
  }

  const total = cache?.reduce((s, c) => s + c.size_mb, 0) ?? 0;
  const atRisk = kept.filter((v) => recoveryStatus(v) !== "safe");

  return (
    <div className={styles.page}>
      <section aria-label="Before you migrate">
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
                  <a href={`#volume-${v.id}`}>{v.name}</a> <span className={styles.badge}>{STATUS_TEXT[recoveryStatus(v)]}</span>
                </li>
              ))}
            </ul>
          </>
        )}
      </section>

      <section aria-label="Cache">
        <h3>Cache</h3>
        <p className={styles.muted}>Safe to clear: Ducky downloads or rebuilds it when needed. Never includes volumes or your files.</p>
        {cache === null ? (
          <p>Loading…</p>
        ) : (
          <ul className={styles.list}>
            {cache.map((c) => (
              <li key={c.id}>
                {c.label} <span className={styles.muted}>{mb(c.size_mb)}</span>
              </li>
            ))}
          </ul>
        )}
        <button type="button" disabled={busy || !cache?.length} onClick={() => void clear()}>
          Clear cache{total ? ` (${mb(total)})` : ""}
        </button>
        {msg && <p role="status">{msg}</p>}
      </section>

      <p className={styles.muted}>
        Removing a project keeps its volumes under Kept data. Delete a volume from its own card below.
      </p>
      <VolumesPage api={api} pollMs={pollMs} now={now} onInventory={onInventory} />
    </div>
  );
}

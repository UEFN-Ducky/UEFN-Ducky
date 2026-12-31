// The whole Linux VM saved, and put back: before an engine update or a move, everything in two
// clicks. Save says what it stops, Restore what is lost since that day.
import { useCallback, useEffect, useState } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import type { SandboxAnswer } from "../../types/panel";
import { formatBytes } from "../../utils/format";
import { plainName } from "./plainName";
import styles from "./VolumesPage.module.css";

export interface VmSnapshot {
  id: string;
  label: string;
  /** Unix seconds. */
  at: number;
  size_bytes: number;
  /** The engine it was made with; "" = unknown. */
  engine: string;
  /** Older than the engine of now. */
  older: boolean;
}

export interface VmSnapshots {
  snapshots: VmSnapshot[];
  /** The engine of now. */
  engine: string;
  /** False: no VM is set up, so there is nothing to save. */
  vm: boolean;
  /** The containers a save stops. */
  stops: string[];
  /** Goes back with Save: refused when something else runs by then. */
  stops_token: string;
  needs_bytes: number;
  free_bytes: number;
  holds_keys: string;
  /** Why a restore that was cut off could not be ended; "" = none. */
  trouble: string;
}

type Done = SandboxAnswer<object>;

/** The calls this component makes; its adapter stands in sandboxApi.ts:
 * `sandbox_snapshots(action, id, label)`. `save` and `restore` answer a tab job: the adapter
 * follows it (`followTabJob`, up to an hour) and answers how it ended. */
export interface SnapshotsCardApi {
  list(): Promise<SandboxAnswer<VmSnapshots>>;
  /** `("save", stopsToken, label)`. */
  save(label: string, stopsToken: string): Promise<Done>;
  /** `("restore", id)`. */
  restore(id: string): Promise<Done>;
  /** `("delete", id)`. */
  remove(id: string): Promise<Done>;
}

/** What a save stops, as the person knows it: chats' containers by name, Ducky's own as what they do. */
export function stopNames(stops: readonly string[]): string {
  const word = (name: string) => (name.startsWith("ducky-box-port-") ? "the ports you opened" : name.startsWith("ducky-box-") ? "Ducky's own helpers" : plainName(name));
  return [...new Set(stops.map(word))].join(", ");
}

const day = (at: number) => new Date(at * 1000).toLocaleDateString("en-GB", { day: "numeric", month: "long", year: "numeric" });

/** 'before-6.3 · 12.1 GB · 23 December 2026 · engine 6.2.1'. */
export function snapshotLine(s: VmSnapshot): string {
  return [s.label, formatBytes(s.size_bytes), day(s.at), s.engine && `engine ${s.engine}`].filter(Boolean).join(" · ");
}

const said = (e: unknown) => (e instanceof Error ? e.message : String(e));

export default function SnapshotsCard({ api }: { api: SnapshotsCardApi }) {
  const { confirm } = useConfirmModal();
  const [now, setNow] = useState<VmSnapshots | null>(null);
  const [hidden, setHidden] = useState(false);
  const [label, setLabel] = useState("");
  const [busy, setBusy] = useState("");
  const [note, setNote] = useState("");
  const [error, setError] = useState("");

  const load = useCallback(async () => {
    try {
      const r = await api.list();
      if (r.ok) setNow(r);
      else if (r.code === "unsupported") setHidden(true);
      else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
    } catch (e) {
      setError(said(e));
    }
  }, [api]);

  useEffect(() => {
    setNow(null);
    setHidden(false);
    setError("");
    void load();
  }, [load]);

  async function act(doing: string, done: string, call: () => Promise<Done>): Promise<boolean> {
    setBusy(doing);
    setNote("");
    setError("");
    let ok = false;
    try {
      const r = await call();
      ok = r.ok;
      if (r.ok) setNote(done);
      else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
    } catch (e) {
      setError(said(e));
    }
    // Also after a refusal: what a save would stop may be another list by now.
    await load();
    setBusy("");
    return ok;
  }

  async function restore(s: VmSnapshot) {
    const older = s.older ? ` It was made with engine ${s.engine}, older than ${now?.engine} of now.` : "";
    const stops = now?.stops.length ? ` ${stopNames(now.stops)} will stop.` : "";
    const yes = await confirm({
      title: `Go back to ${s.label}?`,
      message: `Everything made or changed in the Linux VM since ${day(s.at)} is lost: containers, images, volumes and their data.${stops}${older} If the restored VM doesn't answer, the one of now comes back.`,
      confirmLabel: "Restore",
      danger: true,
    });
    if (yes === true) await act(`Restoring ${s.label}…`, `The VM is back at ${s.label}.`, () => api.restore(s.id));
  }

  async function remove(s: VmSnapshot) {
    const yes = await confirm({ title: `Delete ${s.label}?`, message: `${formatBytes(s.size_bytes)} are freed. The VM of now stays as it is.`, confirmLabel: "Delete snapshot", danger: true });
    if (yes === true) await act(`Deleting ${s.label}…`, `${s.label} is deleted.`, () => api.remove(s.id));
  }

  if (hidden) return null;
  const small = !!now && now.free_bytes < now.needs_bytes * 1.1;
  return (
    <section className={styles.card} aria-label="VM snapshots">
      <header className={styles.head}>
        <span className={styles.name}>Snapshots of the Linux VM</span>
      </header>
      {now && <p className={styles.muted}>{now.holds_keys}</p>}
      {!now && !error && <p role="status" className={styles.muted}>Loading snapshots…</p>}
      {now?.trouble && <p role="alert" className={styles.warn}>{now.trouble}</p>}
      {now && now.snapshots.length === 0 && <p className={styles.muted}>No snapshot is saved.</p>}
      {now && now.snapshots.length > 0 && (
        <ul className={styles.binds}>
          {now.snapshots.map((s) => (
            <li key={s.id} aria-label={s.label}>
              <div>{snapshotLine(s)}</div>
              {s.older && <p className={styles.warn}>Made with the older engine {s.engine}; now it is {now.engine}.</p>}
              <div className={styles.actions}>
                <button type="button" disabled={!!busy} aria-label={`Restore ${s.label}`} onClick={() => void restore(s)}>Restore</button>
                <button type="button" disabled={!!busy} aria-label={`Delete ${s.label}`} onClick={() => void remove(s)}>Delete</button>
              </div>
            </li>
          ))}
        </ul>
      )}
      {now && !now.vm && <p className={styles.muted}>The Linux VM is not set up yet, so there is nothing to save.</p>}
      {now?.vm && (
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void act(`Saving ${label.trim()}…`, `${label.trim()} is saved.`, () => api.save(label.trim(), now.stops_token)).then((ok) => ok && setLabel(""));
          }}
        >
          <p className={now.stops.length > 0 ? styles.warn : styles.muted}>
            {now.stops.length > 0
              ? `Saving stops the VM for some minutes, and with it: ${stopNames(now.stops)}. Containers that don't restart by themselves stay stopped.`
              : "Nothing runs in the VM now, so saving stops nothing."}
          </p>
          <div className={styles.actions}>
            <label>
              Name <input value={label} maxLength={60} placeholder="before-the-update" onChange={(e) => setLabel(e.target.value)} />
            </label>
            <button type="submit" disabled={!!busy || !label.trim() || small}>Save</button>
            <span className={small ? styles.warn : styles.muted}>
              Needs about {formatBytes(now.needs_bytes)}; {formatBytes(now.free_bytes)} free
            </span>
          </div>
        </form>
      )}
      {busy && <p role="status" className={styles.muted}>{busy}</p>}
      {!busy && note && <p role="status" className={styles.muted}>{note}</p>}
      {error && <p role="alert" className={styles.warn}>{error}</p>}
    </section>
  );
}

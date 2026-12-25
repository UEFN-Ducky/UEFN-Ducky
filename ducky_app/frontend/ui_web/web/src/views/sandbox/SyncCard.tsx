// Folders of this sandbox kept in the Linux VM as well: containers read the copy there at the
// VM disk's speed, and a save here reaches them as a change. Removing one keeps the PC's files.
import { useCallback, useEffect, useRef, useState } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./VolumesPage.module.css";

export type SyncState = "copying" | "watching" | "paused" | "problem";

export interface SyncedFolder {
  id: string;
  name: string;
  /** Its path inside the chat's sandbox: what the calls take. */
  folder: string;
  files: number;
  links: number;
  /** Size of the copy on the VM's disk. */
  bytes: number;
  state: SyncState;
  /** Saves here that the VM's copy doesn't have yet. */
  behind: boolean;
  problems: string[];
  /** Saved second versions of files both sides changed, by path in the folder. */
  conflicts: string[];
  /** Containers made with the copy. */
  used_by: string[];
}

export type SyncAnswer = SandboxAnswer<{ folders: SyncedFolder[] }>;
export type SyncRemoved = SandboxAnswer<{ removed: boolean; kept_volume?: string; kept_because?: string }>;

/** The calls this component makes; its adapter stands in sandboxApi.ts. It is bound to the
 * row's chat: `sandbox_sync(action, folder, chat_id)`. */
export interface SyncCardApi {
  list(): Promise<SyncAnswer>;
  add(folder: string): Promise<SyncAnswer>;
  pause(folder: string): Promise<SyncAnswer>;
  resume(folder: string): Promise<SyncAnswer>;
  remove(folder: string): Promise<SyncRemoved>;
  /** `keep_mine` / `keep_theirs`; `path` is `<folder>/<conflict>`. */
  keep(path: string, whose: "mine" | "theirs"): Promise<SyncAnswer>;
}

const count = (n: number, one: string) => `${n.toLocaleString("en-US")} ${one}${n === 1 ? "" : "s"}`;

function size(bytes: number): string {
  const mb = bytes / (1024 * 1024);
  if (mb >= 1024) return `${(mb / 1024).toFixed(1)} GB`;
  return mb >= 1 || bytes === 0 ? `${Math.round(mb)} MB` : "under 1 MB";
}

/** 'web · 90,112 files · 1.2 GB in the VM · watching · used by shop-web'. */
export function syncLine(f: SyncedFolder): string {
  return [
    f.name,
    count(f.files, "file"),
    f.links > 0 && count(f.links, "link"),
    `${size(f.bytes)} in the VM`,
    f.state,
    f.used_by.length > 0 && `used by ${f.used_by.join(", ")}`,
  ]
    .filter(Boolean)
    .join(" · ");
}

const said = (e: unknown) => (e instanceof Error ? e.message : String(e));

export default function SyncCard({ api, pollMs = 3000 }: { api: SyncCardApi; pollMs?: number }) {
  const { confirm } = useConfirmModal();
  const [folders, setFolders] = useState<SyncedFolder[] | null>(null);
  const [hidden, setHidden] = useState(false);
  const [busy, setBusy] = useState(false);
  const [folder, setFolder] = useState("");
  const [note, setNote] = useState("");
  const [error, setError] = useState("");
  // A poll that began before a click must not put the old rows back over its answer.
  const turn = useRef(0);

  const refused = useCallback((r: Extract<SyncAnswer, { ok: false }>) => {
    if (r.code === "unsupported") setHidden(true);
    else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
  }, []);

  useEffect(() => {
    let alive = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    turn.current += 1;
    setFolders(null);
    setHidden(false);
    setNote("");
    setError("");
    const look = async () => {
      const mine = turn.current;
      let again = true;
      try {
        const r = await api.list();
        if (!alive) return;
        if (mine === turn.current) {
          if (r.ok) setFolders(r.folders);
          else refused(r);
        }
        again = r.ok || r.code !== "unsupported";
      } catch (e) {
        if (!alive) return;
        if (mine === turn.current) setError(said(e));
      }
      if (again && pollMs > 0) timer = setTimeout(() => void look(), pollMs);
    };
    void look();
    return () => {
      alive = false;
      clearTimeout(timer);
    };
  }, [api, pollMs, refused]);

  /** One click's call; true when it was done. */
  async function act(call: () => Promise<SyncAnswer>): Promise<boolean> {
    turn.current += 1;
    setBusy(true);
    setNote("");
    setError("");
    try {
      const r = await call();
      if (r.ok) setFolders(r.folders);
      else refused(r);
      return r.ok;
    } catch (e) {
      setError(said(e));
      return false;
    } finally {
      turn.current += 1;
      setBusy(false);
    }
  }

  async function remove(f: SyncedFolder) {
    const used = f.used_by.length > 0 ? ` ${f.used_by.join(", ")} ${f.used_by.length === 1 ? "uses" : "use"} the copy in the VM and won't see new saves until made again.` : "";
    const yes = await confirm({
      title: `Stop syncing ${f.name}?`,
      message: `The files on this PC stay. The copy in the VM goes.${used}`,
      confirmLabel: "Stop syncing",
      danger: true,
    });
    if (yes !== true) return;
    await act(async () => {
      const r = await api.remove(f.folder);
      if (!r.ok) return r;
      if (r.kept_volume) setNote(`${f.name} is no longer synced. Its copy was kept as ${r.kept_volume}: ${r.kept_because ?? "it is in use"}. You can delete it on the Volumes page.`);
      return api.list();
    });
  }

  if (hidden) return null;
  return (
    <section className={styles.card} aria-label="Synced folders">
      <header className={styles.head}>
        <span className={styles.name}>Synced folders</span>
      </header>
      <p className={styles.muted}>Faster for big folders, and dev servers reload when you save.</p>
      {!folders && !error && <p className={styles.muted}>Loading synced folders…</p>}
      {folders && folders.length === 0 && <p className={styles.muted}>No folder is synced.</p>}
      {folders && folders.length > 0 && (
        <ul className={styles.binds}>
          {folders.map((f) => (
            <li key={f.id} aria-label={f.name}>
              <div>{syncLine(f)}</div>
              {f.behind && f.state === "watching" && <p className={styles.muted}>New saves are copied when a container uses this folder.</p>}
              {f.problems.map((p) => (
                <p key={p} className={styles.warn}>{p}</p>
              ))}
              {f.conflicts.map((c) => (
                <div key={c} className={styles.actions}>
                  <span>Changed here and in the VM: {c}</span>
                  <button type="button" disabled={busy} aria-label={`Keep mine: ${c}`} onClick={() => void act(() => api.keep(`${f.folder}/${c}`, "mine"))}>Keep mine</button>
                  <button type="button" disabled={busy} aria-label={`Keep theirs: ${c}`} onClick={() => void act(() => api.keep(`${f.folder}/${c}`, "theirs"))}>Keep theirs</button>
                </div>
              ))}
              <div className={styles.actions}>
                {f.state === "paused" ? (
                  <button type="button" disabled={busy} aria-label={`Resume ${f.name}`} onClick={() => void act(() => api.resume(f.folder))}>Resume</button>
                ) : (
                  <button type="button" disabled={busy} aria-label={`Pause ${f.name}`} onClick={() => void act(() => api.pause(f.folder))}>Pause</button>
                )}
                <button type="button" disabled={busy} aria-label={`Remove ${f.name}`} onClick={() => void remove(f)}>Remove</button>
              </div>
            </li>
          ))}
        </ul>
      )}
      {folders && (
        <form
          className={styles.actions}
          onSubmit={(e) => {
            e.preventDefault();
            void act(() => api.add(folder.trim())).then((done) => done && setFolder(""));
          }}
        >
          <label>
            Folder in this sandbox{" "}
            <input value={folder} placeholder="work/my-app" onChange={(e) => setFolder(e.target.value)} />
          </label>
          <button type="submit" disabled={busy || !folder.trim()}>Sync this folder</button>
        </form>
      )}
      {note && <p role="status" className={styles.muted}>{note}</p>}
      {error && <p role="alert" className={styles.warn}>{error}</p>}
    </section>
  );
}

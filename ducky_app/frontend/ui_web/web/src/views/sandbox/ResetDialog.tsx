// Reset in three sizes: restart, clean, start over. Each shows what it takes before its button
// is on; 'Start over' also needs its words typed, after the volumes by name with an export for
// each. Nothing is deleted by opening this.
import { useCallback, useEffect, useRef, useState } from "react";
import styles from "./CheckDialog.module.css";

export type ResetSize = "restart" | "clean" | "start_over";

interface Named {
  name: string;
  bytes?: number | null;
}

/** `sandbox_reset("preview")`. */
export interface ResetPreview {
  ok: true;
  restart: { text: string };
  /** `images` and the rest are missing while the VM is off. */
  clean: { text?: string; images?: Named[]; stopped?: Named[]; kept?: { name: string; why: string }[]; error?: string };
  start_over: {
    text: string;
    volumes: (Named & { id: string; project: string; chat_id: string })[];
    sandboxes: number;
    templates: string[];
    stays: string[];
    /** There may be more volumes than these. */
    note?: string;
    /** Why it can't run now. */
    blocked?: string;
  };
}

/** How a reset ended. */
export interface ResetDone {
  ok: true;
  text?: string;
  note?: string;
  removed?: string[];
}

export interface ResetRefusal {
  ok: false;
  error?: string;
  fix?: string;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface ResetDialogApi {
  preview(): Promise<ResetPreview | ResetRefusal>;
  /** `sandbox_reset(action)`, its job followed to the end (`followTabJob`). */
  run(action: string): Promise<ResetDone | ResetRefusal>;
  /** `sandbox_volume_export(volume_id)`: asks where to, then saves. */
  exportVolume(volumeId: string): Promise<{ ok: true } | ResetRefusal>;
}

/** What the person types before 'Start over' is on. */
export const WORDS = "start over";

const LABEL: Record<ResetSize, string> = { restart: "Restart", clean: "Clean", start_over: "Start over" };
const RUNNING: Record<ResetSize, string> = { restart: "Restarting…", clean: "Cleaning…", start_over: "Starting over…" };

function size(bytes: number | null | undefined): string {
  if (bytes == null) return "";
  const mb = bytes / 1024 ** 2;
  return mb >= 1024 ? ` · ${Number((mb / 1024).toFixed(1))} GB` : ` · ${Math.ceil(mb)} MB`;
}

const said = (r: ResetRefusal) => [r.error || "The reset was refused.", r.fix].filter(Boolean).join(" ");
const thrown = (e: unknown) => (e instanceof Error ? e.message : String(e));

/** `start_over:settings,keys`: what stays, after a colon. */
export function startOverAction(keep: { settings: boolean; keys: boolean }): string {
  return `start_over:${[keep.settings && "settings", keep.keys && "keys"].filter(Boolean).join(",")}`;
}

function Names({ label, items }: { label: string; items: Named[] }) {
  if (!items.length) return null;
  return (
    <>
      <p className={styles.note}>{label}</p>
      <ul className={styles.names} aria-label={label}>
        {items.map((item, i) => (
          <li key={i}>
            {item.name}
            {size(item.bytes)}
          </li>
        ))}
      </ul>
    </>
  );
}

export default function ResetDialog({ api, onClose, onDone }: { api: ResetDialogApi; onClose?: () => void; onDone?: () => void }) {
  const [preview, setPreview] = useState<ResetPreview | null>(null);
  const [which, setWhich] = useState<ResetSize>("restart");
  const [keep, setKeep] = useState({ settings: true, keys: true });
  const [typed, setTyped] = useState("");
  const [exports, setExports] = useState<Record<string, "busy" | "saved">>({});
  const [running, setRunning] = useState<ResetSize | null>(null);
  const [done, setDone] = useState("");
  const [error, setError] = useState("");
  const alive = useRef(true);

  const load = useCallback(async () => {
    try {
      const r = await api.preview();
      if (!alive.current) return;
      if (r.ok) setPreview(r);
      else setError(said(r));
    } catch (e) {
      if (alive.current) setError(thrown(e));
    }
  }, [api]);

  useEffect(() => {
    alive.current = true;
    void load();
    return () => void (alive.current = false); // a running reset goes on
  }, [load]);

  const exportOne = async (id: string) => {
    setError("");
    setExports((all) => ({ ...all, [id]: "busy" }));
    let saved = false;
    try {
      const r = await api.exportVolume(id);
      saved = r.ok;
      if (!r.ok && alive.current) setError(said(r));
    } catch (e) {
      if (alive.current) setError(thrown(e));
    }
    if (!alive.current) return;
    setExports(({ [id]: _, ...rest }) => (saved ? { ...rest, [id]: "saved" } : rest));
  };

  const run = async () => {
    setRunning(which);
    setDone("");
    setError("");
    try {
      const r = await api.run(which === "start_over" ? startOverAction(keep) : which);
      if (!alive.current) return;
      if (r.ok) {
        setDone([r.text ?? `${LABEL[which]}: done.`, r.note].filter(Boolean).join(" "));
        onDone?.();
      } else {
        setError(said(r));
      }
    } catch (e) {
      if (alive.current) setError(thrown(e));
    }
    if (!alive.current) return;
    setRunning(null);
    // The lists are old now, and the backend asks for a fresh one before it starts over again.
    setTyped("");
    setPreview(null);
    void load();
  };

  const over = preview?.start_over;
  const ready = !!preview && !running && (which !== "start_over" || (!over?.blocked && typed.trim().toLowerCase() === WORDS));

  return (
    <div className={styles.shade} onMouseDown={(e) => void (e.target === e.currentTarget && onClose?.())}>
      <div
        role="dialog"
        aria-modal="true"
        aria-label="Reset the sandbox"
        className={styles.dialog}
        onKeyDown={(e) => {
          if (e.key === "Escape") {
            e.stopPropagation();
            onClose?.();
          }
        }}
      >
        <h2 className={styles.title}>Reset the sandbox</h2>
        <div className={styles.controls}>
          <span className={styles.modes}>
            {(["restart", "clean", "start_over"] as const).map((one) => (
              <button key={one} type="button" autoFocus={one === "restart"} aria-pressed={which === one} className={which === one ? styles.on : styles.mode} disabled={!!running} onClick={() => setWhich(one)}>
                {LABEL[one]}
              </button>
            ))}
          </span>
        </div>

        {!preview && !error && !running && <p className={styles.note}>Looking at what there is…</p>}

        {preview && which === "restart" && <p className={styles.note}>{preview.restart.text}</p>}

        {preview && which === "clean" && (
          <>
            <p className={styles.note}>{preview.clean.text ?? preview.clean.error}</p>
            <Names label="Images that go" items={preview.clean.images ?? []} />
            <Names label="Stopped containers that go" items={preview.clean.stopped ?? []} />
            <Names label="Images that stay" items={(preview.clean.kept ?? []).map((k) => ({ name: `${k.name}: ${k.why}` }))} />
          </>
        )}

        {over && which === "start_over" && (
          <>
            <p className={styles.said}>
              <b>{over.text}</b>
            </p>
            {over.note && (
              <p role="alert" className={styles.message}>
                {over.note}
              </p>
            )}
            {over.volumes.length > 0 && (
              <ul className={styles.names} aria-label="Volumes that go">
                {over.volumes.map((v) => (
                  <li key={v.id}>
                    <span>
                      {v.name}
                      {v.project && ` (${v.project})`}
                      {size(v.bytes)}
                    </span>
                    <button type="button" className={styles.repair} disabled={!!running || exports[v.id] === "busy"} aria-label={`Export ${v.name}`} onClick={() => void exportOne(v.id)}>
                      {exports[v.id] === "busy" ? "Exporting…" : exports[v.id] === "saved" ? "Exported" : "Export…"}
                    </button>
                  </li>
                ))}
              </ul>
            )}
            <p className={styles.note}>
              {`Also deleted: the Linux VM with its images and containers, ${over.sandboxes} sandbox${over.sandboxes === 1 ? "" : "es"} with the files in them`}
              {over.templates.length > 0 && `, the templates ${over.templates.join(", ")}`}.
            </p>
            <p className={styles.note}>{`Not touched: ${over.stays.join(", ")}.`}</p>
            <div className={styles.keep}>
              <label className={styles.option}>
                <input type="checkbox" checked={keep.settings} disabled={!!running} onChange={(e) => setKeep((k) => ({ ...k, settings: e.target.checked }))} />
                Keep settings and network rules
              </label>
              <label className={styles.option}>
                <input type="checkbox" checked={keep.keys} disabled={!!running} onChange={(e) => setKeep((k) => ({ ...k, keys: e.target.checked }))} />
                Keep saved keys
              </label>
            </div>
            {over.blocked ? (
              <p role="alert" className={styles.message}>
                {over.blocked}
              </p>
            ) : (
              <label className={styles.typed}>
                {`Type "${WORDS}" to go on`}
                <input type="text" value={typed} disabled={!!running} autoComplete="off" onChange={(e) => setTyped(e.target.value)} />
              </label>
            )}
          </>
        )}

        {running && (
          <p role="status" className={styles.note}>
            {`${RUNNING[running]} This can take a few minutes. You can close this window: it goes on.`}
          </p>
        )}
        {done && (
          <p role="status" className={styles.note}>
            {done}
          </p>
        )}
        {error && (
          <p role="alert" className={styles.message}>
            {error}
          </p>
        )}

        <div className={styles.foot}>
          <button type="button" className={styles.ghost} disabled={!ready} onClick={() => void run()}>
            {running ? RUNNING[running] : LABEL[which]}
          </button>
          {onClose && (
            <button type="button" onClick={onClose}>
              Close
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

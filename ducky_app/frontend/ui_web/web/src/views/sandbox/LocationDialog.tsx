// Where the VM's disk and the sandboxes live: the present folder with its sizes, a new one that
// is checked before Move is on, the move's progress, and the old copy, which only the person
// deletes. The move runs in Ducky: closing this dialog changes nothing about it.
import { useCallback, useEffect, useRef, useState } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import type { SandboxAnswer } from "../../types/panel";
import { setVisibleInterval } from "../../utils/visibleInterval";
import styles from "./CheckDialog.module.css";

export interface LocationParts {
  vm: number;
  sandboxes: number;
  /** Shown only: backups stay where they are. */
  backups: number;
}

export interface LocationJob {
  to: string;
  step: string;
  done_bytes: number;
  total_bytes: number;
  can_cancel: boolean;
  state: "running" | "done" | "cancelled" | "failed";
  error: string | null;
}

export type LocationState = SandboxAnswer<{
  folder: string;
  /** The chosen folder's drive is away. */
  missing: string | null;
  /** Null while a move runs. */
  parts: LocationParts | null;
  job: LocationJob | null;
  /** What a finished move left behind. */
  old: { bytes: number } | null;
}>;

export type LocationCheck = SandboxAnswer<{ folder: string; parts: LocationParts; needed: number; free: number; stops: string[] }>;

/** The calls this component makes; its adapter stands in sandboxApi.ts:
 * `sandbox_place(action, folder)`, and `pick_workflow_folder` for `pick` ("" = nothing chosen). */
export interface LocationDialogApi {
  state(): Promise<LocationState>;
  pick(): Promise<string>;
  check(folder: string): Promise<LocationCheck>;
  move(folder: string): Promise<LocationState>;
  cancel(): Promise<LocationState>;
  deleteOld(): Promise<LocationState>;
}

const GB = 1024 ** 3;

function size(bytes: number): string {
  const gb = bytes / GB;
  if (gb >= 10) return `${Math.round(gb)} GB`;
  if (gb >= 0.1) return `${Number(gb.toFixed(1))} GB`;
  return `${Math.ceil(bytes / 1024 ** 2)} MB`;
}

export function partsLine(p: LocationParts): string {
  return `VM disk ${size(p.vm)} · Sandboxes ${size(p.sandboxes)} · Backups ${size(p.backups)}`;
}

const said = (r: { error: string; fix?: string }) => (r.fix ? `${r.error} ${r.fix}` : r.error);
const thrown = (e: unknown) => (e instanceof Error ? e.message : String(e));

export default function LocationDialog({ api, onClose, pollMs = 1000 }: { api: LocationDialogApi; onClose?: () => void; pollMs?: number }) {
  const { confirm } = useConfirmModal();
  const [state, setState] = useState<Extract<LocationState, { ok: true }> | null>(null);
  const [parts, setParts] = useState<LocationParts | null>(null);
  const [picked, setPicked] = useState("");
  const [check, setCheck] = useState<LocationCheck | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const alive = useRef(true);

  const take = useCallback((r: LocationState) => {
    if (!alive.current) return;
    if (!r.ok) return setError(said(r));
    setError("");
    setState(r);
    if (r.parts) setParts(r.parts);
  }, []);
  const load = useCallback(() => api.state().then(take, (e: unknown) => alive.current && setError(thrown(e))), [api, take]);

  useEffect(() => {
    alive.current = true;
    void load();
    return () => void (alive.current = false); // stops asking; the move goes on
  }, [load]);

  const job = state?.job ?? null;
  const running = job?.state === "running";
  useEffect(() => {
    if (!running) return;
    return setVisibleInterval(() => void load(), pollMs);
  }, [running, load, pollMs]);

  async function run(work: () => Promise<void>) {
    setBusy(true);
    setError("");
    try {
      await work();
    } catch (e) {
      if (alive.current) setError(thrown(e));
    } finally {
      if (alive.current) setBusy(false);
    }
  }

  const choose = () =>
    run(async () => {
      const folder = await api.pick();
      if (!folder || !alive.current) return;
      setPicked(folder);
      setCheck(null);
      const r = await api.check(folder);
      if (alive.current) setCheck(r);
    });

  const move = () =>
    run(async () => {
      if (!check?.ok) return;
      const r = await api.move(check.folder);
      take(r);
      // Either way this check is used up: the next move is checked again.
      if (alive.current) setCheck(null);
      if (alive.current && r.ok) setPicked("");
    });

  const deleteOld = () =>
    run(async () => {
      const yes = await confirm({
        title: "Delete the old copy?",
        message: `Ducky now works from ${state?.folder}. The VM disk and sandboxes in the old folder are deleted for good.`,
        confirmLabel: "Delete",
        danger: true,
      });
      if (yes === true) take(await api.deleteOld());
    });

  const old = running ? null : (state?.old ?? null);
  return (
    <div className={styles.shade} onMouseDown={(e) => void (e.target === e.currentTarget && onClose?.())}>
      <div
        role="dialog"
        aria-modal="true"
        aria-label="Data location"
        className={styles.dialog}
        onKeyDown={(e) => {
          if (e.key === "Escape") onClose?.();
        }}
      >
        <h2 className={styles.title}>Data location</h2>
        {!state && !error && <p className={styles.note}>Measuring the folders…</p>}
        {state && (
          <>
            <div className={styles.controls}>
              <span className={styles.said}>{state.folder}</span>
              {!running && !old && !state.missing && (
                <button type="button" autoFocus disabled={busy} onClick={() => void choose()}>
                  Choose…
                </button>
              )}
            </div>
            {parts && <p className={styles.note}>{partsLine(parts)}</p>}
            {state.missing && (
              <p role="alert" className={styles.message}>
                {state.missing}
              </p>
            )}
          </>
        )}

        {picked && !running && (
          <section aria-label="New folder">
            <p className={styles.said}>
              Move to <b>{picked}</b>
            </p>
            {!check && busy && <p className={styles.note}>Checking the folder…</p>}
            {check && !check.ok && (
              <p role="alert" className={styles.message}>
                {said(check)}
              </p>
            )}
            {check?.ok && (
              <>
                <p className={styles.note}>
                  {`${size(check.needed)} needed, ${size(check.free)} free. Backups stay where they are. The old folder is kept until you delete it.`}
                </p>
                {check.stops.length > 0 && (
                  <>
                    <p className={styles.note}>These stop during the move:</p>
                    <ul className={styles.note} aria-label="Stops during the move">
                      {check.stops.map((name, i) => (
                        <li key={i}>{name}</li>
                      ))}
                    </ul>
                  </>
                )}
              </>
            )}
          </section>
        )}

        {running && job && (
          <section aria-label="Move">
            <p className={styles.said}>
              Moving to <b>{job.to}</b>
            </p>
            <progress aria-label="Copied" max={job.total_bytes || 1} value={job.done_bytes} style={{ width: "100%" }} />
            <p role="status" className={styles.note}>
              {`${job.step} · ${size(job.done_bytes)} of ${size(job.total_bytes)}`}
            </p>
            <p className={styles.note}>You can close this window: the move goes on.</p>
          </section>
        )}
        {job?.state === "done" && old && (
          <p role="status" className={styles.note}>
            The data moved. Check that everything works, then delete the old copy.
          </p>
        )}
        {job && (job.state === "failed" || job.state === "cancelled") && job.error && (
          <p role="status" className={styles.message}>
            {job.error}
          </p>
        )}
        {error && (
          <p role="alert" className={styles.message}>
            {error}
          </p>
        )}

        <div className={styles.foot}>
          {running && (
            <button type="button" className={styles.ghost} disabled={busy || !job?.can_cancel} onClick={() => void run(async () => take(await api.cancel()))}>
              Cancel the move
            </button>
          )}
          {old && (
            <button type="button" className={styles.ghost} disabled={busy} onClick={() => void deleteOld()}>
              {`Delete the old copy (${size(old.bytes)})`}
            </button>
          )}
          {state && !running && !old && (
            <button type="button" disabled={busy || !check?.ok} onClick={() => void move()}>
              Move
            </button>
          )}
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

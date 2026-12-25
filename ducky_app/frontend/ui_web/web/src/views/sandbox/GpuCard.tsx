// GPU access of one project: off until the person turns it on here, after reading what it opens.
import { useCallback, useEffect, useRef, useState } from "react";
import type { SandboxAnswer, SandboxRefusal } from "../../types/panel";
import styles from "./VolumesPage.module.css";

export interface GpuInfo {
  allowed: boolean;
  /** `asleep`: the Linux VM was not woken to look; `gpu` is the card it had when it last ran. */
  state?: "ready" | "asleep";
  gpu?: string | null;
  driver?: string;
  memory_mb?: number;
  /** Allowed, but the driver or the VM changed since: containers can't start with the GPU. */
  set_up_again?: boolean;
  /** After `off`: the running containers that keep the GPU until they are made again. */
  restart?: string[];
  note?: string;
}

/** No usable GPU: the reason, and whether the project was allowed before the card went. */
export type GpuReply = Extract<SandboxAnswer<GpuInfo>, { ok: true }> | (SandboxRefusal & { allowed?: boolean });

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface GpuCardApi {
  /** The project's name, as the person knows it. */
  project: string;
  /** `sandbox_gpu` with action `look`, for the chat that owns the project. */
  look(): Promise<GpuReply>;
  /** `sandbox_gpu` with action `on` or `off`. The first `on` downloads 8 MB. */
  set(on: boolean): Promise<GpuReply>;
}

const gb = (mb: number) => `${Math.round(mb / 1024)} GB`;

/** `said`: an error the page shows already; the card doesn't say it again. */
export default function GpuCard({ api, said }: { api: GpuCardApi; said?: string }) {
  const [reply, setReply] = useState<GpuReply | null>(null);
  const [asking, setAsking] = useState(false);
  const [busy, setBusy] = useState<"" | "look" | "on" | "off">("");
  const [error, setError] = useState("");
  const [note, setNote] = useState("");
  // The newest call wins: an answer for the project shown before is dropped.
  const latest = useRef(0);

  const look = useCallback(async () => {
    const mine = ++latest.current;
    setBusy("look");
    setError("");
    try {
      const answer = await api.look();
      if (mine === latest.current) setReply(answer);
    } catch (e) {
      if (mine === latest.current) setError(String((e as Error)?.message ?? e));
    } finally {
      if (mine === latest.current) setBusy("");
    }
  }, [api]);

  useEffect(() => {
    setReply(null);
    setAsking(false);
    setNote("");
    void look();
    return () => void latest.current++;
  }, [look]);

  async function change(on: boolean) {
    const mine = ++latest.current;
    setAsking(false);
    setBusy(on ? "on" : "off");
    setError("");
    setNote("");
    try {
      const answer = await api.set(on);
      if (mine !== latest.current) return;
      if (answer.ok) {
        setNote(answer.restart?.length ? (answer.note ?? "") : "");
        await look();
        return;
      }
      setError(answer.fix ? `${answer.error} ${answer.fix}` : answer.error);
    } catch (e) {
      if (mine === latest.current) setError(String((e as Error)?.message ?? e));
    }
    if (mine === latest.current) setBusy("");
  }

  const gpu = reply?.ok ? reply.gpu : null;
  const allowed = reply?.allowed === true;
  // A look that failed says nothing about the GPU.
  const known = !!reply && (reply.ok || reply.code === "unsupported" || reply.allowed !== undefined);
  const { project } = api;

  return (
    <article className={styles.card} aria-label="GPU access">
      <header className={styles.head}>
        <span className={styles.name}>GPU</span>
        {reply && (
          <span className={styles.badge} data-testid="gpu-state">
            {known ? `${gpu ?? "No GPU"} · ${allowed ? "on" : "off"} for ${project}` : "not known now"}
          </span>
        )}
      </header>

      {!reply && !error && <p role="status" className={styles.muted}>Looking for a GPU…</p>}
      {reply && !reply.ok && !said?.includes(reply.error) && (
        <p className={styles.muted} data-testid="gpu-reason">
          {reply.error} {reply.fix}
        </p>
      )}
      {reply?.ok && reply.note && <p className={styles.muted}>{reply.note}</p>}
      {reply?.ok && !gpu && <p className={styles.muted}>Start the Linux VM, then look again.</p>}
      {reply?.ok && gpu && (
        <p className={styles.muted}>
          {[reply.memory_mb ? gb(reply.memory_mb) : "", reply.driver ? `driver ${reply.driver}` : ""].filter(Boolean).join(" · ")}
        </p>
      )}
      {reply?.ok && reply.set_up_again && (
        <p className={styles.warn}>The GPU driver or the Linux VM changed. Set it up again, or {project}&apos;s containers can&apos;t start.</p>
      )}

      <div className={styles.actions}>
        {gpu && (
          <label>
            <input
              type="checkbox"
              role="switch"
              checked={allowed}
              disabled={busy !== "" || asking}
              onChange={() => (allowed ? void change(false) : setAsking(true))}
            />{" "}
            Let {project} use the GPU
          </label>
        )}
        {reply?.ok && reply.set_up_again && (
          <button type="button" disabled={busy !== ""} onClick={() => void change(true)}>
            Set up again
          </button>
        )}
        {/* The card is gone but the permission is still saved: it can always be taken back. */}
        {!gpu && allowed && (
          <button type="button" disabled={busy !== ""} onClick={() => void change(false)}>
            Turn off for {project}
          </button>
        )}
        <button type="button" disabled={busy !== ""} onClick={() => void look()}>
          Look again
        </button>
      </div>

      {busy === "on" && (
        <p role="status" className={styles.muted}>
          Setting the GPU up in the Linux VM…
        </p>
      )}
      {asking && (
        <div role="alertdialog" aria-label={`Let ${project} use the GPU?`} className={styles.danger}>
          <p>
            Programs in {project}&apos;s containers can then use the GPU driver of this PC. That driver runs outside the sandbox&apos;s walls, so
            turn this on only for a project you trust. Other projects stay without it.
          </p>
          <p>
            The first time, Ducky downloads NVIDIA&apos;s container toolkit (8 MB) into its Linux VM. Containers made from now on get the GPU; make a
            running one again to give it the GPU.
          </p>
          <div className={styles.actions}>
            <button type="button" onClick={() => void change(true)}>
              Turn on
            </button>
            <button type="button" autoFocus onClick={() => setAsking(false)}>
              Cancel
            </button>
          </div>
        </div>
      )}
      {note && (
        <p role="status" className={styles.warn}>
          {note}
        </p>
      )}
      {error && <p role="alert">{error}</p>}
    </article>
  );
}

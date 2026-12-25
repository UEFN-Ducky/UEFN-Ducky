// A Linux PC without virtualization: the offer of the slow VM, and, while it is on, why this
// PC is slow. Shows nothing on any other PC.
import { useCallback, useEffect, useState } from "react";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./VolumesPage.module.css";

export type SlowVmAnswer = SandboxAnswer<{
  /** This PC has no virtualization (no /dev/kvm). */
  needed: boolean;
  /** The person's choice. */
  on: boolean;
  /** The VM runs without virtualization now. */
  slow: boolean;
  /** How to turn virtualization on; empty when it is not needed. */
  virtualization_fix: string;
  /** What to install first; empty when it is there. */
  qemu_fix: string;
}>;

/** The calls this component makes; its adapter stands in sandboxApi.ts:
 * `sandbox_slow_vm()` looks, `sandbox_slow_vm(on)` saves the choice. */
export interface SlowVmNoticeApi {
  get(): Promise<SlowVmAnswer>;
  set(on: boolean): Promise<SlowVmAnswer>;
}

type State = Extract<SlowVmAnswer, { ok: true }>;

export default function SlowVmNotice({ api }: { api: SlowVmNoticeApi }) {
  const [state, setState] = useState<State | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const take = useCallback((r: SlowVmAnswer) => {
    if (r.ok) {
      setState(r);
      setError("");
    } else if (r.code !== "unsupported") setError(r.fix ? `${r.error} ${r.fix}` : r.error);
  }, []);

  useEffect(() => {
    let alive = true;
    setState(null);
    setError("");
    api.get().then(
      (r) => alive && take(r),
      // Only a look: a PC that needs no slow VM must not show its error.
      () => {},
    );
    return () => void (alive = false);
  }, [api, take]);

  async function choose(on: boolean) {
    setBusy(true);
    try {
      take(await api.set(on));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  if (!state?.needed) return null;
  return (
    <section className={styles.card} aria-label="Slow VM">
      <header className={styles.head}>
        <span className={styles.name}>No virtualization on this PC</span>
        {state.slow && <span className={styles.badge}>slow VM</span>}
      </header>
      {state.slow ? (
        <>
          <p>Containers run, many times slower. Kubernetes and builds for other processors are off.</p>
          <p className={styles.muted}>To make it fast: {state.virtualization_fix}</p>
          <div className={styles.actions}>
            <button type="button" disabled={busy} onClick={() => void choose(false)}>
              {busy ? "Stopping the VM…" : "Turn off the slow VM"}
            </button>
            <span>This stops the VM and its containers. Without virtualization they don't start again.</span>
          </div>
        </>
      ) : (
        <>
          <p>Containers need a Linux VM, and it can't start yet. There are two ways:</p>
          <ol>
            <li><b>Turn on virtualization (best).</b> {state.virtualization_fix}</li>
            <li><b>Use the slow VM.</b> Containers run, many times slower. Kubernetes and builds for other processors stay off.</li>
          </ol>
          <div className={styles.actions}>
            <button type="button" disabled={busy} onClick={() => void choose(true)}>
              Use the slow VM
            </button>
            <span>You can turn it off here at any time.</span>
          </div>
        </>
      )}
      {state.qemu_fix && <p className={styles.warn}>{state.qemu_fix}</p>}
      {error && <p role="alert" className={styles.warn}>{error}</p>}
    </section>
  );
}

// The devices of the Linux VM one project's containers may use: each off until the person
// turns it on, one at a time. Allow asks first; taking back is one click.
import { useCallback, useEffect, useState } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./VolumesPage.module.css";

export interface SandboxDevice {
  id: string;
  use_for: string;
  /** What a program could do with it, in plain words. */
  means: string;
  allowed: boolean;
}

export type DevicesAnswer = SandboxAnswer<{ devices: SandboxDevice[]; note?: string }>;

/** The calls this component makes; its adapter stands in sandboxApi.ts. It is bound to the
 * row's chat: `sandbox_devices(action, device, chat_id)`. */
export interface DevicesCardApi {
  list(): Promise<DevicesAnswer>;
  allow(device: string): Promise<DevicesAnswer>;
  takeBack(device: string): Promise<DevicesAnswer>;
}

/** 'device: fuse' for each allowed device. */
export function DeviceChips({ devices }: { devices: readonly SandboxDevice[] }) {
  return (
    <>
      {devices.filter((d) => d.allowed).map((d) => (
        <span key={d.id} className={styles.badge}>{`device: ${d.id}`}</span>
      ))}
    </>
  );
}

export default function DevicesCard({ api }: { api: DevicesCardApi }) {
  const { confirm } = useConfirmModal();
  const [devices, setDevices] = useState<SandboxDevice[] | null>(null);
  const [hidden, setHidden] = useState(false);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const [error, setError] = useState("");

  const take = useCallback((r: DevicesAnswer) => {
    if (r.ok) {
      setDevices(r.devices);
      setNote(r.note ?? "");
      setError("");
    } else if (r.code === "unsupported") setHidden(true);
    else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
  }, []);

  useEffect(() => {
    let alive = true;
    setDevices(null);
    setHidden(false);
    setNote("");
    setError("");
    api.list().then(
      (r) => alive && take(r),
      (e: unknown) => alive && setError(e instanceof Error ? e.message : String(e)),
    );
    return () => void (alive = false);
  }, [api, take]);

  async function flip(d: SandboxDevice) {
    if (!d.allowed) {
      const yes = await confirm({
        title: `Allow ${d.id} for this project?`,
        message: `${d.means} Other projects don't get it. You can take it back here at any time.`,
        confirmLabel: "Allow",
        danger: true,
      });
      if (yes !== true) return;
    }
    setBusy(true);
    try {
      take(await (d.allowed ? api.takeBack(d.id) : api.allow(d.id)));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  if (hidden) return null;
  return (
    <section className={styles.card} aria-label="Devices">
      <header className={styles.head}>
        <span className={styles.name}>Devices</span>
        {devices && <DeviceChips devices={devices} />}
      </header>
      {!devices && !error && <p className={styles.muted}>Loading devices…</p>}
      {devices && (
        <ul className={styles.binds}>
          {devices.map((d) => (
            <li key={d.id}>
              <label>
                <input type="checkbox" role="switch" aria-label={`Allow ${d.id}`} checked={d.allowed} disabled={busy} onChange={() => void flip(d)} />{" "}
                <span className={styles.name}>{d.id}</span> · {d.use_for} · {d.allowed ? "on" : "off"}
              </label>
            </li>
          ))}
        </ul>
      )}
      {note && <p role="status" className={styles.muted}>{note}</p>}
      {error && <p role="alert" className={styles.warn}>{error}</p>}
    </section>
  );
}

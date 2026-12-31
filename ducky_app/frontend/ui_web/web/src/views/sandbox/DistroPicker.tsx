// The person's own WSL distros and Ducky's container engine: each off until switched on here.
import { useCallback, useEffect, useState } from "react";
import { confirmFromHost } from "../../contexts/ConfirmModalContext";
import type { SandboxAnswer } from "../../types/panel";
import { copyTextOrThrow } from "../../utils/copyText";
import styles from "./DistroPicker.module.css";

export interface OwnDistro {
  name: string;
  running: boolean;
  /** `docker` and `podman` when found; null = not running, so not asked. */
  tools: string[] | null;
  linked: boolean;
  /** The shell line that points a program at Ducky's engine; null = not linked. */
  line: string | null;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface DistroPickerApi {
  distros(): Promise<SandboxAnswer<{ distros: OwnDistro[] }>>;
  link(distro: string): Promise<SandboxAnswer<{ line: string }>>;
  unlink(distro: string): Promise<SandboxAnswer<object>>;
}

const said = (r: { error: string; fix?: string }) => (r.fix ? `${r.error} ${r.fix}` : r.error);
const failed = (e: unknown) => ({ ok: false as const, error: e instanceof Error ? e.message : String(e), fix: undefined });

function state(d: OwnDistro): string {
  if (d.linked) return "linked";
  return d.running ? "running" : "stopped";
}

export default function DistroPicker({ api }: { api: DistroPickerApi }) {
  const [distros, setDistros] = useState<OwnDistro[] | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState("");
  const [copied, setCopied] = useState("");

  const load = useCallback(async () => {
    const r = await api.distros().catch(failed);
    if (r.ok) setDistros(r.distros);
    else setError(said(r));
  }, [api]);

  useEffect(() => {
    void load();
  }, [load]);

  async function flip(d: OwnDistro, on: boolean) {
    if (on) {
      const yes = await confirmFromHost({
        title: `Link ${d.name}?`,
        message:
          `Programs in ${d.name} can then start and stop containers in Ducky's VM. ` +
          `${d.name} keeps running while it is linked. The link ends when you switch it off or close Ducky.`,
        confirmLabel: "Link",
        danger: true,
      }).catch(() => false);
      if (yes !== true) return;
    }
    setBusy(d.name);
    setError("");
    setCopied("");
    const r = await (on ? api.link(d.name) : api.unlink(d.name)).catch(failed);
    if (!r.ok) setError(said(r));
    await load();
    setBusy("");
  }

  async function copy(line: string) {
    try {
      await copyTextOrThrow(line);
      setCopied(line);
    } catch (e) {
      setError(`Could not copy the line: ${failed(e).error}`);
    }
  }

  return (
    <section className={styles.card} aria-label="Your WSL distros">
      <header className={styles.head}>
        <h3>Your WSL distros</h3>
        <button type="button" disabled={busy !== ""} onClick={() => (setError(""), void load())}>
          Refresh
        </button>
      </header>
      <p className={styles.muted}>Let docker or podman in a distro of yours use Ducky's container engine. Off until you switch it on.</p>
      {error && <p role="alert">{error}</p>}
      {!distros && !error && <p className={styles.muted}>Looking for distros…</p>}
      {distros?.length === 0 && <p className={styles.muted}>No WSL 2 distros of your own on this PC.</p>}
      <ul className={styles.list}>
        {distros?.map((d) => (
          <li key={d.name}>
            <label className={styles.row}>
              <input
                type="checkbox"
                role="switch"
                aria-label={`Link ${d.name}`}
                checked={d.linked}
                disabled={busy !== ""}
                onChange={(e) => void flip(d, e.target.checked)}
              />
              <span>
                {d.name} · {busy === d.name ? "working…" : state(d)}
              </span>
              {d.tools?.map((tool) => (
                <span key={tool} className={styles.chip}>
                  {tool}
                </span>
              ))}
            </label>
            {d.linked && d.tools?.length === 0 && <p className={styles.muted}>No docker or podman found in {d.name}: install one there to use the link.</p>}
            {d.linked && d.line && (
              <div className={styles.line}>
                <p className={styles.muted}>
                  Run this line in {d.name}. Ducky writes it into no file; if you add it to one, take it out again after unlinking. Folders inside the
                  distro can't be mounted.
                </p>
                <code>{d.line}</code>
                <button type="button" onClick={() => void copy(d.line!)}>
                  {copied === d.line ? "Copied" : "Copy"}
                </button>
              </div>
            )}
          </li>
        ))}
      </ul>
    </section>
  );
}

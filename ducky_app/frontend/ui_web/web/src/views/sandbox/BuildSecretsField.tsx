// The build form's secrets: tick saved ones by name, add one (its value is sent once and leaves
// the form), remove one. A value never comes back from the backend.
import { useEffect, useId, useState } from "react";
import type { SandboxRefusal, SandboxAnswer } from "../../types/panel";
import styles from "./BuildSecretsField.module.css";

/** The calls this component makes; its adapter stands in sandboxApi.ts (`sandbox_build_secrets`). */
export interface BuildSecretsFieldApi {
  list(): Promise<SandboxAnswer<{ secrets: string[] }>>;
  add(name: string, value: string): Promise<SandboxAnswer<{ secrets: string[] }>>;
  remove(name: string): Promise<SandboxAnswer<{ secrets: string[] }>>;
}

export interface BuildSecretsFieldProps {
  api: BuildSecretsFieldApi;
  /** The ticked names: the build request's `secrets`. */
  value: readonly string[];
  onChange(names: string[]): void;
}

const NAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/;

export function secretLine(name: string): string {
  return `RUN --mount=type=secret,id=${name} <command>  # reads /run/secrets/${name}`;
}

const failed = (e: unknown): SandboxRefusal => ({ ok: false, code: "disconnected", error: (e as Error).message || "Ducky-Backend is not answering." });

export default function BuildSecretsField({ api, value, onChange }: BuildSecretsFieldProps) {
  const [saved, setSaved] = useState<string[] | null>(null);
  const [name, setName] = useState("");
  const [secret, setSecret] = useState("");
  const [busy, setBusy] = useState(false);
  const [refusal, setRefusal] = useState<SandboxRefusal | null>(null);
  const id = useId();

  useEffect(() => {
    let live = true;
    api
      .list()
      .catch(failed)
      .then((reply) => {
        if (!live) return;
        if (reply.ok) setSaved(reply.secrets);
        else setRefusal(reply);
      });
    return () => {
      live = false;
    };
  }, [api]);

  const run = async (call: () => Promise<SandboxAnswer<{ secrets: string[] }>>): Promise<boolean> => {
    setBusy(true);
    setRefusal(null);
    const reply = await call().catch(failed);
    setBusy(false);
    if (reply.ok) setSaved(reply.secrets);
    else setRefusal(reply);
    return reply.ok;
  };

  const trimmed = name.trim();
  const ready = !busy && NAME.test(trimmed) && secret !== "";
  const add = async () => {
    const sent = secret;
    // Out of the form before the answer: it is typed again after a refusal.
    setSecret("");
    if (await run(() => api.add(trimmed, sent))) {
      setName("");
      if (!value.includes(trimmed)) onChange([...value, trimmed]);
    }
  };

  const remove = async (gone: string) => {
    if (await run(() => api.remove(gone))) onChange(value.filter((n) => n !== gone));
  };

  const toggle = (n: string) => onChange(value.includes(n) ? value.filter((v) => v !== n) : [...value, n]);

  return (
    <fieldset className={styles.field}>
      <legend>Secrets</legend>
      {saved?.length === 0 && <span className={styles.muted}>None saved yet.</span>}
      {!!saved?.length && (
        <div className={styles.chips}>
          {saved.map((n) => (
            <span key={n} className={styles.chip} data-on={value.includes(n)}>
              <button type="button" aria-pressed={value.includes(n)} onClick={() => toggle(n)}>
                {n}
              </button>
              <button type="button" aria-label={`Remove ${n}`} title={`Remove ${n} from this PC`} disabled={busy} onClick={() => void remove(n)}>
                ×
              </button>
            </span>
          ))}
        </div>
      )}
      <div
        className={styles.add}
        onKeyDown={(e) => {
          // Enter saves the secret; it never starts the build form around this field.
          if (e.key !== "Enter" || !(e.target instanceof HTMLInputElement)) return;
          e.preventDefault();
          if (ready) void add();
        }}
      >
        <input aria-label="Secret name" placeholder="npm" value={name} autoComplete="off" spellCheck={false} onChange={(e) => setName(e.target.value)} />
        <input aria-label="Secret value" type="password" placeholder="Value" value={secret} autoComplete="new-password" aria-describedby={`${id}-kept`} onChange={(e) => setSecret(e.target.value)} />
        <button type="button" disabled={!ready} onClick={() => void add()}>
          Save
        </button>
      </div>
      {trimmed && !NAME.test(trimmed) && <span className={styles.error}>A name has letters, digits, . _ and - only.</span>}
      <span id={`${id}-kept`} className={styles.muted}>
        Kept in this PC's credential store. A build uses it by name; the image never holds it.
      </span>
      {refusal && (
        <div role="alert" className={styles.error}>
          {refusal.error} {refusal.fix}
        </div>
      )}
      {value.map((n) => (
        <code key={n} className={styles.line}>
          {secretLine(n)}
        </code>
      ))}
      {value.length > 0 && <span className={styles.muted}>A changed value does not rebuild a cached step: build without cache after changing one.</span>}
    </fieldset>
  );
}

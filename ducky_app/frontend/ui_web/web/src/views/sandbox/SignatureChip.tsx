// Who signed an image. Four states, four looks: only a wrong signature is red. "Not signed" is
// grey, as most images aren't. "Signed" always comes with the name, never a bare "safe".
import { useCallback, useEffect, useState } from "react";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./VolumesPage.module.css";

export type SignatureState = "signed" | "unsigned" | "wrong" | "unknown";

export interface ImageSigner {
  identity: string;
  issuer: string;
}

export type SignatureAnswer = SandboxAnswer<{
  state: SignatureState;
  digest: string;
  identity?: string;
  issuer?: string;
  /** Every confirmed signer; `identity` and `issuer` are the first one's. */
  signers: ImageSigner[];
  /** The sentence for every state but signed. */
  why?: string;
  /** The signer this project expects, when it has a rule. */
  expected?: ImageSigner;
}>;

type Signature = Extract<SignatureAnswer, { ok: true }>;

/** The calls this component makes; its adapter stands in sandboxApi.ts. It is bound to one
 * image and the project's chat: `sandbox_signature_rules(action, image, identity, chat_id)`.
 * Keep the object stable between renders: a new one asks again. */
export interface SignatureChipApi {
  /** action `check` */
  check(): Promise<SignatureAnswer>;
  /** action `expect` */
  expect(identity: string): Promise<SandboxAnswer<object>>;
  /** action `forget` */
  forget(): Promise<SandboxAnswer<object>>;
}

const COLOR = { green: "var(--green)", grey: "var(--muted)", red: "var(--red)" };
const LOOK: Record<SignatureState, { label: string; tone: keyof typeof COLOR }> = {
  signed: { label: "signed", tone: "green" },
  unsigned: { label: "not signed", tone: "grey" },
  wrong: { label: "signature wrong", tone: "red" },
  unknown: { label: "not checked", tone: "grey" },
};

const words = (e: unknown) => (e instanceof Error ? e.message : String(e));

export default function SignatureChip({ api }: { api: SignatureChipApi }) {
  const [seen, setSeen] = useState<Signature | null>(null);
  const [open, setOpen] = useState(false);
  const [hidden, setHidden] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const take = useCallback((r: SignatureAnswer) => {
    if (r.ok) {
      setSeen(r);
      setError("");
    } else if (r.code === "unsupported") setHidden(true);
    else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
  }, []);

  useEffect(() => {
    let alive = true;
    setSeen(null);
    setHidden(false);
    setError("");
    api.check().then(
      (r) => alive && take(r),
      (e: unknown) => alive && setError(words(e)),
    );
    return () => void (alive = false);
  }, [api, take]);

  /** Change the rule (or nothing), then look again: the rule decides the colour. */
  async function change(rule?: () => Promise<SandboxAnswer<object>>) {
    setBusy(true);
    try {
      const done = await rule?.();
      if (done && !done.ok) setError(done.fix ? `${done.error} ${done.fix}` : done.error);
      else take(await api.check());
    } catch (e) {
      setError(words(e));
    } finally {
      setBusy(false);
    }
  }

  if (hidden) return null;
  const state = seen?.state ?? "unknown";
  const { label, tone } = LOOK[state];
  return (
    <>
      <button type="button" className={styles.badge} data-tone={tone} style={{ color: COLOR[tone], border: 0, cursor: "pointer" }} aria-expanded={open} title={seen?.identity ?? seen?.why} onClick={() => setOpen(!open)}>
        {label}
      </button>
      {open && (
        <div role="group" aria-label="Signature" className={styles.card}>
          {seen && (
            <dl className={styles.facts}>
              {seen.signers.map((s) => (
                <div key={`${s.identity} ${s.issuer}`} style={{ display: "contents" }}>
                  <dt>Signed by</dt>
                  <dd>{s.identity}</dd>
                  <dt>Confirmed by</dt>
                  <dd>{s.issuer}</dd>
                </div>
              ))}
              {seen.expected && (
                <>
                  <dt>Expected</dt>
                  <dd>{seen.expected.identity}</dd>
                </>
              )}
              {seen.digest && (
                <>
                  <dt>Digest</dt>
                  <dd>{seen.digest}</dd>
                </>
              )}
            </dl>
          )}
          {seen?.why && <p className={styles.muted}>{seen.why}</p>}
          {!seen && !error && <p className={styles.muted}>Checking the signature…</p>}
          {error && <p role="alert" className={styles.warn}>{error}</p>}
          <div className={styles.actions}>
            {seen && state === "signed" && !seen.expected && seen.signers.map((s) => (
              <button key={`${s.identity} ${s.issuer}`} type="button" disabled={busy} title={`This project's containers then run this image, and its builds start from it, only when ${s.identity} signed it.`} onClick={() => void change(() => api.expect(s.identity))}>
                {seen.signers.length > 1 ? `Expect ${s.identity}` : "Expect this signer"}
              </button>
            ))}
            {seen?.expected && (
              <button type="button" disabled={busy} onClick={() => void change(() => api.forget())}>
                Accept any signer
              </button>
            )}
            {state === "unknown" && (seen || error) && (
              <button type="button" disabled={busy} onClick={() => void change()}>
                Check again
              </button>
            )}
          </div>
        </div>
      )}
    </>
  );
}

// The languages programs in a sandbox can use: installed versions, their size and who uses them.
import { useCallback, useEffect, useRef, useState } from "react";
import type { SandboxAnswer, SandboxTerms } from "../../types/panel";
import TermsAsk from "./TermsAsk";
import styles from "./RuntimesCard.module.css";

export interface RuntimeVersion {
  version: string;
  bytes: number;
  /** False: a newer build replaced it; it goes by itself 30 days after its last use. */
  current: boolean;
  /** The version Update brings; null = nothing newer. */
  update: string | null;
  used_by: { chat: string; title: string }[];
}

export interface RuntimeLanguage {
  language: string;
  title: string;
  versions: RuntimeVersion[];
  /** Versions that can be added, the usual one first. */
  offered: string[];
  /** Set when there is no build for this PC: the container image to run instead. */
  image: string | null;
}

export interface RuntimesList {
  items: RuntimeLanguage[];
  total_bytes: number;
  /** Downloads started here; `error` null = still running. */
  adding: { language: string; version: string; error: string | null }[];
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface RuntimesCardApi {
  list(): Promise<SandboxAnswer<RuntimesList>>;
  /** Answers at once; `list` says when the download is done. Refused with `terms` until the person agreed. */
  add(language: string, version: string): Promise<SandboxAnswer<object>>;
  update(language: string, version: string): Promise<SandboxAnswer<object>>;
  remove(language: string, version: string): Promise<SandboxAnswer<object>>;
  /** The person's yes to the publisher's terms of this language. */
  agree(language: string): Promise<SandboxAnswer<object>>;
}

const size = (bytes: number) => {
  const mb = bytes / (1024 * 1024);
  return mb >= 1024 ? `${(mb / 1024).toFixed(1)} GB` : `${Math.round(mb)} MB`;
};
const said = (r: { error: string; fix?: string }) => (r.fix ? `${r.error} ${r.fix}` : r.error);
const failed = (e: unknown) => ({ ok: false as const, error: e instanceof Error ? e.message : String(e), fix: undefined, terms: undefined });

export default function RuntimesCard({ api, pollMs = 2000 }: { api: RuntimesCardApi; /** How often a running download is looked at, ms. */ pollMs?: number }) {
  const [found, setFound] = useState<RuntimesList | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  /** Terms to agree to first, and the call to make after the yes. */
  const [ask, setAsk] = useState<{ terms: SandboxTerms; from: Element | null; yes(): void } | null>(null);
  const alive = useRef(true);

  const load = useCallback(async () => {
    const r = await api.list().catch(failed);
    if (!alive.current) return;
    if (r.ok) setFound(r);
    else setError(said(r));
  }, [api]);

  useEffect(() => {
    alive.current = true;
    void load();
    return () => void (alive.current = false);
  }, [load]);

  // `found` changes with every answer, so each look starts the next one while a download runs.
  const running = found?.adding.some((a) => a.error === null) ?? false;
  useEffect(() => {
    if (!running) return;
    const timer = setTimeout(() => void load(), pollMs);
    return () => clearTimeout(timer);
  }, [running, found, load, pollMs]);

  const retry = () => {
    setError("");
    void load();
  };

  async function act(language: string, call: () => Promise<SandboxAnswer<object>>) {
    const from = document.activeElement; // the button, before `busy` turns it off
    setBusy(true);
    setError("");
    setAsk(null);
    const r = await call().catch(failed);
    if (!alive.current) return;
    if (!r.ok && r.terms) {
      const agreed = async () => {
        const yes = await api.agree(language);
        return yes.ok ? call() : yes;
      };
      setAsk({ terms: r.terms, from, yes: () => void act(language, agreed) });
    } else if (!r.ok) setError(said(r));
    await load();
    if (alive.current) setBusy(false);
  }

  return (
    <section className={styles.card} aria-label="Languages">
      <header className={styles.head}>
        <h3>Languages</h3>
        {found && <span className={styles.muted}>{size(found.total_bytes)} on this PC</span>}
      </header>
      <p className={styles.muted}>
        For programs that run in a sandbox without a container. A sandbox gets the version its project asks for. A replaced version goes by itself 30 days after its last use.
      </p>
      {error && (
        <p role="alert">
          {error}
          {!found && (
            <>
              {" "}
              <button type="button" onClick={retry}>
                Retry
              </button>
            </>
          )}
        </p>
      )}
      {ask && <TermsAsk terms={ask.terms} from={ask.from} onAgree={ask.yes} onCancel={() => setAsk(null)} />}
      {!found && !error && <p role="status" className={styles.muted}>Looking for languages…</p>}
      <ul className={styles.list}>
        {found?.items.map((item) => (
          <LanguageRow key={item.language} item={item} adding={found.adding.filter((a) => a.language === item.language)} busy={busy} api={api} act={act} />
        ))}
      </ul>
    </section>
  );
}

interface RowProps {
  item: RuntimeLanguage;
  adding: RuntimesList["adding"];
  busy: boolean;
  api: RuntimesCardApi;
  act: (language: string, call: () => Promise<SandboxAnswer<object>>) => Promise<void>;
}

function LanguageRow({ item, adding, busy, api, act }: RowProps) {
  const [picked, setPicked] = useState("");
  const running = adding.filter((a) => a.error === null).map((a) => a.version);
  const offered = item.offered.filter((v) => !running.includes(v));
  const version = offered.includes(picked) ? picked : (offered[0] ?? "");

  return (
    <li className={styles.language} aria-label={item.title}>
      <span className={styles.name}>{item.title}</span>
      <div className={styles.versions}>
        {item.versions.map((v) => {
          const name = `${item.title} ${v.version}`;
          const users = v.used_by.map((u) => u.title).join(", ");
          return (
            <div key={v.version} className={styles.row}>
              <span>
                {v.version} · {size(v.bytes)}
              </span>
              {users && <span className={styles.chip}>in use by {users}</span>}
              {!v.current && <span className={styles.chip}>replaced</span>}
              {v.update && (
                <button
                  type="button"
                  disabled={busy || running.includes(v.update)}
                  aria-label={`Update ${name} to ${v.update}`}
                  onClick={() => void act(item.language, () => api.update(item.language, v.version))}
                >
                  Update to {v.update}
                </button>
              )}
              <button
                type="button"
                disabled={busy || users !== ""}
                title={users ? `In use by ${users}` : undefined}
                aria-label={`Remove ${name}`}
                onClick={() => void act(item.language, () => api.remove(item.language, v.version))}
              >
                Remove
              </button>
            </div>
          );
        })}
        {adding.map((a) => (
          <p key={a.version} role={a.error === null ? "status" : "alert"} className={styles.muted}>
            {a.error === null ? `Downloading ${item.title} ${a.version}…` : `${item.title} ${a.version} was not added: ${a.error}`}
          </p>
        ))}
        {item.image && (
          <p className={styles.muted}>
            Only in a container here: <code>{item.image}</code>
          </p>
        )}
        {version && (
          <div className={styles.row}>
            <select aria-label={`${item.title} version to add`} value={version} onChange={(e) => setPicked(e.target.value)}>
              {offered.map((v) => (
                <option key={v}>{v}</option>
              ))}
            </select>
            <button type="button" disabled={busy} aria-label={`Add ${item.title}`} onClick={() => void act(item.language, () => api.add(item.language, version))}>
              Add
            </button>
          </div>
        )}
      </div>
    </li>
  );
}

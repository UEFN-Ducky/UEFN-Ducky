// Docker Hub search beside the image field. It runs in Ducky's Linux VM and never wakes it: a
// stopped VM is said, with Start. Descriptions are other people's text and stay plain text.
import { useEffect, useRef, useState } from "react";
import type { SandboxAnswer, SandboxRefusal } from "../../types/panel";
import styles from "./RunOptions.module.css";

/** One row of sandbox/hub_search.rs: `postgres` is an official image, `bitnami/redis` isn't. */
export interface HubRow {
  name: string;
  description: string;
  stars: number;
  official: boolean;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface HubSearchApi {
  sandbox_image_search?(query: string): Promise<SandboxAnswer<{ rows: HubRow[] }>>;
  sandbox_vm_start?(): Promise<{ ok: boolean; code?: string; error?: string; fix?: string }>;
}

export interface HubSearchProps {
  api: HubSearchApi;
  /** The picked image's full reference, e.g. docker.io/library/postgres. */
  onPick(ref: string): void;
}

/** A row's full name: an image without a publisher is one of Docker's own (`library`). */
export const hubRef = (name: string): string => `docker.io/${name.includes("/") ? name : `library/${name}`}`;

export const formatStars = (n: number): string => (n >= 1000 ? `${(n / 1000).toFixed(n >= 10_000 ? 0 : 1)}k` : String(n));

const failed = (e: unknown): SandboxRefusal => ({ ok: false, code: "invalid", error: (e as Error)?.message || "Ducky-Backend is not answering." });

export default function HubSearch({ api, onPick }: HubSearchProps) {
  const [query, setQuery] = useState("");
  const [rows, setRows] = useState<HubRow[] | null>(null);
  const [refusal, setRefusal] = useState<SandboxRefusal | null>(null);
  /** The VM is still on its way: no fault, the search is asked again a little later. */
  const [coming, setComing] = useState("");
  const [busy, setBusy] = useState<"" | "search" | "start">("");
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);
  const { sandbox_image_search: ask, sandbox_vm_start: start } = api;
  if (!ask) return null;

  const search = async () => {
    setBusy("search");
    setRefusal(null);
    setComing("");
    const reply = await ask(query.trim()).catch(failed);
    if (!alive.current) return;
    setBusy("");
    setRows(reply.ok ? reply.rows : null);
    if (!reply.ok) setRefusal(reply);
  };

  const startVm = async () => {
    if (!start) return;
    setBusy("start");
    const reply = await start().catch(failed);
    if (!alive.current) return;
    setBusy("");
    if (reply.ok) void search();
    else if (reply.code === "setting_up") {
      setRefusal(null);
      setComing(reply.error ?? "");
    } else setRefusal({ ok: false, code: "disconnected", error: reply.error ?? "The Linux VM did not start.", fix: reply.fix });
  };

  return (
    <div className={styles.search}>
      <form
        role="search"
        onSubmit={(e) => {
          e.preventDefault();
          if (query.trim() && !busy) void search();
        }}
      >
        <label>
          Search Docker Hub
          <input type="search" value={query} onChange={(e) => setQuery(e.target.value)} placeholder="postgres" spellCheck={false} />
        </label>
        <button type="submit" disabled={!!busy || !query.trim()}>
          Search
        </button>
      </form>
      {busy && (
        <p role="status" className={styles.help}>
          {busy === "start" ? "Starting the Linux VM…" : "Searching…"}
        </p>
      )}
      {coming && !busy && (
        <p role="status" className={styles.help}>
          {coming}
        </p>
      )}
      {refusal && (
        <div className={styles.row}>
          <span role="alert" className={styles.error}>
            {refusal.error} {refusal.fix}
          </span>
          {refusal.code === "disconnected" && start && (
            <button type="button" disabled={!!busy} onClick={() => void startVm()}>
              Start the VM
            </button>
          )}
        </div>
      )}
      {rows?.length === 0 && (
        <p role="status" className={styles.help}>
          Nothing found on Docker Hub.
        </p>
      )}
      {!!rows?.length && (
        <ul className={styles.found} aria-label="Images on Docker Hub">
          {rows.map((row) => (
            <li key={row.name}>
              <button
                type="button"
                onClick={() => {
                  setRows(null);
                  onPick(hubRef(row.name));
                }}
              >
                <strong>{row.name}</strong>
                {row.official && <span className={styles.official}>Official</span>}
                <span className={styles.help} title={`${row.stars} stars`}>
                  ★ {formatStars(row.stars)}
                </span>
                {row.description && <span className={styles.about}>{row.description}</span>}
              </button>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

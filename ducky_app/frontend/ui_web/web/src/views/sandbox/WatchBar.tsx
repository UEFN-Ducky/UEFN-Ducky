// Watch mode of the chat's started projects: a switch where the compose file has watch rules,
// the last five actions with their result, and an example to copy where it has none.
import { useCallback, useEffect, useState } from "react";
import type { SandboxAnswer } from "../../types/panel";
import { copyTextOrThrow } from "../../utils/copyText";
import { setVisibleInterval } from "../../utils/visibleInterval";
import styles from "./ComposeProject.module.css";

export type WatchAction = "sync" | "restart" | "sync+restart" | "sync+exec" | "rebuild";

export interface WatchRule {
  service: string;
  action: WatchAction;
  /** From the sandbox folder: `work/web`. */
  path: string;
  target: string;
}

export interface WatchEvent {
  /** Milliseconds since 1970. */
  at: number;
  service: string;
  action: WatchAction;
  /** The first few files; `count` has them all. */
  files: string[];
  count: number;
  ok: boolean;
  error: string;
}

export interface WatchProject {
  project: string;
  on: boolean;
  rules: WatchRule[];
  /** Newest first. */
  actions: WatchEvent[];
  /** Why a folder can't be followed right now; "" when all is well. */
  problem: string;
}

export type WatchAnswer = SandboxAnswer<{ projects: WatchProject[] }>;

/** The calls this component makes; its adapter stands in sandboxApi.ts. It is bound to the
 * chat: `sandbox_watch(project, on, chat_id)`, where `on` null only reads. */
export interface WatchBarApi {
  /** Every started project of the chat: `sandbox_watch("", null, chat)`. */
  status(): Promise<WatchAnswer>;
  /** Answers that one project: `sandbox_watch(project, on, chat)`. */
  set(project: string, on: boolean): Promise<WatchAnswer>;
}

const SHOWN = 5;
const ON_MS = 2_000;
const OFF_MS = 10_000;
const EXAMPLE = `services:
  web:
    build: ./web
    develop:
      watch:
        - action: sync
          path: ./web
          target: /src/web
          ignore:
            - node_modules/
        - action: rebuild
          path: ./web/package.json`;

const DONE: Record<WatchAction, string> = {
  sync: "synced",
  restart: "restarted for",
  "sync+restart": "synced and restarted for",
  "sync+exec": "synced and ran its command for",
  rebuild: "rebuilt for",
};

function ago(at: number, now: number): string {
  const s = Math.max(0, Math.round((now - at) / 1000));
  if (s < 60) return `${s} s ago`;
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  return `${Math.floor(s / 3600)} h ago`;
}

function fileNames(e: WatchEvent): string {
  const first = (e.files[0] ?? "").split("/").pop() ?? "";
  return e.count > 1 ? `${first} and ${e.count - 1} more` : first;
}

const ruleText = (r: WatchRule) => (r.target ? `${r.action} ${r.path} to ${r.target}` : `${r.action} on ${r.path}`);

export interface WatchBarProps {
  api: WatchBarApi;
  /** Changes when a project was started or changed. */
  refresh?: number;
  /** The names of the chat's started projects, at each look. Keep it one function: the look is keyed on it. */
  onProjects?(names: string[]): void;
}

export default function WatchBar({ api, refresh = 0, onProjects }: WatchBarProps) {
  const [projects, setProjects] = useState<WatchProject[]>([]);
  const [hidden, setHidden] = useState(false);
  const [busy, setBusy] = useState("");
  const [error, setError] = useState("");
  const [copied, setCopied] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  const anyOn = projects.some((p) => p.on);

  const read = useCallback(async () => {
    try {
      const r = await api.status();
      if (r.ok) {
        setProjects(r.projects);
        onProjects?.(r.projects.map((p) => p.project));
      } else if (r.code === "unsupported") setHidden(true);
      setNow(Date.now());
    } catch {
      // The next look asks again; what is shown stays.
    }
  }, [api, onProjects]);

  useEffect(() => void read(), [read, refresh]);
  useEffect(() => (hidden ? undefined : setVisibleInterval(() => void read(), anyOn ? ON_MS : OFF_MS)), [read, anyOn, hidden]);

  async function flip(p: WatchProject) {
    setBusy(p.project);
    setError("");
    try {
      const r = await api.set(p.project, !p.on);
      if (r.ok) setProjects((all) => all.map((old) => r.projects.find((one) => one.project === old.project) ?? old));
      else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy("");
    }
  }

  if (hidden || projects.length === 0) return null;
  const without = projects.filter((p) => p.rules.length === 0);
  return (
    <section aria-label="Watch" className={styles.section}>
      <h3>Watch</h3>
      {projects.filter((p) => p.rules.length > 0).map((p) => (
        <div key={p.project} data-testid={`watch-${p.project}`}>
          <label className={styles.row}>
            <input type="checkbox" role="switch" aria-label={`Watch ${p.project}`} checked={p.on} disabled={busy === p.project} onChange={() => void flip(p)} />
            {p.project}: a saved file reaches its service on its own
          </label>
          <ul aria-label={`Watch rules of ${p.project}`} className={styles.note}>
            {p.rules.map((r, i) => (
              <li key={i}>
                {r.service}: {ruleText(r)}
              </li>
            ))}
          </ul>
          {p.problem && <p role="alert" className={styles.warn}>{p.problem}</p>}
          {p.on && p.actions.length === 0 && <p className={styles.note}>Nothing saved yet.</p>}
          {p.actions.length > 0 && (
            <ol aria-label={`Last actions of ${p.project}`} className={styles.order}>
              {p.actions.slice(0, SHOWN).map((e) => (
                <li key={`${e.at}:${e.service}:${e.action}`} className={e.ok ? undefined : styles.error}>
                  {e.ok ? `${e.service} · ${DONE[e.action]} ${fileNames(e)} · ${ago(e.at, now)}` : `${e.service} · ${e.action} of ${fileNames(e)} failed · ${ago(e.at, now)}: ${e.error}`}
                </li>
              ))}
            </ol>
          )}
        </div>
      ))}
      {without.map((p) => p.problem && <p key={p.project} role="alert" className={styles.warn}>{p.project}: {p.problem}</p>)}
      {without.length > 0 && (
        <details>
          <summary>{without.map((p) => p.project).join(", ")}: no watch rules yet. Add some to the compose file, then start the project again.</summary>
          <pre>{EXAMPLE}</pre>
          <button
            type="button"
            onClick={() => void copyTextOrThrow(EXAMPLE).then(() => setCopied(true), () => setError("The example wasn't copied. Select it and copy it by hand."))}
          >
            {copied ? "Copied" : "Copy the example"}
          </button>
        </details>
      )}
      {error && <p role="alert" className={styles.error}>{error}</p>}
    </section>
  );
}

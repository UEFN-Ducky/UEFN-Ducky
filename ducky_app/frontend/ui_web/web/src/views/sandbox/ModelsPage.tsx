// Models page of the Sandbox tab: local AI models from Hugging Face. Each card has the
// model's size, license, state and memory; a repository's files show whether they fit before
// anything is downloaded. Programs use the address and key at the top. Models of an Ollama
// that runs on this PC are listed too: Ducky uses them and never manages them.
import { useCallback, useEffect, useMemo, useState, type FormEvent } from "react";
import { Icons } from "../../icons/Icons";
import type { SandboxAnswer, SandboxModel, SandboxTerms } from "../../types/panel";
import { copyText } from "../../utils/copyText";
import { formatMb } from "../../utils/format";
import { setVisibleInterval } from "../../utils/visibleInterval";
import { ConfirmBox, errorText } from "./EngineBar";
import GpuCard, { type GpuCardApi, type GpuReply } from "./GpuCard";
import { plainName } from "./plainName";
import TermsAsk from "./TermsAsk";
import styles from "./ModelsPage.module.css";

/** The calls this component makes; its adapter stands in sandboxApi.ts (`systemApi`). */
export interface ModelsPageApi {
  models<T = unknown>(action: string, args?: Record<string, unknown> | null): Promise<T>;
  /** Absent = no GPU switch for the models. */
  gpu?<T = unknown>(action: string, chatId?: string, project?: string): Promise<T>;
}

/** The project Ducky's own models count as (sandbox/models.rs `GPU_PROJECT`); it has no chat. */
const GPU_PROJECT = "ducky-models";

/** A row of `sandbox_models("list")` (sandbox/models.rs). */
export interface ModelRow extends SandboxModel {
  source: "ducky" | "ollama";
  repo?: string;
  file?: string;
  /** Tokens it starts with, and the most the file allows (0 = the file doesn't say). */
  context?: number;
  max_context?: number;
  needs_mb?: number;
  done_bytes?: number;
  /** Running: seconds until it stops if nobody asks it. */
  stops_in_s?: number;
  error?: string | null;
}

export interface ModelLink {
  chat_id: string;
  project: string;
}

/** A project the person can link: `title` is its chat's. */
export interface ModelProject extends ModelLink {
  title?: string;
}

interface Listing {
  models: ModelRow[];
  address: string;
  key: string;
  budget_mb: number;
  links: ModelLink[];
}

interface RepoFile {
  file: string;
  size_mb: number;
  needs_mb: number;
  /** Why it can't start on this PC's budget; null = it fits. */
  why_not: string | null;
}

interface Repo {
  repo: string;
  license: string;
  files: RepoFile[];
}

const MB = 1024 * 1024;
const gb = (mb: number) => String(Math.round((mb / 1024) * 10) / 10);
const linkKey = (l: ModelLink) => `${l.chat_id}\n${l.project}`;

/** 'running · 2.3 of 8 GB · stops in 10 min' */
export function stateText(m: ModelRow, budgetMb: number): string {
  if (m.source === "ollama") return "from your Ollama";
  switch (m.state) {
    case "downloading":
      return `downloading · ${formatMb((m.done_bytes ?? 0) / MB)} of ${formatMb(m.size_bytes / MB)}`;
    case "starting":
      return "starting…";
    case "running":
      return [
        "running",
        m.memory_mb != null ? `${gb(m.memory_mb)} of ${gb(budgetMb)} GB` : "",
        m.stops_in_s != null ? `stops in ${Math.max(1, Math.ceil(m.stops_in_s / 60))} min` : "",
      ]
        .filter(Boolean)
        .join(" · ");
    default:
      return m.state;
  }
}

/** A key as shown before 'Show': its start only. */
export const maskKey = (key: string) => `${key.slice(0, 3)}${"•".repeat(12)}`;

interface Props {
  api: ModelsPageApi;
  /** Projects offered under 'Linked projects'. */
  projects?: readonly ModelProject[];
  pollMs?: number;
  copy?: (text: string) => Promise<unknown>;
}

export default function ModelsPage({ api, projects = [], pollMs = 5000, copy = copyText }: Props) {
  const [list, setList] = useState<Listing | null>(null);
  const [problem, setProblem] = useState("");
  /** Why the list couldn't be read; the next good answer clears it. */
  const [listProblem, setListProblem] = useState("");
  const [shown, setShown] = useState(false);
  const [copied, setCopied] = useState("");
  const [repoName, setRepoName] = useState("");
  const [repo, setRepo] = useState<Repo | null>(null);
  const [looking, setLooking] = useState(false);
  const [removing, setRemoving] = useState<ModelRow | null>(null);
  const [toLink, setToLink] = useState("");
  /** Terms to agree to first, and the change to make after the yes. */
  const [ask, setAsk] = useState<{ terms: SandboxTerms; from: Element | null; yes(): Promise<void> } | null>(null);

  // The same object between renders: the card looks again whenever it changes.
  const gpuApi = useMemo<GpuCardApi | null>(() => {
    const gpu = api.gpu;
    if (!gpu) return null;
    return {
      project: "Ducky's models",
      look: () => gpu<GpuReply>("look", "", GPU_PROJECT),
      set: (on) => gpu<GpuReply>(on ? "on" : "off", "", GPU_PROJECT),
    };
  }, [api]);

  const load = useCallback(async () => {
    try {
      const r = await api.models<SandboxAnswer<Listing>>("list");
      if (r.ok) {
        setList(r);
        setListProblem("");
      } else setListProblem(errorText(r));
    } catch (e) {
      setListProblem(errorText(e));
    }
  }, [api]);

  // Closer looks while something is on its way.
  const moving = !!list?.models.some((m) => m.state === "downloading" || m.state === "starting");
  useEffect(() => {
    void load();
    return setVisibleInterval(() => void load(), moving ? Math.min(pollMs, 1500) : pollMs);
  }, [load, moving, pollMs]);

  /** One change, then the list again; a refusal is shown. Answers whether it went through. */
  const run = async (action: string, args: Record<string, unknown>): Promise<boolean> => {
    const from = document.activeElement;
    setProblem("");
    setAsk(null);
    try {
      const r = await api.models<SandboxAnswer<object>>(action, args);
      if (!r.ok && r.terms) {
        const yes = async () => {
          if (await run("agree", {})) await run(action, args);
        };
        setAsk({ terms: r.terms, from, yes });
      } else if (!r.ok) setProblem(errorText(r));
      await load();
      return r.ok;
    } catch (e) {
      setProblem(errorText(e));
      return false;
    }
  };

  const look = async (e: FormEvent) => {
    e.preventDefault();
    setProblem("");
    setRepo(null);
    setLooking(true);
    try {
      const r = await api.models<SandboxAnswer<Repo>>("look", { repo: repoName.trim() });
      if (r.ok) setRepo(r);
      else setProblem(errorText(r));
    } catch (err) {
      setProblem(errorText(err));
    } finally {
      setLooking(false);
    }
  };

  const copyIt = async (what: string, text: string) => {
    if ((await copy(text)) !== false) setCopied(what);
  };

  const models = list?.models ?? [];
  const links = list?.links ?? [];
  const has = (file: string) => models.some((m) => m.id === `${repo?.repo}/${file}` && m.state !== "failed");
  const free = projects.filter((p) => !links.some((l) => linkKey(l) === linkKey(p)));

  return (
    <div className={styles.page}>
      {problem && problem !== listProblem && (
        <p role="alert" className={styles.error}>
          {problem}
        </p>
      )}
      {listProblem && (
        <p role="alert" className={styles.error}>
          {listProblem}{" "}
          <button type="button" onClick={() => void load()}>
            Retry
          </button>
        </p>
      )}

      <section aria-label="Address" className={styles.card}>
        <h3>Address</h3>
        <p className={styles.muted}>Programs on this PC use it like OpenAI's API. Every call needs the key.</p>
        {list ? (
          <dl className={styles.facts}>
            <dt>Address</dt>
            <dd>
              <code>{list.address}</code>
              <button type="button" aria-label="Copy the address" onClick={() => void copyIt("address", list.address)}>
                {copied === "address" ? "Copied" : "Copy"}
              </button>
            </dd>
            <dt>Key</dt>
            <dd>
              <code data-testid="models-key">{shown ? list.key : maskKey(list.key)}</code>
              <button type="button" aria-label={shown ? "Hide the key" : "Show the key"} onClick={() => setShown(!shown)}>
                {shown ? "Hide" : "Show"}
              </button>
              <button type="button" aria-label="Copy the key" onClick={() => void copyIt("key", list.key)}>
                {copied === "key" ? "Copied" : "Copy"}
              </button>
            </dd>
          </dl>
        ) : (
          !listProblem && <p role="status" className={styles.muted}>Loading…</p>
        )}
      </section>

      <section aria-label="Models" className={styles.list}>
        <h3>Models</h3>
        {list && models.length === 0 && <p className={styles.muted}>No models yet. Add one from Hugging Face below.</p>}
        {models.map((m) => (
          <ModelCard key={m.id} model={m} budgetMb={list?.budget_mb ?? 0} api={api} run={run} onRemove={() => setRemoving(m)} />
        ))}
      </section>

      {gpuApi && <GpuCard api={gpuApi} said={listProblem} />}

      {ask && <TermsAsk terms={ask.terms} from={ask.from} onAgree={() => void ask.yes()} onCancel={() => setAsk(null)} />}

      {removing && (
        <ConfirmBox
          title={`Delete ${removing.name}?`}
          confirmLabel="Delete"
          onCancel={() => setRemoving(null)}
          onConfirm={() => {
            setRemoving(null);
            void run("remove", { id: removing.id });
          }}
        >
          This frees {formatMb(removing.size_bytes / MB)} in the sandbox VM. To use the model again, download it again.
        </ConfirmBox>
      )}

      <section aria-label="Add a model" className={styles.card}>
        <h3>Add a model</h3>
        <form className={styles.row} onSubmit={(e) => void look(e)}>
          <input
            aria-label="Hugging Face repository"
            placeholder="owner/name of a Hugging Face repository with GGUF files"
            value={repoName}
            onChange={(e) => setRepoName(e.target.value)}
          />
          <button type="submit" disabled={looking || !repoName.trim()}>
            {looking ? "Looking…" : "Show files"}
          </button>
        </form>
        {repo && (
          <>
            <p className={styles.muted}>
              {repo.repo} · license: {repo.license}
            </p>
            <ul className={styles.files}>
              {repo.files.map((f) => (
                <li key={f.file} data-fits={String(!f.why_not)}>
                  <span className={styles.name}>{f.file}</span>
                  <span className={styles.muted}>{formatMb(f.size_mb)}</span>
                  <span className={`${styles.badge} ${f.why_not ? styles.risk : styles.safe}`}>{f.why_not ?? `Fits: needs ${gb(f.needs_mb)} GB`}</span>
                  <button type="button" disabled={has(f.file)} aria-label={`Download ${f.file}`} onClick={() => void run("download", { repo: repo.repo, file: f.file })}>
                    {has(f.file) ? "Added" : f.why_not ? "Download anyway" : "Download"}
                  </button>
                </li>
              ))}
            </ul>
          </>
        )}
      </section>

      {list && (links.length > 0 || projects.length > 0) && (
        <section aria-label="Linked projects" className={styles.card}>
          <h3>Linked projects</h3>
          <p className={styles.muted}>
            Only the containers of a linked project reach the models, at <code>http://ducky-models:8080/v1</code> with a key of their own.
          </p>
          <ul className={styles.files}>
            {links.map((l) => (
              <li key={linkKey(l)}>
                <span className={styles.name} title={l.project}>{plainName(l.project, l.chat_id)}</span>
                <span className={styles.muted}>{projects.find((p) => linkKey(p) === linkKey(l))?.title}</span>
                <button type="button" aria-label={`Unlink ${plainName(l.project, l.chat_id)}`} onClick={() => void run("unlink", { chat_id: l.chat_id, project: l.project })}>
                  Unlink
                </button>
              </li>
            ))}
          </ul>
          {free.length > 0 && (
            <div className={styles.row}>
              <select aria-label="Project to link" value={toLink} onChange={(e) => setToLink(e.target.value)}>
                <option value="">Choose a project…</option>
                {free.map((p) => (
                  <option key={linkKey(p)} value={linkKey(p)}>
                    {p.title ? `${plainName(p.project, p.chat_id)} (${p.title})` : plainName(p.project, p.chat_id)}
                  </option>
                ))}
              </select>
              <button
                type="button"
                disabled={!free.some((p) => linkKey(p) === toLink)}
                onClick={() => {
                  const p = free.find((x) => linkKey(x) === toLink);
                  setToLink("");
                  if (p) void run("link", { chat_id: p.chat_id, project: p.project });
                }}
              >
                Link
              </button>
            </div>
          )}
        </section>
      )}
    </div>
  );
}

interface CardProps {
  model: ModelRow;
  budgetMb: number;
  api: ModelsPageApi;
  run(action: string, args: Record<string, unknown>): Promise<boolean>;
  onRemove(): void;
}

function ModelCard({ model: m, budgetMb, api, run, onRemove }: CardProps) {
  const [context, setContext] = useState("");
  const [line, setLine] = useState("");
  const [answer, setAnswer] = useState("");
  const [asking, setAsking] = useState(false);
  const own = m.source !== "ollama";
  const percent = m.state === "downloading" && m.size_bytes > 0 ? Math.min(100, ((m.done_bytes ?? 0) / m.size_bytes) * 100) : null;
  const full = m.state === "running" && m.memory_mb != null && budgetMb > 0 ? Math.min(1, m.memory_mb / budgetMb) : null;

  const tryIt = async (e: FormEvent) => {
    e.preventDefault();
    setAsking(true);
    setAnswer("");
    try {
      const r = await api.models<SandboxAnswer<{ text: string }>>("try", { id: m.id, text: line });
      setAnswer(r.ok ? r.text : errorText(r));
    } catch (err) {
      setAnswer(errorText(err));
    } finally {
      setAsking(false);
    }
  };

  return (
    <article className={styles.card} aria-label={m.name} data-state={m.state}>
      <div className={styles.head}>
        <Icons.Layers />
        <span className={styles.name}>{m.name}</span>
        {m.size_bytes > 0 && <span className={styles.badge}>{formatMb(m.size_bytes / MB)}</span>}
        {m.license && <span className={styles.badge}>{m.license}</span>}
        <span className={styles.state} data-testid="model-state">
          {stateText(m, budgetMb)}
        </span>
      </div>
      {m.repo && <p className={styles.muted}>{m.repo}</p>}
      {percent != null && <progress max={100} value={percent} aria-label={`Downloading ${m.name}`} />}
      {full != null && (
        <meter className={`sandbox-tab__meter${full >= 0.9 ? " is-high" : full >= 0.8 ? " is-warn" : ""}`} min={0} max={1} value={full} aria-label={`Memory of ${m.name}`} />
      )}
      {m.error && <p className={styles.error}>{m.error}</p>}
      {own && (
        <div className={styles.row}>
          {m.state === "downloading" && (
            <button type="button" onClick={() => void run("cancel", { id: m.id })}>
              Stop the download
            </button>
          )}
          {m.state === "stopped" && (
            <>
              <button type="button" onClick={() => void run("start", context ? { id: m.id, context: Number(context) } : { id: m.id })}>
                Start
              </button>
              <label className={styles.muted}>
                Context{" "}
                <input
                  type="number"
                  className={styles.number}
                  min={512}
                  max={m.max_context || undefined}
                  step={512}
                  placeholder={String(m.context ?? "")}
                  value={context}
                  onChange={(e) => setContext(e.target.value)}
                />{" "}
                tokens
              </label>
              {m.needs_mb != null && !context && <span className={styles.muted}>needs {gb(m.needs_mb)} GB</span>}
              <button type="button" className={styles.danger} onClick={onRemove}>
                Delete…
              </button>
            </>
          )}
          {m.state === "running" && (
            <button type="button" onClick={() => void run("stop", { id: m.id })}>
              Stop
            </button>
          )}
        </div>
      )}
      {m.state === "running" && (
        <form className={styles.row} onSubmit={(e) => void tryIt(e)}>
          <input aria-label={`Try ${m.name}`} placeholder="Try it: write one line" value={line} onChange={(e) => setLine(e.target.value)} />
          <button type="submit" disabled={asking || !line.trim()}>
            {asking ? "Answering…" : "Send"}
          </button>
        </form>
      )}
      {answer && (
        <p role="status" className={styles.answer}>
          {answer}
        </p>
      )}
    </article>
  );
}

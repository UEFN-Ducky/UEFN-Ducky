// Builds page (S8.39): start an image build, follow its stages, cache use and log, cancel it,
// and retry it with or without cache. History is shared: builds started in chat, through
// Compose or here all come back from sandbox_build_history. Walled code never talks to an
// engine; every call goes through the app's `BuildsApi`.
import { useCallback, useEffect, useMemo, useState, type FormEvent } from "react";
import type { SandboxLogLine, SandboxPage, SandboxRefusal, SandboxReply } from "../../types/panel";
import styles from "./BuildsPage.module.css";

export type BuildStatus = "queued" | "running" | "succeeded" | "failed" | "cancelled";
export type BuildSource = "chat" | "compose" | "tab";
export type CachePolicy = "normal" | "no_cache";

export interface BuildRequest {
  /** Folder inside the project (relative). */
  context: string;
  /** Dockerfile path inside the project (relative). */
  dockerfile: string;
  target?: string;
  /** '' = the engine's own platform. */
  platform?: string;
  tag: string;
  cache: CachePolicy;
  /** Job id this rebuilds, when it is a retry. */
  retry_of?: string;
}

export interface BuildStage {
  id: string;
  name: string;
  status: "queued" | "running" | "done" | "failed" | "cancelled";
  /** null/absent = the engine reported no cache data for this stage. */
  cached?: boolean | null;
  elapsed_s?: number | null;
  error?: string;
}

export interface BuildLogLine extends SandboxLogLine {
  /** Stage id the line belongs to. */
  stage?: string;
}

export interface BuildRecord {
  /** Job id; cancel and retry use it. */
  id: string;
  source: BuildSource;
  status: BuildStatus;
  request: BuildRequest;
  revision?: string | null;
  /** Unix seconds. */
  started: number;
  finished?: number | null;
  stages: BuildStage[];
  /** null/absent = no cache metadata. */
  cache?: { hits: number; misses: number } | null;
  /** The image this build produced. */
  image?: string | null;
  /** Bounded by the backend; `log_truncated` says older lines were dropped. */
  log: BuildLogLine[];
  log_truncated?: boolean;
  /** Inputs changed since this build (for retry); null = not tracked. */
  changed_inputs?: string[] | null;
}

/** What the page calls. The app maps these to the panel methods in BUILDS_PANEL_METHODS. */
export interface BuildsApi {
  history(signal: AbortSignal): Promise<SandboxReply<SandboxPage<BuildRecord>>>;
  start(request: BuildRequest, signal: AbortSignal): Promise<SandboxReply<{ build: BuildRecord }>>;
  cancel(jobId: string): Promise<SandboxReply<{ build: BuildRecord }>>;
  /** Live progress: calls onUpdate with each new record; resolves when the build ends,
   * rejects when the stream breaks. Absent = no live progress (refresh only). */
  watch?(jobId: string, onUpdate: (build: BuildRecord) => void, signal: AbortSignal): Promise<void>;
}

/** name -> parameters, in api_contract.json's format (registered there once Rust serves them). */
export const BUILDS_PANEL_METHODS = {
  sandbox_build_history: ["cursor=''", "limit=100"],
  sandbox_build_start: ["request"],
  sandbox_build_cancel: ["job_id"],
  sandbox_build_watch: ["job_id"],
} as const satisfies Record<string, readonly string[]>;

export const PLATFORMS = ["", "linux/amd64", "linux/arm64"] as const;
export const MAX_LOG_LINES = 500;
export const SELECTED_KEY = "ducky.sandbox.builds.selected";

const NAME = "[a-z0-9]+(?:(?:[._]|__|-+)[a-z0-9]+)*";
const TAG_RE = new RegExp(`^(?:[a-zA-Z0-9.-]+(?::\\d+)?/)?${NAME}(?:/${NAME})*(?::\\w[\\w.-]{0,127})?$`);

function ownedPath(p: string): boolean {
  return !/^([a-zA-Z]:|[\\/]|~)/.test(p) && !p.split(/[\\/]/).includes("..");
}

/** Field -> message; empty when the request may start. */
export function validateBuild(r: BuildRequest): Partial<Record<keyof BuildRequest, string>> {
  const e: Partial<Record<keyof BuildRequest, string>> = {};
  const context = r.context.trim();
  const dockerfile = r.dockerfile.trim();
  if (!context) e.context = "Choose a build context.";
  else if (!ownedPath(context)) e.context = "The context must be a folder inside this project.";
  if (!dockerfile) e.dockerfile = "Choose a Dockerfile.";
  else if (!ownedPath(dockerfile)) e.dockerfile = "The Dockerfile must be inside this project.";
  if (!TAG_RE.test(r.tag.trim())) e.tag = "Use a lowercase image tag like app:dev.";
  if (r.target && !/^[A-Za-z0-9_.-]+$/.test(r.target)) e.target = "A target is a stage name (letters, digits, . _ -).";
  if (r.platform && !(PLATFORMS as readonly string[]).includes(r.platform)) e.platform = "Unsupported platform.";
  return e;
}

/** The newest good image for this build's tag, from this build or one before it. */
export function lastGoodImage(builds: readonly BuildRecord[], build: BuildRecord): string | null {
  let best: BuildRecord | null = null;
  for (const b of builds) {
    if (b.status !== "succeeded" || !b.image || b.request.tag !== build.request.tag || b.started > build.started) continue;
    if (!best || b.started > best.started) best = b;
  }
  return best?.image ?? null;
}

export function formatElapsed(seconds: number | null | undefined): string {
  if (seconds == null || !Number.isFinite(seconds) || seconds < 0) return "unavailable";
  const s = Math.round(seconds);
  return s < 60 ? `${s}s` : `${Math.floor(s / 60)}m ${String(s % 60).padStart(2, "0")}s`;
}

const EMPTY_REQUEST: BuildRequest = { context: ".", dockerfile: "Dockerfile", target: "", platform: "", tag: "", cache: "normal" };
const DONE: readonly BuildStatus[] = ["succeeded", "failed", "cancelled"];

function upsert(list: readonly BuildRecord[], b: BuildRecord): BuildRecord[] {
  const i = list.findIndex((x) => x.id === b.id);
  if (i < 0) return [b, ...list];
  const next = list.slice();
  next[i] = b;
  return next;
}

function safeStorage(): Pick<Storage, "getItem" | "setItem"> | null {
  try {
    return typeof window !== "undefined" ? window.localStorage : null;
  } catch {
    return null;
  }
}

function Refusal({ r }: { r: SandboxRefusal }) {
  return (
    <div role="alert" className={styles.error}>
      {r.error}
      {r.fix && <span className={styles.fix}> {r.fix}</span>}
    </div>
  );
}

export interface BuildsPageProps {
  api: BuildsApi;
  /** Opens an image on the Images page; without it images show as text. */
  onOpenImage?(image: string): void;
  storage?: Pick<Storage, "getItem" | "setItem"> | null;
  narrow?: boolean;
  /** Unix seconds; tests pass a fixed clock. */
  now?: () => number;
}

type FormState = { retry: BuildRecord | null; draft: BuildRequest; tried: boolean; refusal: SandboxRefusal | null; busy: boolean };

export default function BuildsPage({ api, onOpenImage, storage = safeStorage(), narrow = false, now = () => Date.now() / 1000 }: BuildsPageProps) {
  const [builds, setBuilds] = useState<BuildRecord[]>([]);
  const [load, setLoad] = useState<"loading" | "ready" | "error">("loading");
  const [refusal, setRefusal] = useState<SandboxRefusal | null>(null);
  const [actionError, setActionError] = useState<SandboxRefusal | null>(null);
  const [selectedId, setSelectedId] = useState<string | null>(() => storage?.getItem(SELECTED_KEY) ?? null);
  const [status, setStatus] = useState<BuildStatus | "">("");
  const [query, setQuery] = useState("");
  const [stageFilter, setStageFilter] = useState<string | null>(null);
  const [logQuery, setLogQuery] = useState("");
  const [form, setForm] = useState<FormState | null>(null);
  const [streamLost, setStreamLost] = useState<Record<string, string>>({});
  const [cancelling, setCancelling] = useState<ReadonlySet<string>>(new Set());
  const [gen, setGen] = useState(0);

  useEffect(() => {
    const ac = new AbortController();
    api.history(ac.signal).then(
      (reply) => {
        if (!reply.ok) {
          setRefusal(reply);
          setLoad("error");
          return;
        }
        setRefusal(null);
        setBuilds(reply.items);
        setLoad("ready");
      },
      (e: Error) => {
        if (e.name === "AbortError") return;
        setRefusal({ ok: false, code: "disconnected", error: e.message || "Ducky-Backend is not answering." });
        setLoad("error");
      },
    );
    return () => ac.abort();
  }, [api, gen]);

  const runningKey = builds
    .filter((b) => !DONE.includes(b.status))
    .map((b) => b.id)
    .join("\n");
  useEffect(() => {
    if (!api.watch || !runningKey) return;
    const ac = new AbortController();
    for (const id of runningKey.split("\n")) {
      api.watch(id, (b) => setBuilds((list) => upsert(list, b)), ac.signal).catch((e: Error) => {
        if (e.name === "AbortError" || ac.signal.aborted) return;
        setStreamLost((m) => ({ ...m, [id]: e.message || "The progress stream stopped." }));
      });
    }
    return () => ac.abort();
  }, [api, runningKey, gen]);

  const select = useCallback(
    (id: string) => {
      setSelectedId(id);
      setStageFilter(null);
      setLogQuery("");
      setActionError(null);
      storage?.setItem(SELECTED_KEY, id);
    },
    [storage],
  );

  const shown = useMemo(() => {
    const q = query.trim().toLowerCase();
    return builds.filter(
      (b) =>
        (!status || b.status === status) &&
        (!q || [b.request.tag, b.request.context, b.revision ?? "", b.id, b.source].some((s) => s.toLowerCase().includes(q))),
    );
  }, [builds, status, query]);

  const selected = builds.find((b) => b.id === selectedId) ?? null;
  const failedStage = selected?.stages.find((s) => s.status === "failed") ?? null;
  // A failed build opens at its failed step.
  const activeStage = stageFilter ?? (selected?.status === "failed" ? failedStage?.id ?? null : null);

  const openForm = (retry: BuildRecord | null) =>
    setForm({
      retry,
      draft: retry ? { ...retry.request, retry_of: retry.id } : { ...EMPTY_REQUEST },
      tried: false,
      refusal: null,
      busy: false,
    });

  const submit = async (cache: CachePolicy) => {
    if (!form) return;
    const draft = { ...form.draft, cache, context: form.draft.context.trim(), dockerfile: form.draft.dockerfile.trim(), tag: form.draft.tag.trim() };
    if (Object.keys(validateBuild(draft)).length) {
      setForm({ ...form, tried: true });
      return;
    }
    setForm({ ...form, tried: true, busy: true, refusal: null });
    let reply: SandboxReply<{ build: BuildRecord }>;
    try {
      reply = await api.start(draft, new AbortController().signal);
    } catch (e) {
      reply = { ok: false, code: "disconnected", error: (e as Error).message || "Ducky-Backend is not answering." };
    }
    if (!reply.ok) {
      const r = reply;
      setForm((f) => f && { ...f, busy: false, refusal: r });
      return;
    }
    const build = reply.build;
    setBuilds((list) => upsert(list, build));
    setStreamLost((m) => {
      const { [build.id]: _, ...rest } = m;
      return rest;
    });
    select(build.id);
    setForm(null);
  };

  const cancel = async (id: string) => {
    setCancelling((s) => new Set(s).add(id));
    setActionError(null);
    try {
      const reply = await api.cancel(id);
      if (reply.ok) setBuilds((list) => upsert(list, reply.build));
      else setActionError(reply);
    } catch (e) {
      setActionError({ ok: false, code: "disconnected", error: (e as Error).message || "Ducky-Backend is not answering." });
    } finally {
      setCancelling((s) => {
        const n = new Set(s);
        n.delete(id);
        return n;
      });
    }
  };

  const reconnect = () => {
    setStreamLost({});
    setGen((g) => g + 1);
  };

  const image = (ref: string) =>
    onOpenImage ? (
      <button type="button" className={styles.link} onClick={() => onOpenImage(ref)}>
        {ref}
      </button>
    ) : (
      <code>{ref}</code>
    );

  const errors = form?.tried ? validateBuild(form.draft) : {};
  const setDraft = (patch: Partial<BuildRequest>) => setForm((f) => f && { ...f, draft: { ...f.draft, ...patch } });

  let logLines: BuildLogLine[] = [];
  let logCut = false;
  if (selected) {
    const q = logQuery.trim().toLowerCase();
    const all = selected.log.filter((l) => (!activeStage || l.stage === activeStage) && (!q || l.text.toLowerCase().includes(q)));
    logCut = all.length > MAX_LOG_LINES;
    logLines = logCut ? all.slice(-MAX_LOG_LINES) : all;
  }

  const lastGood = selected && selected.status !== "succeeded" ? lastGoodImage(builds, selected) : null;
  const elapsed = selected ? (selected.finished ?? (DONE.includes(selected.status) ? null : now())) : null;

  return (
    <div className={`${styles.page}${narrow ? ` ${styles.narrow}` : ""}`} data-narrow={String(narrow)}>
      <div className={styles.toolbar} role="toolbar" aria-label="Builds">
        <button type="button" onClick={() => openForm(null)}>
          New build
        </button>
        <select aria-label="Status filter" value={status} onChange={(e) => setStatus(e.target.value as BuildStatus | "")}>
          <option value="">All</option>
          {(["queued", "running", "succeeded", "failed", "cancelled"] as const).map((s) => (
            <option key={s} value={s}>
              {s}
            </option>
          ))}
        </select>
        <input aria-label="Search builds" placeholder="Search tag, context, revision" value={query} onChange={(e) => setQuery(e.target.value)} />
        <button type="button" onClick={() => setGen((g) => g + 1)}>
          Refresh
        </button>
      </div>

      {refusal && <Refusal r={refusal} />}

      {form && (
        <form
          className={styles.form}
          aria-label={form.retry ? "Retry build" : "New build"}
          onSubmit={(e: FormEvent) => {
            e.preventDefault();
            void submit(form.draft.cache);
          }}
        >
          {(
            [
              ["context", "Context"],
              ["dockerfile", "Dockerfile"],
              ["target", "Target"],
              ["tag", "Tag"],
            ] as const
          ).map(([k, label]) => (
            <label key={k}>
              {label}
              <input value={form.draft[k] ?? ""} aria-invalid={errors[k] ? true : undefined} onChange={(e) => setDraft({ [k]: e.target.value })} />
              {errors[k] && <span className={styles.fieldError}>{errors[k]}</span>}
            </label>
          ))}
          <label>
            Platform
            <select value={form.draft.platform ?? ""} onChange={(e) => setDraft({ platform: e.target.value })}>
              {PLATFORMS.map((p) => (
                <option key={p} value={p}>
                  {p || "Engine default"}
                </option>
              ))}
            </select>
          </label>
          <label>
            Cache
            <select value={form.draft.cache} onChange={(e) => setDraft({ cache: e.target.value as CachePolicy })}>
              <option value="normal">Use cache</option>
              <option value="no_cache">No cache</option>
            </select>
          </label>
          {form.retry && (
            <div className={styles.changed} aria-label="Changed inputs">
              {form.retry.changed_inputs == null
                ? "Changed inputs: unavailable"
                : form.retry.changed_inputs.length
                  ? `Changed since this build: ${form.retry.changed_inputs.join(", ")}`
                  : "No inputs changed since this build."}
            </div>
          )}
          {form.refusal && <Refusal r={form.refusal} />}
          <div className={styles.actions}>
            {form.retry ? (
              <>
                <button type="button" disabled={form.busy} onClick={() => void submit("normal")}>
                  Rebuild
                </button>
                <button type="button" disabled={form.busy} onClick={() => void submit("no_cache")}>
                  Rebuild without cache
                </button>
              </>
            ) : (
              <button type="submit" disabled={form.busy}>
                Start build
              </button>
            )}
            <button type="button" onClick={() => setForm(null)}>
              Close
            </button>
          </div>
        </form>
      )}

      <div className={styles.layout}>
        <ul className={styles.list} aria-label="Build history" aria-busy={load === "loading"}>
          {load === "ready" && shown.length === 0 && <li className={styles.empty}>No builds yet.</li>}
          {shown.map((b) => (
            <li key={b.id}>
              <button type="button" aria-pressed={b.id === selectedId} className={styles.row} data-status={b.status} onClick={() => select(b.id)}>
                <span className={styles.tag}>{b.request.tag}</span>
                <span className={styles.badge}>{b.status}</span>
                <span className={styles.muted}>{b.source}</span>
              </button>
            </li>
          ))}
        </ul>

        {selected && (
          <section className={styles.detail} aria-label="Build details">
            <h3>{selected.request.tag}</h3>
            <dl className={styles.facts}>
              <dt>Status</dt>
              <dd data-testid="build-status">{selected.status}</dd>
              <dt>Job</dt>
              <dd>
                <code>{selected.id}</code>
              </dd>
              <dt>Started from</dt>
              <dd>{selected.source}</dd>
              <dt>Revision</dt>
              <dd>{selected.revision || "unavailable"}</dd>
              <dt>Elapsed</dt>
              <dd>{formatElapsed(elapsed == null ? null : elapsed - selected.started)}</dd>
              <dt>Cache</dt>
              <dd data-testid="build-cache">
                {selected.cache ? `${selected.cache.hits} cached · ${selected.cache.misses} rebuilt` : "unavailable"}
              </dd>
              <dt>Image</dt>
              <dd>{selected.image ? image(selected.image) : "none"}</dd>
            </dl>

            {lastGood && (
              <p className={styles.lastGood} data-testid="last-good">
                Previous image still available: {image(lastGood)}
              </p>
            )}

            {streamLost[selected.id] && (
              <div role="alert" className={styles.error}>
                Live progress stopped: {streamLost[selected.id]}{" "}
                <button type="button" onClick={reconnect}>
                  Reconnect
                </button>
              </div>
            )}
            {actionError && <Refusal r={actionError} />}

            {failedStage && (
              <div role="alert" className={styles.error} data-testid="failed-stage">
                Failed at <strong>{failedStage.name}</strong>
                {failedStage.error ? `: ${failedStage.error}` : ""}{" "}
                <button type="button" onClick={() => setStageFilter(failedStage.id)}>
                  Show failed step
                </button>
              </div>
            )}

            <div className={styles.actions}>
              {!DONE.includes(selected.status) ? (
                <button type="button" disabled={cancelling.has(selected.id)} onClick={() => void cancel(selected.id)}>
                  {cancelling.has(selected.id) ? "Cancelling…" : "Cancel"}
                </button>
              ) : (
                <button type="button" onClick={() => openForm(selected)}>
                  Retry
                </button>
              )}
            </div>

            <ol className={styles.stages} aria-label="Stages">
              {selected.stages.map((s) => (
                <li key={s.id}>
                  <button
                    type="button"
                    aria-pressed={activeStage === s.id}
                    data-status={s.status}
                    onClick={() => setStageFilter(activeStage === s.id ? "" : s.id)}
                  >
                    <span>{s.name}</span>
                    <span className={styles.badge}>{s.status}</span>
                    <span className={styles.muted}>{s.cached == null ? "cache unavailable" : s.cached ? "cached" : "built"}</span>
                    <span className={styles.muted}>{formatElapsed(s.elapsed_s)}</span>
                  </button>
                </li>
              ))}
            </ol>

            <input aria-label="Search log" placeholder="Search log" value={logQuery} onChange={(e) => setLogQuery(e.target.value)} />
            {(selected.log_truncated || logCut) && (
              <p className={styles.muted} data-testid="log-truncated">
                Showing the last {logCut ? MAX_LOG_LINES : selected.log.length} lines; older lines were dropped.
              </p>
            )}
            <pre className={styles.log} aria-label="Build log" tabIndex={0}>
              {logLines.map((l, i) => (
                <div key={i} data-stream={l.stream}>
                  {l.text}
                </div>
              ))}
            </pre>
          </section>
        )}
      </div>
    </div>
  );
}

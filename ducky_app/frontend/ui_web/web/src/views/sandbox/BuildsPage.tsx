// Builds page (S8.39): start an image build, follow its stages, cache use and log, cancel it,
// and retry it with or without cache. History is shared: builds started in chat, through
// Compose or here all come back from sandbox_build_history. Walled code never talks to an
// engine; every call goes through the app's `BuildsApi`.
import { useCallback, useEffect, useId, useMemo, useState, type FormEvent, type ReactNode } from "react";
import type { SandboxAnswer, SandboxLogLine, SandboxPage, SandboxRefusal, SandboxReply } from "../../types/panel";
import BuildCacheField, { cacheRepoError, type BuildCacheFieldApi } from "./BuildCacheField";
import BuildInsight, { type BuildInsightApi } from "./BuildInsight";
import BuildSecretsField, { type BuildSecretsFieldApi } from "./BuildSecretsField";
import PlatformsField, { type PlatformsFieldApi } from "./PlatformsField";
import { plainImage } from "./plainName";
import styles from "./BuildsPage.module.css";

/** `interrupted`: Ducky stopped before the build finished. */
export type BuildStatus = "queued" | "running" | "succeeded" | "failed" | "cancelled" | "interrupted";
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
  // The Advanced part; a field left alone is not in the request.
  /** Names of saved secrets, never a value. */
  secrets?: string[];
  /** The name of a saved SSH key. */
  ssh?: string;
  /** A bare registry repository. */
  cache_repo?: string;
  cache_write?: boolean;
  platforms?: string[];
}

/** The SSH keys a build may use: Ducky keeps a picked file's name and path, never the key
 * (`sandbox_build_ssh`). */
export interface SshKeyFieldApi {
  list(): Promise<SandboxAnswer<{ keys: string[] }>>;
  /** Opens the PC's file picker; null when the person closed it. */
  pick(): Promise<string | null>;
  /** Checks and saves the picked file; answers the name a build uses it by. */
  add(path: string): Promise<SandboxAnswer<{ keys: string[]; name?: string }>>;
}

/** The Advanced fields' own calls; a field without its calls is not shown. */
export interface BuildFieldApis {
  ssh?: SshKeyFieldApi;
  secrets?: BuildSecretsFieldApi;
  cache?: BuildCacheFieldApi;
  platforms?: PlatformsFieldApi;
}

/** `sandbox_build_check`: what to look at in the Dockerfile, each with its line. */
export type BuildCheckAnswer = SandboxAnswer<{ notes: { line: number; text: string }[]; stops_note?: string | null }>;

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
  sandbox_build_start: ["request", "chat_id=''"],
  sandbox_build_cancel: ["job_id"],
  sandbox_build_watch: ["job_id", "cursor=''"],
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
  const repo = cacheRepoError(r.cache_repo ?? "");
  if (repo) e.cache_repo = repo;
  return e;
}

/** The request without the Advanced fields nobody set. */
export function buildRequest(draft: BuildRequest): BuildRequest {
  const { secrets, ssh, cache_repo, cache_write, platforms, ...rest } = draft;
  return {
    ...rest,
    ...(secrets?.length && { secrets }),
    ...(ssh && { ssh }),
    ...(cache_repo && { cache_repo, ...(cache_write && { cache_write }) }),
    ...(platforms?.length && { platforms }),
  };
}

/** What is chosen under Advanced, for its closed line. */
export function advancedSummary(draft: BuildRequest): string {
  const { secrets = [], ssh, cache_repo, cache_write, platforms = [] } = draft;
  return [
    ssh && `SSH key: ${ssh}`,
    secrets.length > 0 && `secrets: ${secrets.join(", ")}`,
    cache_repo && `cache: ${cache_repo}${cache_write ? ", read and write" : ""}`,
    platforms.length > 0 && platforms.join(" + "),
  ]
    .filter(Boolean)
    .join(" · ");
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
const DONE: readonly BuildStatus[] = ["succeeded", "failed", "cancelled", "interrupted"];
/** The Dockerfile is checked again this long after the last key. */
const CHECK_AFTER_MS = 400;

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

const notAnswering = (e: unknown): SandboxRefusal => ({ ok: false, code: "disconnected", error: (e as Error)?.message || "Ducky-Backend is not answering." });

/** One key file for this build's `RUN --mount=type=ssh` steps. */
function SshKeyField({ api, value, onChange }: { api: SshKeyFieldApi; value: string; onChange(name: string): void }) {
  const [keys, setKeys] = useState<readonly string[]>([]);
  const [busy, setBusy] = useState(false);
  const [refusal, setRefusal] = useState<SandboxRefusal | null>(null);

  useEffect(() => {
    let live = true;
    api
      .list()
      .catch(notAnswering)
      .then((r) => {
        if (!live) return;
        if (r.ok) setKeys(r.keys);
        else setRefusal(r);
      });
    return () => {
      live = false;
    };
  }, [api]);

  const pick = async () => {
    setBusy(true);
    setRefusal(null);
    try {
      const path = await api.pick();
      if (!path) return;
      const r = await api.add(path);
      if (!r.ok) {
        setRefusal(r);
        return;
      }
      setKeys(r.keys);
      if (r.name) onChange(r.name);
    } catch (e) {
      setRefusal(notAnswering(e));
    } finally {
      setBusy(false);
    }
  };

  // A retry may name a key that was removed since: it stays visible, and the backend says why.
  const names = value && !keys.includes(value) ? [value, ...keys] : keys;
  return (
    <div role="group" aria-label="SSH key">
      <label>
        SSH key
        <select value={value} disabled={busy} onChange={(e) => onChange(e.target.value)}>
          <option value="">None</option>
          {names.map((k) => (
            <option key={k} value={k}>
              {k}
            </option>
          ))}
        </select>
      </label>
      <button type="button" className={styles.link} disabled={busy} onClick={() => void pick()}>
        Pick a key file
      </button>
      {value && (
        <p className={styles.muted} data-testid="ssh-summary">
          SSH key: {value} · this build only. A step reads it with RUN --mount=type=ssh.
        </p>
      )}
      {refusal && <Refusal r={refusal} />}
    </div>
  );
}

interface AdvancedContext {
  apis: BuildFieldApis;
  draft: BuildRequest;
  set(patch: Partial<BuildRequest>): void;
  /** Cache use of the last build of this tag. */
  last: { hits: number; misses: number } | null;
  onConnect?(): void;
}

/** The Advanced part, in order: each entry shows its field, or nothing without its calls. */
const ADVANCED_FIELDS: readonly { id: string; field(c: AdvancedContext): ReactNode }[] = [
  { id: "ssh", field: ({ apis, draft, set }) => apis.ssh && <SshKeyField api={apis.ssh} value={draft.ssh ?? ""} onChange={(ssh) => set({ ssh })} /> },
  { id: "secrets", field: ({ apis, draft, set }) => apis.secrets && <BuildSecretsField api={apis.secrets} value={draft.secrets ?? []} onChange={(secrets) => set({ secrets })} /> },
  {
    id: "cache",
    field: ({ apis, draft, set, last, onConnect }) =>
      apis.cache && <BuildCacheField api={apis.cache} value={{ cache_repo: draft.cache_repo ?? "", cache_write: !!draft.cache_write }} onChange={set} onConnect={onConnect} last={last} />,
  },
  { id: "platforms", field: ({ apis, draft, set }) => apis.platforms && <PlatformsField api={apis.platforms} value={draft.platforms ?? []} onChange={(platforms) => set({ platforms })} /> },
];

const NO_FIELDS: BuildFieldApis = {};

export interface BuildsPageProps {
  api: BuildsApi;
  /** The Advanced fields' calls; keep the same object between renders. */
  fields?: BuildFieldApis;
  /** Checks the Dockerfile while the form is filled in (`sandbox_build_check`). */
  check?(request: Pick<BuildRequest, "context" | "dockerfile" | "target">): Promise<BuildCheckAnswer>;
  /** Explains the picked build; without it the page shows its plain stages and log. */
  insight?: BuildInsightApi;
  /** A build to do again (its job id): its form opens, filled in, once the history is there. */
  retryJob?: string | null;
  /** `retryJob` was taken: don't hand it over again. */
  onRetryTaken?(): void;
  /** Opens the Images page, where a registry login is connected. */
  onConnect?(): void;
  /** Opens an image on the Images page; without it images show as text. */
  onOpenImage?(image: string): void;
  storage?: Pick<Storage, "getItem" | "setItem"> | null;
  narrow?: boolean;
  /** Unix seconds; tests pass a fixed clock. */
  now?: () => number;
}

type FormState = { retry: BuildRecord | null; draft: BuildRequest; tried: boolean; refusal: SandboxRefusal | null; busy: boolean; advanced: boolean };

export default function BuildsPage({ api, fields = NO_FIELDS, check, insight, retryJob, onRetryTaken, onConnect, onOpenImage, storage = safeStorage(), narrow = false, now = () => Date.now() / 1000 }: BuildsPageProps) {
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
  const [fileNotes, setFileNotes] = useState<readonly string[]>([]);
  const [plain, setPlain] = useState(false);
  const advancedId = useId();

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

  // The Dockerfile's notes follow the form: read a moment after the last change.
  const asked = form && JSON.stringify([form.draft.context.trim(), form.draft.dockerfile.trim(), (form.draft.target ?? "").trim()]);
  useEffect(() => {
    setFileNotes([]);
    if (!check || !asked) return;
    const [context, dockerfile, target] = JSON.parse(asked) as [string, string, string];
    if (!context || !dockerfile) return;
    let live = true;
    const timer = setTimeout(() => {
      check({ context, dockerfile, target }).then(
        (r) => {
          if (!live) return;
          // Not found yet, or no check in this Ducky: the build itself says what is wrong.
          setFileNotes(r.ok ? [...r.notes.map((n) => n.text), ...(r.stops_note ? [r.stops_note] : [])] : []);
        },
        () => {},
      );
    }, CHECK_AFTER_MS);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [check, asked]);

  const select = useCallback(
    (id: string) => {
      setSelectedId(id);
      setStageFilter(null);
      setLogQuery("");
      setPlain(false);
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
      advanced: false,
    });

  useEffect(() => {
    if (!retryJob || load !== "ready") return;
    onRetryTaken?.();
    const again = builds.find((b) => b.id === retryJob);
    if (!again) {
      setRefusal({ ok: false, code: "not_found", error: "That build is no longer in the history.", fix: "Start a new build of the same folder." });
      return;
    }
    select(again.id);
    openForm(again);
    // Taken once per job, when the first history arrived; later polls never reopen the form.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [retryJob, load]);

  const submit = async (cache: CachePolicy) => {
    if (!form) return;
    const draft = buildRequest({ ...form.draft, cache, context: form.draft.context.trim(), dockerfile: form.draft.dockerfile.trim(), tag: form.draft.tag.trim() });
    // The platform chips take the place of the one platform.
    if (fields.platforms) draft.platform = "";
    const wrong = validateBuild(draft);
    if (Object.keys(wrong).length) {
      setForm({ ...form, tried: true, advanced: form.advanced || !!wrong.cache_repo });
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
      <button type="button" className={styles.link} title={ref} onClick={() => onOpenImage(ref)}>
        {plainImage(ref)}
      </button>
    ) : (
      <code title={ref}>{plainImage(ref)}</code>
    );

  const errors = form?.tried ? validateBuild(form.draft) : {};
  const setDraft = (patch: Partial<BuildRequest>) => setForm((f) => f && { ...f, draft: { ...f.draft, ...patch } });
  const hasAdvanced = !!(fields.ssh || fields.secrets || fields.cache || fields.platforms);
  const chosen = form ? advancedSummary(form.draft) : "";
  const last = form ? (builds.find((b) => b.request.tag === form.draft.tag.trim() && b.cache)?.cache ?? null) : null;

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
          {(["queued", "running", "succeeded", "failed", "cancelled", "interrupted"] as const).map((s) => (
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
              {k === "dockerfile" && fileNotes.length > 0 && (
                <span role="status" className={styles.muted} data-testid="dockerfile-notes">
                  {fileNotes.map((note) => (
                    <span key={note} style={{ display: "block" }}>
                      {note}
                    </span>
                  ))}
                </span>
              )}
            </label>
          ))}
          {!fields.platforms && (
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
          )}
          <label>
            Cache
            <select value={form.draft.cache} onChange={(e) => setDraft({ cache: e.target.value as CachePolicy })}>
              <option value="normal">Use cache</option>
              <option value="no_cache">No cache</option>
            </select>
          </label>
          {hasAdvanced && (
            <div className={styles.changed}>
              <button type="button" className={styles.link} aria-expanded={form.advanced} aria-controls={advancedId} onClick={() => setForm({ ...form, advanced: !form.advanced })}>
                Advanced
              </button>
              {!form.advanced && chosen && (
                <span className={styles.muted} data-testid="advanced-summary">
                  {" "}
                  {chosen}
                </span>
              )}
              {form.advanced && (
                <div id={advancedId} role="group" aria-label="Advanced">
                  {ADVANCED_FIELDS.map(({ id, field }) => {
                    const shown = field({ apis: fields, draft: form.draft, set: setDraft, last, onConnect });
                    return shown && <div key={id}>{shown}</div>;
                  })}
                </div>
              )}
            </div>
          )}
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
          {load === "loading" && builds.length === 0 && <li className={styles.empty}><span role="status">Loading builds…</span></li>}
          {load === "ready" && shown.length === 0 && <li className={styles.empty}>No builds yet.</li>}
          {shown.map((b) => (
            <li key={b.id}>
              <button type="button" aria-pressed={b.id === selectedId} className={styles.row} data-status={b.status} onClick={() => select(b.id)}>
                <span className={styles.tag} title={b.request.tag}>{plainImage(b.request.tag)}</span>
                <span className={styles.badge}>{b.status}</span>
                <span className={styles.muted}>{b.source}</span>
              </button>
            </li>
          ))}
        </ul>

        {selected && (
          <section className={styles.detail} aria-label="Build details">
            <h3 title={selected.request.tag}>{plainImage(selected.request.tag)}</h3>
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

            {(!insight || plain) && failedStage && (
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
              {insight && (
                <button type="button" onClick={() => setPlain((p) => !p)}>
                  {plain ? "Steps and timing" : "Stages and log search"}
                </button>
              )}
            </div>

            {insight && !plain ? (
              <BuildInsight api={insight} jobId={selected.id} />
            ) : (
              <>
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
              </>
            )}
          </section>
        )}
      </div>
    </div>
  );
}

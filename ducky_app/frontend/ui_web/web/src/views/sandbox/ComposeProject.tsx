// Compose project: preview a change before applying it, then control one service.
// Talks only to `ComposeApi` (backend methods `sandbox_compose_preview` and
// `sandbox_service_action`); walled code never reaches a container engine.
import { useCallback, useEffect, useMemo, useState } from "react";
import styles from "./ComposeProject.module.css";
import StackActions, { type StackActionsApi } from "./StackActions";
import WatchBar, { type WatchBarApi } from "./WatchBar";

export interface ComposeInputs {
  /** Sandbox-local compose files, base first; later files override earlier ones. */
  files: string[];
  profiles: string[];
}

export interface ComposeFieldError {
  file: string;
  line: number;
  field: string;
  message: string;
}

export type ServiceChange = "create" | "replace" | "unchanged" | "remove";

export interface ServicePreview {
  name: string;
  change: ServiceChange;
  dependsOn: string[];
  image: { from?: string; to?: string };
  mounts: string[];
  /** Volumes whose data survives the change. */
  retainedData: string[];
  /** Ports reachable from outside the sandbox. */
  exposure: string[];
}

export interface ComposePreview {
  /** Identifies the inputs this preview was made from; apply refuses any other. */
  token: string;
  errors: ComposeFieldError[];
  services: ServicePreview[];
  conflicts: string[];
  capacity: { memoryMb: number; cpus: number; fits: boolean; note?: string };
  /** What Ducky runs differently from the file, one sentence each. */
  notes?: string[];
  /** `web.ports from compose.override.yaml`, for a project of more than one file. */
  origins?: string[];
  /** The profiles that count: the chosen ones, else those the .env names. */
  profiles?: string[];
}

export type ApplyStage = { service: string; step: "pull" | "build" | "stop" | "start" | "health"; status: "running" | "done" | "failed" };

export interface ApplyFailure {
  service: string;
  message: string;
  previousImageId?: string;
  currentImageId?: string;
  /** What a rollback can't undo (e.g. data written by the new version). */
  irreversible: string[];
}

export type ApplyResult = { ok: true } | { ok: false; stale: true } | { ok: false; stale?: false; failure: ApplyFailure };

export type ServiceStatus = "running" | "ready" | "unhealthy" | "waiting" | "stopped";

export interface ServiceState {
  name: string;
  status: ServiceStatus;
  /** For `waiting`: the dependency it waits on. */
  waitingOn?: string;
  imageId: string;
  previousImageId?: string;
  shell: boolean;
  /** Why there is no terminal (e.g. "distroless image has no shell"). */
  shellReason?: string;
}

export type ServiceAction = "start" | "stop" | "restart" | "rebuild" | "rollback";
export type ServiceView = "logs" | "terminal" | "stats" | "limits";

export type ActionResult = { ok: true } | { ok: false; failure: ApplyFailure };

export interface ComposeApi {
  preview(inputs: ComposeInputs, signal: AbortSignal): Promise<ComposePreview>;
  apply(token: string, onStage: (s: ApplyStage) => void): Promise<ApplyResult>;
  services(signal: AbortSignal): Promise<ServiceState[]>;
  serviceAction(service: string, action: ServiceAction): Promise<ActionResult>;
  /** The chat's compose files (`sandbox_compose_files`); absent or failing, the typed field still works. */
  files?(signal: AbortSignal): Promise<{ files: string[]; truncated: boolean }>;
  /** Watch mode of the chat's started projects (`sandbox_watch`). Keep it one object: effects are keyed on it. */
  watch?: WatchBarApi;
  /** One-off jobs, copies and clock jobs of the chat's started projects. One object too. */
  stackActions?: StackActionsApi;
}

export interface ComposeProjectProps {
  api: ComposeApi;
  /** Candidate sandbox-local compose files. */
  availableFiles: string[];
  availableProfiles: string[];
  /** Jump to the source of an invalid field. */
  onOpenSource(file: string, line: number): void;
  /** Open logs / terminal / stats / limits for one service (the shell owns those tabs). */
  onOpenView(view: ServiceView, service: string): void;
}

const STATUS_TEXT: Record<ServiceStatus, string> = {
  running: "Running (not ready yet)",
  ready: "Ready",
  unhealthy: "Unhealthy",
  waiting: "Waiting",
  stopped: "Stopped",
};

const inputsKey = (i: ComposeInputs) => JSON.stringify(i);
const shortId = (id?: string) => (id ? id.replace(/^sha256:/, "").slice(0, 12) : "—");

export default function ComposeProject({ api, availableFiles, availableProfiles, onOpenSource, onOpenView }: ComposeProjectProps) {
  const [inputs, setInputs] = useState<ComposeInputs>({ files: availableFiles.slice(0, 1), profiles: [] });
  const [preview, setPreview] = useState<{ key: string; data: ComposePreview } | null>(null);
  const [previewError, setPreviewError] = useState<string>();
  const [previewing, setPreviewing] = useState(false);
  const [stages, setStages] = useState<ApplyStage[]>([]);
  const [applying, setApplying] = useState(false);
  const [failure, setFailure] = useState<ApplyFailure | null>(null);
  const [services, setServices] = useState<ServiceState[]>([]);
  const [selected, setSelected] = useState<string>();
  const [busy, setBusy] = useState<string>();
  const [gen, setGen] = useState(0);
  // Files the person names: nothing lists a chat's compose files yet, so the list may be empty.
  const [typed, setTyped] = useState("");
  const [added, setAdded] = useState<string[]>([]);
  const [listed, setListed] = useState<{ files: string[]; truncated: boolean }>({ files: [], truncated: false });
  const [refresh, setRefresh] = useState(0);
  /** The chat's started projects, as WatchBar lists them: each has its jobs and copies. */
  const [started, setStarted] = useState<readonly string[]>([]);
  const onProjects = useCallback((names: string[]) => setStarted((old) => (old.join("\n") === names.join("\n") ? old : names)), []);
  const files = [...new Set([...availableFiles, ...listed.files, ...added])];
  const typedFile = typed.trim();

  const key = inputsKey(inputs);
  const current = preview && preview.key === key ? preview.data : null;
  const stale = preview !== null && preview.key !== key;

  useEffect(() => {
    if (!api.files) return;
    const ac = new AbortController();
    // An older backend or a refusal: no list, the typed field stays.
    api.files(ac.signal).then(
      (l) => !ac.signal.aborted && setListed(l),
      () => !ac.signal.aborted && setListed({ files: [], truncated: false }),
    );
    return () => ac.abort();
  }, [api, refresh]);

  useEffect(() => {
    const ac = new AbortController();
    api.services(ac.signal).then(
      (s) => {
        setServices(s);
        setSelected((sel) => (sel && s.some((x) => x.name === sel) ? sel : s[0]?.name));
      },
      () => {},
    );
    return () => ac.abort();
  }, [api, gen]);

  const runPreview = useCallback(async () => {
    setPreviewing(true);
    setPreviewError(undefined);
    const ac = new AbortController();
    try {
      const data = await api.preview(inputs, ac.signal);
      setPreview({ key: inputsKey(inputs), data });
    } catch (e) {
      setPreviewError((e as Error).message);
    } finally {
      setPreviewing(false);
    }
  }, [api, inputs]);

  const apply = useCallback(async () => {
    if (!current) return;
    setApplying(true);
    setFailure(null);
    setStages([]);
    try {
      const r = await api.apply(current.token, (s) =>
        setStages((prev) => [...prev.filter((p) => !(p.service === s.service && p.step === s.step)), s]),
      );
      if (!r.ok && r.stale) setPreview(null);
      else if (!r.ok) setFailure(r.failure);
    } finally {
      setApplying(false);
      setGen((g) => g + 1);
    }
  }, [api, current]);

  const act = useCallback(
    async (service: string, action: ServiceAction) => {
      setBusy(`${service}:${action}`);
      try {
        const r = await api.serviceAction(service, action);
        setFailure(r.ok ? null : r.failure);
      } finally {
        setBusy(undefined);
        setGen((g) => g + 1);
      }
    },
    [api],
  );

  const toggle = (list: string[], v: string) => (list.includes(v) ? list.filter((x) => x !== v) : [...list, v]);
  const moveUp = (i: number) =>
    setInputs((s) => {
      const files = s.files.slice();
      [files[i - 1], files[i]] = [files[i], files[i - 1]];
      return { ...s, files };
    });

  const canApply = !!current && current.errors.length === 0 && current.conflicts.length === 0 && current.capacity.fits && !applying;
  const sel = services.find((s) => s.name === selected);
  const statusOf = useMemo(() => new Map(services.map((s) => [s.name, s])), [services]);

  return (
    <div className={styles.root}>
      <section aria-label="Compose inputs" className={styles.section}>
        <h3>Files</h3>
        {api.files && (
          <button type="button" onClick={() => setRefresh((n) => n + 1)}>
            Refresh files
          </button>
        )}
        {listed.truncated && <p role="status" className={styles.note}>The list is cut: more compose files are in this sandbox. Type a path to use one not listed.</p>}
        {files.map((f) => (
          <label key={f} className={styles.row}>
            <input type="checkbox" checked={inputs.files.includes(f)} onChange={() => setInputs((s) => ({ ...s, files: toggle(s.files, f) }))} />
            {f}
          </label>
        ))}
        <div className={styles.row}>
          <label>
            Compose file (path in the sandbox){" "}
            <input value={typed} onChange={(e) => setTyped(e.target.value)} placeholder="work/compose.yaml" spellCheck={false} />
          </label>
          <button
            type="button"
            disabled={!typedFile || files.includes(typedFile)}
            onClick={() => {
              setAdded((a) => [...a, typedFile]);
              setInputs((s) => ({ ...s, files: [...s.files, typedFile] }));
              setTyped("");
            }}
          >
            Add file
          </button>
        </div>
        {inputs.files.length > 1 && (
          <ol aria-label="Override order" className={styles.order}>
            {inputs.files.map((f, i) => (
              <li key={f}>
                {f}
                {i > 0 && (
                  <button type="button" aria-label={`Move ${f} up`} onClick={() => moveUp(i)}>
                    ↑
                  </button>
                )}
              </li>
            ))}
          </ol>
        )}
        {availableProfiles.length > 0 && <h3>Profiles</h3>}
        {availableProfiles.map((p) => (
          <label key={p} className={styles.row}>
            <input type="checkbox" checked={inputs.profiles.includes(p)} onChange={() => setInputs((s) => ({ ...s, profiles: toggle(s.profiles, p) }))} />
            {p}
          </label>
        ))}
        {/* The next step stands out: Preview first, Apply once there is one to apply. */}
        <div className={styles.controls}>
          <button type="button" className={canApply || applying ? undefined : styles.main} onClick={runPreview} disabled={previewing || inputs.files.length === 0}>
            {previewing ? "Previewing…" : "Preview changes"}
          </button>
          <button type="button" className={canApply || applying ? styles.main : undefined} onClick={apply} disabled={!canApply}>
            {applying ? "Applying…" : "Apply"}
          </button>
        </div>
        {previewError && <p role="alert" className={styles.error}>{previewError}</p>}
      </section>

      {stale && (
        <p role="status" className={styles.warn}>
          The inputs changed since the last preview. Preview again before applying.
        </p>
      )}

      {current && (
        <section aria-label="Preview" className={styles.section}>
          {current.errors.length > 0 && (
            <ul aria-label="Invalid fields" className={styles.error}>
              {current.errors.map((e) => (
                <li key={`${e.file}:${e.line}:${e.field}`}>
                  <button type="button" className={styles.link} onClick={() => onOpenSource(e.file, e.line)}>
                    {e.line ? `${e.file}:${e.line}` : e.file}
                  </button>{" "}
                  <code>{e.field}</code> {e.message}
                </li>
              ))}
            </ul>
          )}
          <table className={styles.table}>
            <thead>
              <tr>
                <th>Service</th>
                <th>Change</th>
                <th>Image</th>
                <th>Depends on</th>
                <th>Mounts</th>
                <th>Kept data</th>
                <th>Exposed</th>
              </tr>
            </thead>
            <tbody>
              {current.services.map((s) => (
                <tr key={s.name} data-testid={`preview-${s.name}`} data-change={s.change}>
                  <td>{s.name}</td>
                  <td className={styles[s.change]}>{s.change}</td>
                  <td>{s.image.from && s.image.to && s.image.from !== s.image.to ? `${s.image.from} → ${s.image.to}` : s.image.to ?? s.image.from ?? "—"}</td>
                  <td>{s.dependsOn.join(", ") || "—"}</td>
                  <td>{s.mounts.join(", ") || "—"}</td>
                  <td>{s.retainedData.join(", ") || "—"}</td>
                  <td>{s.exposure.join(", ") || "none"}</td>
                </tr>
              ))}
            </tbody>
          </table>
          {current.conflicts.map((c) => (
            <p key={c} className={styles.error}>Conflict: {c}</p>
          ))}
          <p className={current.capacity.fits ? undefined : styles.error}>
            Needs {current.capacity.memoryMb} MB and {current.capacity.cpus} CPU{current.capacity.fits ? "" : " — over the container budget"}
            {current.capacity.note ? `. ${current.capacity.note}` : ""}
          </p>
          {!!current.profiles?.length && <p>Profiles: {current.profiles.join(", ")}</p>}
          {!!current.notes?.length && (
            <ul aria-label="Notes">
              {current.notes.map((n) => <li key={n}>{n}</li>)}
            </ul>
          )}
          {!!current.origins?.length && (
            <details>
              <summary>Where each setting comes from</summary>
              <ul aria-label="Origins">
                {current.origins.map((o) => <li key={o}>{o}</li>)}
              </ul>
            </details>
          )}
        </section>
      )}

      {stages.length > 0 && (
        <ol aria-label="Progress" className={styles.order}>
          {stages.map((s) => (
            <li key={`${s.service}:${s.step}`} data-status={s.status}>
              {s.service}: {s.step} — {s.status}
            </li>
          ))}
        </ol>
      )}

      {failure && (
        <section role="alert" aria-label="Update failed" className={`${styles.section} ${styles.error}`}>
          <p>
            {failure.service} failed: {failure.message}
          </p>
          <p>
            Previous image <code>{shortId(failure.previousImageId)}</code>, current image <code>{shortId(failure.currentImageId)}</code>
          </p>
          {failure.irreversible.length > 0 && (
            <>
              <p>Rolling back won't undo:</p>
              <ul>
                {failure.irreversible.map((i) => (
                  <li key={i}>{i}</li>
                ))}
              </ul>
            </>
          )}
          <button type="button" onClick={() => (current ? apply() : act(failure.service, "rebuild"))} disabled={!!busy || applying}>
            Retry
          </button>
          {failure.previousImageId && (
            <button type="button" onClick={() => act(failure.service, "rollback")} disabled={!!busy || applying}>
              Roll back to {shortId(failure.previousImageId)}
            </button>
          )}
        </section>
      )}

      <section aria-label="Services" className={styles.section}>
        <ul role="listbox" aria-label="Service list" className={styles.services}>
          {services.map((s) => (
            <li
              key={s.name}
              role="option"
              aria-selected={s.name === selected}
              tabIndex={0}
              onClick={() => setSelected(s.name)}
              onKeyDown={(e) => e.key === "Enter" && setSelected(s.name)}
              className={styles[s.status]}
              data-testid={`service-${s.name}`}
            >
              {s.name} — {STATUS_TEXT[s.status]}
              {s.status === "waiting" && s.waitingOn ? ` on ${s.waitingOn} (${STATUS_TEXT[statusOf.get(s.waitingOn)?.status ?? "stopped"]})` : ""}
            </li>
          ))}
        </ul>
        {sel && (
          <div aria-label={`Controls for ${sel.name}`} role="group" className={styles.controls}>
            {(["start", "stop", "restart", "rebuild"] as const).map((a) => (
              <button key={a} type="button" disabled={!!busy || applying} onClick={() => act(sel.name, a)}>
                {a[0].toUpperCase() + a.slice(1)}
              </button>
            ))}
            {(["logs", "terminal", "stats", "limits"] as const).map((v) => (
              <button
                key={v}
                type="button"
                disabled={v === "terminal" && !sel.shell}
                title={v === "terminal" && !sel.shell ? sel.shellReason ?? "This image has no shell" : undefined}
                onClick={() => onOpenView(v, sel.name)}
              >
                {v[0].toUpperCase() + v.slice(1)}
              </button>
            ))}
            {!sel.shell && <p className={styles.note}>No terminal: {sel.shellReason ?? "this image has no shell"}.</p>}
            <p className={styles.note}>
              Image <code>{shortId(sel.imageId)}</code>
              {sel.previousImageId ? (
                <>
                  , previous <code>{shortId(sel.previousImageId)}</code>
                </>
              ) : null}
            </p>
          </div>
        )}
      </section>

      {api.watch && <WatchBar api={api.watch} refresh={gen} onProjects={onProjects} />}
      {started.map((project) => api.stackActions && (
        <div key={project} role="group" aria-label={`Jobs of ${project}`} className={styles.root}>
          {started.length > 1 && <h3>{project}</h3>}
          <StackActions api={api.stackActions} project={project} />
        </div>
      ))}
    </div>
  );
}

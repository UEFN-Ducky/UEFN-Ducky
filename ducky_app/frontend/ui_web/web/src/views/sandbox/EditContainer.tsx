// A container's settings, changed afterwards: the saved ones in the run form's fields, what is
// different side by side, then one Apply. Only changed fields are sent, so whatever isn't on
// this card (folders, attached volumes) stays. The old container is kept until the new one runs.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { SandboxAnswer, SandboxRefusal } from "../../types/panel";
import { formatMb } from "../../utils/format";
import { buildRunSpec, explainRefusal, looksLikeKey, type ContainerSpec, type ImagePreview, type RunForm } from "./RunImage";
import RunOptions, { emptyOptions, optionsToForm, type RunOptionsValue } from "./RunOptions";
import styles from "./RunImage.module.css";

/** The saved definition in the run form's shape; `args` is the whole command, null = the image's. */
export interface SavedSettings {
  name: string;
  image: string;
  args: string[] | null;
  ports: ContainerSpec["ports"];
  volumes: ContainerSpec["volumes"];
  env: Record<string, string>;
  /** Variable name to the saved secret it gets; never a value. */
  secrets: Record<string, string>;
  workdir: string;
  restart: string;
  options: RunOptionsValue;
  limits: ContainerSpec["limits"];
}
export type SettingsPatch = Partial<Omit<SavedSettings, "name">>;

export interface SettingsView {
  name: string;
  spec: SavedSettings;
  /** Mounted folders, as text: they can't be changed here. */
  folders: string[];
  generation: number;
}

/** How a change went, when it didn't work. */
export interface EditFailure {
  /** Whether the old container is up; missing = not known, it is only sure that it is kept. */
  old_runs?: boolean;
  conflict?: { field: string; value: string | number; suggestion?: string | number | null };
}
export interface EditJob {
  id: string;
  state: "queued" | "running" | "done" | "failed" | "cancelled";
  error?: string | null;
  result?: EditFailure | null;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. It is bound to one row:
 * `load` is `sandbox_container_edit(row_id, null, 0)`, `job` is `sandbox_job(job_id)`. */
export interface EditContainerApi {
  load(): Promise<SandboxAnswer<SettingsView>>;
  apply(patch: SettingsPatch, generation: number): Promise<SandboxAnswer<{ job: EditJob }>>;
  job(id: string): Promise<SandboxAnswer<{ job: EditJob }>>;
}

export interface EditContainerProps {
  api: EditContainerApi;
  /** The change is in: the row has a new container, so the shell lists the rows again. */
  onApplied?(): void;
  onClose?(): void;
  pollMs?: number;
}

// ── Old and new ──

export interface Change {
  label: string;
  from: string;
  to: string;
}

interface Edited extends RunForm {
  image: string;
}

/** Variables that look like keys are listed by name (`fileEnv`), never put on screen. */
export function toForm(s: SavedSettings): Edited {
  const env = Object.entries(s.env);
  const text = (pairs: [string, string][]) => pairs.map(([k, v]) => `${k}=${v}`).join("\n");
  return {
    image: s.image,
    name: "",
    command: "",
    args: (s.args ?? []).join("\n"),
    ports: s.ports.map((p) => (p.host_port ? `${p.host_port}:${p.guest_port}` : String(p.guest_port))).join("\n"),
    volumes: s.volumes.map((v) => `${v.name}:${v.guest}`).join("\n"),
    mounts: [],
    env: text(env.filter(([k]) => !looksLikeKey(k))),
    fileEnv: Object.fromEntries(env.filter(([k]) => looksLikeKey(k))),
    secrets: { ...s.secrets },
    memory_mb: s.limits.memory_mb,
    cpus: s.limits.cpus,
    options: optionsToForm(s.options, s.workdir, s.restart),
  };
}

/** The form read by the run form's own rules. */
function read(form: Edited): { spec: ContainerSpec; problems: string[] } {
  const image = form.image.trim();
  const preview: ImagePreview = { ref: image, image: null, cached: true, registry: "local_only", host_platform: "", platform_ok: true };
  const built = buildRunSpec(form, preview, "");
  return image ? built : { ...built, problems: ["Image: a name is needed.", ...built.problems] };
}

const NONE = "none";
const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);
const words = (list: string[] | null) => list?.join(" ") ?? "image default";
const portLine = (p: ContainerSpec["ports"][number]) => `${p.host_port || "free"} → ${p.guest_port}`;

/** What is different between two forms, and the fields to send for it. Both sides are read the
 * same way, so a value the fields can't show exactly is no change until someone edits it. */
export function compare(before: Edited, after: Edited): { changes: Change[]; patch: SettingsPatch; problems: string[] } {
  const old = read(before).spec;
  const { spec: now, problems } = read(after);
  const changes: Change[] = [];
  const patch: SettingsPatch = {};
  const row = (label: string, from: string, to: string) => changes.push({ label, from: from || NONE, to: to || NONE });

  if (old.image !== now.image) {
    patch.image = now.image;
    row("Image", old.image, now.image);
  }
  if (!same(old.args, now.args)) {
    patch.args = now.args;
    row("Command", words(old.args), words(now.args));
  }
  if (!same(old.ports, now.ports)) {
    patch.ports = now.ports;
    row("Ports", old.ports.map(portLine).join(", "), now.ports.map(portLine).join(", "));
  }
  if (!same(old.volumes, now.volumes)) {
    patch.volumes = now.volumes;
    const list = (s: ContainerSpec) => s.volumes.map((v) => `${v.name} → ${v.guest}`).join(", ");
    row("Volumes", list(old), list(now));
  }
  const envNames = [...new Set([...Object.keys(old.env), ...Object.keys(now.env)])].filter((k) => old.env[k] !== now.env[k]);
  if (envNames.length) {
    patch.env = now.env;
    const shown = (env: Record<string, string>, k: string) => (!(k in env) ? "" : looksLikeKey(k) ? "••••" : env[k] || "(empty)");
    for (const k of envNames) row(k, shown(old.env, k), shown(now.env, k));
  }
  const secrets = { old: old.secrets ?? {}, now: now.secrets ?? {} };
  if (!same(secrets.old, secrets.now)) {
    patch.secrets = secrets.now;
    row("Secrets", Object.keys(secrets.old).join(", "), Object.keys(secrets.now).join(", "));
  }
  if ((old.workdir ?? "") !== (now.workdir ?? "")) {
    patch.workdir = now.workdir ?? "";
    row("Work folder", old.workdir ?? "", now.workdir ?? "");
  }
  if ((old.restart ?? "") !== (now.restart ?? "")) {
    patch.restart = now.restart ?? "";
    row("Start again", old.restart ?? "", now.restart ?? "");
  }
  const options = { old: (old.options ?? {}) as Record<string, unknown>, now: (now.options ?? {}) as Record<string, unknown> };
  const optionNames = [...new Set([...Object.keys(options.old), ...Object.keys(options.now)])].filter((k) => !same(options.old[k], options.now[k]));
  if (optionNames.length) {
    patch.options = now.options ?? {};
    const shown = (v: unknown) => (v === undefined ? "" : typeof v === "string" ? v : JSON.stringify(v));
    for (const k of optionNames) row(k.replace(/_/g, " "), shown(options.old[k]), shown(options.now[k]));
  }
  if (!same(old.limits, now.limits)) {
    patch.limits = now.limits;
    if (old.limits.memory_mb !== now.limits.memory_mb) row("Memory", formatMb(old.limits.memory_mb), formatMb(now.limits.memory_mb));
    if (old.limits.cpus !== now.limits.cpus) row("CPUs", String(old.limits.cpus), String(now.limits.cpus));
  }
  return { changes, patch, problems };
}

/** 'Port 8080 → 8081, LOG_LEVEL added. Restarts api.' */
export function summary(name: string, before: Edited, after: Edited, changes: readonly Change[]): string {
  const [old, now] = [read(before).spec, read(after).spec];
  const said = changes.map((c) => {
    const [a, b] = [old.ports[0], now.ports[0]];
    if (c.label === "Ports" && old.ports.length === 1 && now.ports.length === 1 && a.guest_port === b.guest_port) return `Port ${a.host_port || "free"} → ${b.host_port || "free"}`;
    if (c.label in old.env || c.label in now.env) return `${c.label} ${!(c.label in old.env) ? "added" : !(c.label in now.env) ? "removed" : "changed"}`;
    return `${c.label} changed`;
  });
  return `${said.join(", ")}. Restarts ${name}.`;
}

/** Why nothing changed, and that the old container is still there. */
export function failureText(error: string, how: EditFailure = {}): string {
  const free = how.conflict?.suggestion ? ` ${how.conflict.suggestion} is free.` : "";
  const old = how.old_runs === undefined ? "The old one is kept." : how.old_runs ? "The old one still runs." : "The old one is kept, stopped.";
  return `Not changed: ${error.replace(/[.\s]*$/, "")}.${free} ${old}`;
}

const running = (job: EditJob) => job.state === "queued" || job.state === "running";
const messageOf = (e: unknown) => (e instanceof Error ? e.message : String(e));

export default function EditContainer({ api, onApplied, onClose, pollMs = 1000 }: EditContainerProps) {
  const [view, setView] = useState<SettingsView | null>(null);
  const [form, setForm] = useState<Edited | null>(null);
  const [hidden, setHidden] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [done, setDone] = useState("");
  const [stale, setStale] = useState(false);
  // Rises with each row and at the end: an answer for an older one is dropped.
  const turn = useRef(0);

  const load = useCallback(async () => {
    const mine = ++turn.current;
    const current = () => turn.current === mine;
    setView(null);
    setForm(null);
    setHidden(false);
    setBusy(false);
    setStale(false);
    setError("");
    try {
      const r = await api.load();
      if (!current()) return;
      if (r.ok) {
        setView(r);
        setForm(toForm(r.spec));
      } else if (r.code === "unsupported" && "later" in r) setHidden(true);
      else setError(explainRefusal(r));
    } catch (e) {
      if (current()) setError(messageOf(e));
    }
  }, [api]);

  useEffect(() => {
    setDone("");
    void load();
    return () => void turn.current++;
  }, [load]);

  const before = useMemo(() => (view ? toForm(view.spec) : null), [view]);
  const { changes, patch, problems } = useMemo(
    () => (before && form ? compare(before, form) : { changes: [], patch: {}, problems: [] }),
    [before, form],
  );

  const refused = (r: SandboxRefusal) => {
    setStale(r.code === "stale_generation");
    setError(explainRefusal(r));
  };

  const apply = async () => {
    if (!view || !before || !form) return;
    const mine = turn.current;
    const current = () => turn.current === mine;
    const text = summary(view.name, before, form, changes).replace(/Restarts (.*)\.$/, "$1 runs with it.");
    setBusy(true);
    setError("");
    setDone("");
    try {
      let r = await api.apply(patch, view.generation);
      while (current() && r.ok && running(r.job)) {
        await new Promise((next) => setTimeout(next, pollMs));
        if (!current()) return;
        r = await api.job(r.job.id);
      }
      if (!current()) return;
      if (!r.ok) refused(r);
      else if (r.job.state === "done") {
        onApplied?.();
        await load();
        setDone(text);
        return;
      } else if (r.job.result && (r.job.result as { code?: string }).code === "stale_generation") {
        setStale(true);
        setError(r.job.error ?? "These settings are out of date.");
      } else setError(failureText(r.job.error ?? "the job stopped", r.job.result ?? {}));
    } catch (e) {
      // The call was lost, not the job: say only what is known.
      if (current()) setError(`Ducky lost track of the change: ${messageOf(e)}. Open the settings again to see what runs.`);
    }
    if (current()) setBusy(false);
  };

  if (hidden) return null;
  const set = (more: Partial<Edited>) => setForm((f) => (f ? { ...f, ...more } : f));
  const kept = [...Object.keys(form?.fileEnv ?? {}).map((name) => ({ name, from: "fileEnv" as const })), ...Object.keys(form?.secrets ?? {}).map((name) => ({ name, from: "secrets" as const }))];
  const drop = (name: string, from: "fileEnv" | "secrets") => set({ [from]: Object.fromEntries(Object.entries(form?.[from] ?? {}).filter(([k]) => k !== name)) });

  return (
    <section className={styles.root} aria-label="Container settings">
      {!view && !error && <p role="status">Loading its settings…</p>}
      {view && form && (
        <form
          className={styles.run}
          aria-label={`Settings of ${view.name}`}
          onSubmit={(e) => {
            e.preventDefault();
            if (changes.length && !problems.length && !busy) void apply();
          }}
        >
          <label>
            Image
            <input value={form.image} onChange={(e) => set({ image: e.target.value })} spellCheck={false} />
          </label>
          <label>
            Command (one word per line)
            <textarea value={form.args} onChange={(e) => set({ args: e.target.value })} rows={2} placeholder="image default" spellCheck={false} />
          </label>
          <label>
            Ports (8080, or 18080:8080)
            <textarea value={form.ports} onChange={(e) => set({ ports: e.target.value })} rows={2} />
          </label>
          <label>
            Named volumes (name:/path)
            <textarea value={form.volumes} onChange={(e) => set({ volumes: e.target.value })} rows={2} spellCheck={false} />
          </label>
          <label>
            Environment (NAME=value)
            <textarea value={form.env} onChange={(e) => set({ env: e.target.value })} rows={3} spellCheck={false} />
          </label>
          <label>
            Memory MB
            <input type="number" value={form.memory_mb} onChange={(e) => set({ memory_mb: Number(e.target.value) })} />
          </label>
          <label>
            CPUs
            <input type="number" step="0.5" value={form.cpus} onChange={(e) => set({ cpus: Number(e.target.value) })} />
          </label>
          {kept.length > 0 && (
            <fieldset>
              <legend>Keys (kept, values not shown)</legend>
              {kept.map(({ name, from }) => (
                <div key={`${from} ${name}`} className={styles.mount}>
                  <span>{name}</span>
                  <button type="button" aria-label={`Remove ${name}`} disabled={busy} onClick={() => drop(name, from)}>
                    Remove
                  </button>
                </div>
              ))}
            </fieldset>
          )}
          {view.folders.length > 0 && <p className={styles.why}>Folders stay as they are: {view.folders.join(", ")}</p>}
          <RunOptions value={form.options ?? emptyOptions()} onChange={(options) => set({ options })} />

          {problems.length > 0 && (
            <ul className={styles.problems} aria-label="Fix before applying">
              {problems.map((p) => (
                <li key={p}>{p}</li>
              ))}
            </ul>
          )}
          {changes.length > 0 && problems.length === 0 && before && (
            <div className={styles.preview}>
              <table aria-label="What changes">
                <thead>
                  <tr>
                    <th scope="col">Setting</th>
                    <th scope="col">Now</th>
                    <th scope="col">New</th>
                  </tr>
                </thead>
                <tbody>
                  {changes.map((c) => (
                    <tr key={c.label}>
                      <th scope="row">{c.label}</th>
                      <td>{c.from}</td>
                      <td>{c.to}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
              <p>{summary(view.name, before, form, changes)}</p>
              {patch.volumes && <p className={styles.why}>A volume taken off here keeps its data.</p>}
            </div>
          )}
          <div className={styles.actions}>
            <button type="submit" disabled={busy || !changes.length || problems.length > 0}>
              {busy ? "Applying…" : "Apply"}
            </button>
            <button type="button" disabled={busy || !changes.length} onClick={() => before && setForm(before)}>
              Undo changes
            </button>
            {onClose && (
              <button type="button" onClick={onClose}>
                Close
              </button>
            )}
          </div>
        </form>
      )}
      {busy && (
        <p className={styles.job} role="status">
          Making the new container; the old one is kept until it runs.
        </p>
      )}
      {done && (
        <p className={styles.ok} role="status">
          {done}
        </p>
      )}
      {error && (
        <p className={styles.error} role="alert">
          {error}{" "}
          {(stale || !view) && (
            <button type="button" onClick={() => void load()}>
              {stale ? "Open them again" : "Try again"}
            </button>
          )}
        </p>
      )}
    </section>
  );
}

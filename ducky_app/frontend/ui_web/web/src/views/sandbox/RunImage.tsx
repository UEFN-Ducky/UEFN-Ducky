// Images tab detail (S8.37): look at one image, pull / import / export it, and run it as a
// container on a free loopback port without writing YAML or a command. Talks only to the
// app through `RunImageApi` (walled code never reaches a container engine); the backend
// owner registers these methods in sandbox/mod.rs and the panel contract.
import { useCallback, useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import type {
  SandboxActionName,
  SandboxAnswer,
  SandboxJob,
  SandboxPermission,
  SandboxPreview,
  SandboxRefusal,
  SandboxReply,
} from "../../types/panel";
import HubSearch, { type HubSearchApi } from "./HubSearch";
import RunOptions, {
  PasteRunLine,
  buildOptions,
  emptyOptions,
  lines,
  optionsToForm,
  toRunLine,
  type OptionsForm,
  type RunLineReading,
  type RunOptionsApi,
  type RunOptionsValue,
} from "./RunOptions";
import { plainName } from "./plainName";
import styles from "./RunImage.module.css";
import parts from "./RunOptions.module.css";

// ── API this page needs ──

export type ImageOrigin = "registry" | "import" | "build";
export type RegistryReach = "reachable" | "offline" | "needs_login" | "local_only";

export interface ImageInfo {
  digest: string;
  tags: string[];
  origin: ImageOrigin;
  /** "os/arch", e.g. "linux/amd64". */
  platform: string;
  /** False for distroless / scratch images: no terminal, the packaged command runs directly. */
  has_shell: boolean;
  default_command: string[];
  exposed_ports: number[];
  /** Containers using it. */
  containers: number;
  /** Unix seconds. */
  created: number;
  size_mb: number;
  /** Disk a new container needs on top of the image. */
  disk_estimate_mb: number;
}

export interface RegistryConnection {
  registry: string;
  username: string;
  project: string;
  state: "connected" | "revoked" | "failed";
}

export interface ImagePreview {
  ref: string;
  /** null = not on this PC yet. */
  image: ImageInfo | null;
  cached: boolean;
  registry: RegistryReach;
  host_platform: string;
  platform_ok: boolean;
  /** false = nothing stored to read it from: the run pulls the image and checks its platform then. */
  platform_known?: boolean;
  connection?: RegistryConnection | null;
}

export interface ImageTransferRequest {
  direction: "pull" | "import" | "export";
  ref: string;
  project: string;
  /** import: archive to read; export: archive to write. '' for pull. */
  host_path: string;
  /** export only: replace an existing file. Sent true only after the person confirmed it. */
  overwrite: boolean;
}

/** Export refused because a file is already at host_path. */
export type TransferRefusal = SandboxRefusal & { exists?: boolean };
export type TransferReply = ({ ok: true; generation: number; job: SandboxJob }) | TransferRefusal;

export interface RegistryConnectRequest {
  project: string;
  registry: string;
  username: string;
  /** Goes to the backend's credential store only; never into chat, rows or saved UI state. */
  secret: string;
}

export interface PortSpec {
  host_ip: "127.0.0.1";
  /** 0 = the backend picks a free loopback port. */
  host_port: number;
  guest_port: number;
}

export interface ContainerSpec {
  project: string;
  image: string;
  name: string;
  /** null keeps the image's packaged command. Never wrapped in a shell. */
  command: string[] | null;
  /** null keeps the image's default arguments. */
  args: string[] | null;
  ports: PortSpec[];
  volumes: { name: string; guest: string }[];
  /** Only mounts the person approved, by id; host paths stay out of the spec. */
  mounts: { id: string; guest: string; read_only: boolean }[];
  env: Record<string, string>;
  limits: { memory_mb: number; cpus: number };
  platform: string;
  /** The rest is there only when it is set. */
  workdir?: string;
  restart?: string;
  options?: RunOptionsValue;
  /** Variable name to the saved secret's name; the value is fetched when the container is made. */
  secrets?: Record<string, string>;
}

/** One variable of an env file. Its value goes from the backend to the run, never on screen. */
export interface EnvVariable {
  name: string;
  value: string;
  /** Its name looks like a key's. */
  secret: boolean;
}

export interface CreateConflict {
  field: "name" | "port";
  value: string;
  suggestion: string;
}
export type CreateRefusal = SandboxRefusal & { conflict?: CreateConflict };
export type CreateReply = ({ ok: true; generation: number; job: SandboxJob; row_id: string }) | CreateRefusal;

/** The optional calls belong to parts of the page that are not shown without them. */
export interface RunImageApi extends RunOptionsApi, HubSearchApi {
  sandbox_image_preview(ref: string, project: string): Promise<SandboxReply<{ preview: ImagePreview }>>;
  sandbox_image_transfer(req: ImageTransferRequest): Promise<TransferReply>;
  sandbox_registry_connect(req: RegistryConnectRequest): Promise<SandboxReply<{ connection: RegistryConnection }>>;
  sandbox_registry_revoke(project: string, registry: string): Promise<SandboxReply<{ connection: RegistryConnection }>>;
  sandbox_container_create(spec: ContainerSpec, generation: number): Promise<CreateReply>;
  /** One job's current state (the shared jobs strip shows the same job). */
  sandbox_job(job_id: string): Promise<SandboxReply<{ job: SandboxJob }>>;
  sandbox_job_cancel(job_id: string): Promise<SandboxReply<{ job: SandboxJob }>>;
  sandbox_preview(row_id: string): Promise<SandboxReply<{ preview: SandboxPreview }>>;
  /** One path per line, or `data:,` and the escaped text of a dropped file; a later one wins. */
  sandbox_env_file?(path: string): Promise<SandboxAnswer<{ variables: EnvVariable[]; problems: string[] }>>;
  sandbox_build_secrets?(action: "add", name: string, value: string): Promise<SandboxAnswer<{ secrets: string[] }>>;
  /** The app's own file picker. */
  pick_workflow_files?(accept: string, multiple: boolean): Promise<{ ok?: boolean; files?: { path: string }[]; error?: string }>;
}

export interface ApprovedMount {
  id: string;
  /** What the person sees, e.g. "Project folder"; no full path needed. */
  label: string;
  read_only_only?: boolean;
}

export interface RunImageProps {
  api: RunImageApi;
  project: string;
  /** From sandbox_overview. */
  permissions: readonly SandboxPermission[];
  supports: readonly SandboxActionName[];
  generation: number;
  initialRef?: string;
  approvedMounts?: readonly ApprovedMount[];
  defaultLimits?: { memory_mb: number; cpus: number };
  /** Every job update, for the shared jobs strip. */
  onJob?(job: SandboxJob): void;
  /** A new container's row, to select and scroll to. */
  onFocusRow?(row_id: string): void;
  /** Our generation is older than the saved rows: the shell refetches. */
  onStale?(): void;
  /** Unix seconds; tests pin it. */
  now?: () => number;
  pollMs?: number;
}

// ── Pure helpers (tested directly) ──

const TOKEN_PATTERNS: RegExp[] = [
  /\b(gh[pousr]_[A-Za-z0-9]{8,})\b/g,
  /\b(glpat-[A-Za-z0-9_-]{8,})\b/g,
  /\b(dckr_pat_[A-Za-z0-9_-]{8,})\b/g,
  /(Bearer\s+)[A-Za-z0-9._~+/=-]{8,}/gi,
  /((?:password|passwd|token|secret)\s*[=:]\s*)\S+/gi,
];

/** Remove secrets typed this session and anything shaped like a token. */
export function redact(text: string, secrets: Iterable<string> = []): string {
  let out = text;
  for (const s of secrets) if (s && s.length >= 3) out = out.split(s).join("••••");
  for (const re of TOKEN_PATTERNS) {
    out = out.replace(re, (m, lead: string) => (lead && m.startsWith(lead) && lead !== m ? `${lead}••••` : "••••"));
  }
  return out;
}

const KEY_PARTS = new Set(["TOKEN", "SECRET", "PASSWORD", "PASSWD", "PWD", "KEY", "APIKEY", "CREDENTIAL", "CREDENTIALS", "AUTH", "COOKIE", "SESSION"]);

/** Whether a variable's name looks like it holds a key, as the walls judge it (walls/environment.rs). */
export function looksLikeKey(name: string): boolean {
  const upper = name.toUpperCase();
  if (upper === "PWD" || upper === "OLDPWD") return false;
  return upper.split("_").some((part) => KEY_PARTS.has(part)) || /(TOKEN|SECRET|PASSWORD|APIKEY)$/.test(upper) || /^(DATABASE_URL|REDIS_URL|MONGODB_URI)$/.test(upper);
}

/** The saved secret for one variable of a project: another project's DB_PASSWORD is its own. */
export function secretRef(project: string, name: string): string {
  const slug = project.replace(/[^A-Za-z0-9]+/g, "-").replace(/^-+/, "").slice(0, Math.max(1, 62 - name.length));
  return `${slug || "run"}.${name}`;
}

/** `text` without the lines that set one of `names`. */
const withoutNames = (text: string, names: string[]) =>
  text
    .split(/\r?\n/)
    .filter((l) => !names.includes(l.split("=")[0].trim()))
    .join("\n");

export interface RunForm {
  name: string;
  command: string;
  /** One argument per line: no shell splitting or quoting. */
  args: string;
  /** "8080" (free host port) or "18080:8080", one per line. */
  ports: string;
  /** "data:/var/lib/data", one per line. */
  volumes: string;
  mounts: { id: string; guest: string; read_only: boolean }[];
  /** "NAME=value", one per line. */
  env: string;
  /** From env files: names are shown, values never. A typed line wins, as `-e` does in Docker. */
  fileEnv?: Record<string, string>;
  /** Variable name to the saved secret it gets. */
  secrets?: Record<string, string>;
  memory_mb: number;
  cpus: number;
  options?: OptionsForm;
}

export function buildRunSpec(form: RunForm, preview: ImagePreview, project: string): { spec: ContainerSpec; problems: string[] } {
  const problems: string[] = [];
  const ports: PortSpec[] = [];
  for (const l of lines(form.ports)) {
    const m = /^(?:(\d+):)?(\d+)$/.exec(l);
    const host = m ? Number(m[1] ?? 0) : NaN;
    const guest = m ? Number(m[2]) : NaN;
    if (!m || guest < 1 || guest > 65535 || host > 65535 || (host > 0 && host < 1024)) {
      problems.push(`Port "${l}": use 8080 or 18080:8080 (host ports 1024-65535, loopback only).`);
      continue;
    }
    ports.push({ host_ip: "127.0.0.1", host_port: host, guest_port: guest });
  }
  const volumes: ContainerSpec["volumes"] = [];
  for (const l of lines(form.volumes)) {
    const m = /^([A-Za-z0-9][A-Za-z0-9_.-]*):(\/.*)$/.exec(l);
    if (!m) problems.push(`Volume "${l}": use name:/path/in/container (named volumes only).`);
    else volumes.push({ name: m[1], guest: m[2] });
  }
  const env: Record<string, string> = {};
  for (const l of lines(form.env)) {
    const i = l.indexOf("=");
    const k = i > 0 ? l.slice(0, i) : "";
    if (!/^[A-Za-z_][A-Za-z0-9_.-]*$/.test(k)) problems.push(`Environment line ${JSON.stringify(redact(l.split("=")[0]))}: use NAME=value.`);
    else env[k] = l.slice(i + 1);
  }
  const secrets = Object.fromEntries(Object.entries(form.secrets ?? {}).filter(([k]) => !(k in env)));
  for (const [k, v] of Object.entries(form.fileEnv ?? {})) if (!(k in env) && !(k in secrets)) env[k] = v;
  const more = form.options ? buildOptions(form.options) : { options: {}, problems: [] };
  problems.push(...more.problems);
  const workdir = form.options?.workdir.trim();
  const restart = form.options?.restart;
  for (const m of form.mounts) if (!m.guest.startsWith("/")) problems.push(`Mount "${m.id}": the container path must start with /.`);
  if (form.name && !/^[a-z0-9][a-z0-9_.-]*$/i.test(form.name)) problems.push("Name: letters, digits, '.', '_' and '-' only.");
  if (!(form.memory_mb >= 64)) problems.push("Memory: at least 64 MB.");
  if (!(form.cpus > 0)) problems.push("CPUs: more than 0.");
  const command = form.command.trim() ? [form.command.trim()] : null;
  const args = lines(form.args);
  const image = preview.image?.digest ? `${preview.ref.split("@")[0]}@${preview.image.digest}` : preview.ref;
  return {
    spec: {
      project,
      image,
      name: form.name.trim(),
      command,
      args: args.length ? args : null,
      ports,
      volumes,
      mounts: form.mounts.map((m) => ({ ...m })),
      env,
      limits: { memory_mb: form.memory_mb, cpus: form.cpus },
      platform: preview.image?.platform ?? preview.host_platform,
      ...(workdir ? { workdir } : {}),
      ...(restart ? { restart } : {}),
      ...(Object.keys(more.options).length ? { options: more.options } : {}),
      ...(Object.keys(secrets).length ? { secrets } : {}),
    },
    problems,
  };
}

export type ImageAction = "refresh" | "pull" | "import" | "export" | "run";
export interface ActionGate {
  enabled: boolean;
  reason?: string;
}

/** Which buttons work, and in plain words why not. */
export function gateActions(
  preview: ImagePreview | null,
  permissions: readonly SandboxPermission[],
  supports: readonly SandboxActionName[],
): Record<ImageAction, ActionGate> {
  const has = (p: SandboxPermission) => permissions.includes(p);
  const can = (a: SandboxActionName) => supports.includes(a);
  const no = (reason: string): ActionGate => ({ enabled: false, reason });
  const ok: ActionGate = { enabled: true };
  const transfer = !has("transfer")
    ? no("You don't have the transfer right for this project's sandbox.")
    : !can("transfer")
      ? no("This PC's container engine can't move image archives.")
      : null;
  const local = preview?.cached && preview.image;
  return {
    refresh: has("view") ? ok : no("You can't view this sandbox."),
    pull: !has("transfer")
      ? no("You don't have the transfer right for this project's sandbox.")
      : !can("pull")
        ? no("This PC's container engine can't pull images.")
        : !preview
          ? no("Look up an image first.")
          : preview.registry === "offline"
            ? no(local ? "The registry isn't answering; the copy on this PC still runs." : "The registry isn't answering.")
            : preview.registry === "local_only"
              ? no("This image came from an import or build; there is no registry to pull from.")
              : preview.registry === "needs_login"
                ? no("This registry needs a login: connect it below.")
                : ok,
    import: transfer ?? ok,
    export: transfer ?? (local ? ok : no("Only images on this PC can be exported.")),
    run: !has("act")
      ? no("You don't have the right to start containers here.")
      : !can("start")
        ? no("This PC's container engine can't start containers.")
        : !preview
          ? no("Look up an image first.")
          : !preview.platform_ok
            ? no(
                `Built for ${preview.image?.platform ?? "another platform"}; this PC runs ${preview.host_platform}. ` +
                  "Ducky doesn't emulate other CPUs: pick a tag built for this one.",
              )
            : !local && preview.platform_known !== false
              ? no("Not on this PC yet: pull or import it first.")
              : ok,
  };
}

const CODE_WORDS: Record<string, string> = {
  forbidden: "Not allowed",
  unsupported: "Not supported on this PC",
  disconnected: "The container engine isn't answering",
  stale_generation: "The list changed; refreshing",
  not_found: "Not found",
  invalid: "Can't do that",
  busy: "Already in use",
  over_budget: "Not enough room",
  unknown_version: "Ducky needs an update",
};

export function explainRefusal(r: SandboxRefusal, secrets: Iterable<string> = []): string {
  const head = CODE_WORDS[r.code] ?? "Refused";
  const fix = r.fix ? ` ${r.fix}` : r.code === "over_budget" ? " Free disk space or raise the containers budget." : "";
  return redact(`${head}: ${r.error}${fix}`, secrets);
}

export function formatAge(created: number, now: number): string {
  const s = Math.max(0, now - created);
  if (s < 3600) return `${Math.max(1, Math.round(s / 60))} min ago`;
  if (s < 86400) return `${Math.round(s / 3600)} h ago`;
  return `${Math.round(s / 86400)} days ago`;
}

export const formatMb = (mb: number) => (mb >= 1024 ? `${(mb / 1024).toFixed(1)} GB` : `${Math.round(mb)} MB`);

const TERMINAL = new Set<SandboxJob["state"]>(["done", "failed", "cancelled"]);

// ── Component ──

type JobKind = "pull" | "import" | "export" | "run";
interface Tracked {
  kind: JobKind;
  job: SandboxJob;
  row_id?: string;
}

export function RunImage(props: RunImageProps) {
  const { api, project, permissions, supports, generation, onJob, onFocusRow, onStale } = props;
  const now = props.now ?? (() => Math.floor(Date.now() / 1000));
  const pollMs = props.pollMs ?? 1000;
  const approved = props.approvedMounts ?? [];

  const [ref, setRef] = useState(props.initialRef ?? "");
  const [preview, setPreview] = useState<ImagePreview | null>(null);
  const [loading, setLoading] = useState(false);
  const [message, setMessage] = useState<{ kind: "error" | "ok"; text: string } | null>(null);
  const [connection, setConnection] = useState<RegistryConnection | null>(null);
  const [registry, setRegistry] = useState("");
  const [username, setUsername] = useState("");
  const [secret, setSecret] = useState("");
  const [importPath, setImportPath] = useState("");
  const [exportPath, setExportPath] = useState("");
  const [exportStage, setExportStage] = useState<"idle" | "confirm" | "replace">("idle");
  const [conflict, setConflict] = useState<CreateConflict | null>(null);
  const [tracked, setTracked] = useState<Tracked | null>(null);
  const [url, setUrl] = useState("");
  const [form, setForm] = useState<RunForm>({
    name: "",
    command: "",
    args: "",
    ports: "",
    volumes: "",
    mounts: [],
    env: "",
    memory_mb: props.defaultLimits?.memory_mb ?? 2048,
    cpus: props.defaultLimits?.cpus ?? 2,
    options: emptyOptions(),
  });
  /** Read from env files, not in the form yet: the person decides about the keys first. */
  const [readEnv, setReadEnv] = useState<{ variables: EnvVariable[]; problems: string[] } | null>(null);
  const [saveKeys, setSaveKeys] = useState(true);
  const [envBusy, setEnvBusy] = useState(false);
  const [dragOver, setDragOver] = useState(false);
  /** `-P` of a pasted line: the exposed ports join the ones it names once the image is known. */
  const publishAll = useRef(false);

  // Secrets typed this session, in memory only, so any echo in an error gets masked.
  const secrets = useRef(new Set<string>());
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const refuse = useCallback(
    (r: SandboxRefusal) => {
      if (r.code === "stale_generation") onStale?.();
      setMessage({ kind: "error", text: explainRefusal(r, secrets.current) });
    },
    [onStale],
  );

  const lookUp = useCallback(
    async (target: string) => {
      const name = target.trim();
      if (!name) return;
      setLoading(true);
      setMessage(null);
      try {
        const r = await api.sandbox_image_preview(name, project);
        if (!alive.current) return;
        if (!r.ok) {
          refuse(r);
          return;
        }
        setPreview(r.preview);
        setConnection(r.preview.connection ?? null);
        const exposed = r.preview.image?.exposed_ports ?? [];
        const all = publishAll.current;
        if (exposed.length)
          setForm((f) => {
            if (f.ports && !all) return f;
            const named = lines(f.ports);
            const missing = exposed.map(String).filter((p) => !named.some((l) => l.split(":").pop() === p));
            return { ...f, ports: [...named, ...missing].join("\n") };
          });
        publishAll.current = false;
      } catch (e) {
        if (alive.current) setMessage({ kind: "error", text: redact(String((e as Error).message ?? e), secrets.current) });
      } finally {
        if (alive.current) setLoading(false);
      }
    },
    [api, project, refuse],
  );

  useEffect(() => {
    if (props.initialRef) void lookUp(props.initialRef);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // The job that ended. Cancel can be answered while a poll is still out, before React has
  // stopped that poll's effect: its late answer must not bring the job back as running.
  const ended = useRef("");

  const finish = useCallback(
    async (t: Tracked) => {
      ended.current = t.job.id;
      if (t.job.state === "done") {
        if (t.kind === "run" && t.row_id) {
          onFocusRow?.(t.row_id);
          const p = await api.sandbox_preview(t.row_id);
          if (!alive.current) return;
          if (p.ok && p.preview.url) setUrl(p.preview.url);
          setMessage({ kind: "ok", text: p.ok && p.preview.url ? "Running." : "Running; it isn't serving a port yet." });
        } else {
          setMessage({ kind: "ok", text: t.kind === "export" ? "Exported." : t.kind === "pull" ? "Pulled." : "Imported." });
          if (t.kind !== "export") void lookUp(ref);
        }
      } else if (t.job.state === "failed") {
        setMessage({ kind: "error", text: redact(`Failed: ${t.job.error ?? "the job stopped"}`, secrets.current) });
      } else {
        setMessage({ kind: "ok", text: "Cancelled." });
      }
    },
    [api, onFocusRow, lookUp, ref],
  );

  // Follow the tracked job until it ends; stops when the page unmounts.
  useEffect(() => {
    if (!tracked || TERMINAL.has(tracked.job.state)) return;
    let stopped = false;
    const timer = setTimeout(async () => {
      let r: Awaited<ReturnType<typeof api.sandbox_job>>;
      try {
        r = await api.sandbox_job(tracked.job.id);
      } catch (e) {
        // A failed poll ends the follow: the page is no longer busy and says why.
        if (stopped || !alive.current) return;
        setMessage({ kind: "error", text: `Could not check the job: ${String((e as Error)?.message ?? e)}` });
        setTracked(null);
        return;
      }
      if (stopped || !alive.current || ended.current === tracked.job.id) return;
      if (!r.ok) {
        refuse(r);
        setTracked(null);
        return;
      }
      const next = { ...tracked, job: r.job };
      onJob?.(r.job);
      setTracked(next);
      if (TERMINAL.has(r.job.state)) void finish(next);
    }, pollMs);
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [tracked, api, pollMs, onJob, refuse, finish]);

  const startJob = (t: Tracked) => {
    onJob?.(t.job);
    setUrl("");
    setTracked(t);
    if (TERMINAL.has(t.job.state)) void finish(t);
  };

  const gates = useMemo(() => gateActions(preview, permissions, supports), [preview, permissions, supports]);
  const busy = !!tracked && !TERMINAL.has(tracked.job.state);

  const transfer = async (direction: ImageTransferRequest["direction"], host_path: string, overwrite = false) => {
    setMessage(null);
    let r: Awaited<ReturnType<typeof api.sandbox_image_transfer>>;
    try {
      r = await api.sandbox_image_transfer({ direction, ref: preview?.ref ?? ref.trim(), project, host_path, overwrite });
    } catch (e) {
      if (alive.current) setMessage({ kind: "error", text: `Could not start it: ${String((e as Error)?.message ?? e)}` });
      return;
    }
    if (!alive.current) return;
    if (!r.ok) {
      if (direction === "export" && r.exists) {
        setExportStage("replace");
        return;
      }
      refuse(r);
      return;
    }
    if (direction === "export") setExportStage("idle");
    startJob({ kind: direction, job: r.job });
  };

  const { spec, problems } = useMemo(
    () => (preview ? buildRunSpec(form, preview, project) : { spec: null, problems: [] as string[] }),
    [form, preview, project],
  );

  const run = async (override?: Partial<RunForm>) => {
    if (!preview) return;
    const built = override ? buildRunSpec({ ...form, ...override }, preview, project) : { spec, problems };
    if (!built.spec || built.problems.length) return;
    setMessage(null);
    setConflict(null);
    const r = await api.sandbox_container_create(built.spec, generation);
    if (!alive.current) return;
    if (!r.ok) {
      if (r.conflict) setConflict(r.conflict);
      refuse(r);
      return;
    }
    startJob({ kind: "run", job: r.job, row_id: r.row_id });
  };

  const retryWithSuggestion = () => {
    if (!conflict) return;
    let override: Partial<RunForm>;
    if (conflict.field === "name") override = { name: conflict.suggestion };
    else {
      const ports = lines(form.ports)
        .map((l) => {
          const [h, g] = l.includes(":") ? l.split(":") : ["", l];
          return h === conflict.value || (!h && g === conflict.value) ? `${conflict.suggestion}:${g}` : l;
        })
        .join("\n");
      override = { ports };
    }
    setForm((f) => ({ ...f, ...override }));
    void run(override);
  };

  const connect = async (e: FormEvent) => {
    e.preventDefault();
    const typed = secret;
    setSecret(""); // gone from the form at once, whatever the answer
    if (!typed || !registry.trim()) return;
    secrets.current.add(typed);
    const r = await api.sandbox_registry_connect({ project, registry: registry.trim(), username: username.trim(), secret: typed });
    if (!alive.current) return;
    if (!r.ok) {
      refuse(r);
      return;
    }
    setConnection(r.connection);
    setMessage({ kind: "ok", text: `Connected to ${r.connection.registry} for ${r.connection.project}.` });
    if (preview) void lookUp(preview.ref);
  };

  const revoke = async () => {
    if (!connection) return;
    const r = await api.sandbox_registry_revoke(project, connection.registry);
    if (!alive.current) return;
    if (!r.ok) {
      refuse(r);
      return;
    }
    setConnection(null);
    setMessage({ kind: "ok", text: `Signed out of ${r.connection.registry}; its saved login is deleted.` });
  };

  const cancel = async () => {
    if (!tracked) return;
    const r = await api.sandbox_job_cancel(tracked.job.id);
    if (!alive.current) return;
    if (!r.ok) {
      refuse(r);
      return;
    }
    const next = { ...tracked, job: r.job };
    onJob?.(r.job);
    setTracked(next);
    if (TERMINAL.has(r.job.state)) void finish(next);
  };

  const pick = (target: string) => {
    setRef(target);
    void lookUp(target);
  };

  /** A pasted line into the form; what the form can't show as it was comes back as notes. */
  const applyReading = (r: RunLineReading): string[] => {
    const args = r.args ?? [];
    const typed = Object.entries(r.env).filter(([, v]) => !/[\r\n]/.test(v));
    const hidden = Object.entries(r.env).filter(([, v]) => /[\r\n]/.test(v));
    publishAll.current = r.publish_all;
    setConflict(null);
    setForm((f) => ({
      ...f,
      name: r.name,
      command: "",
      args: args.join("\n"),
      ports: r.ports.map((p) => (p.host_port ? `${p.host_port}:${p.guest_port}` : String(p.guest_port))).join("\n"),
      volumes: r.volumes.map((v) => `${v.name}:${v.guest}`).join("\n"),
      mounts: [],
      env: typed.map(([k, v]) => `${k}=${v}`).join("\n"),
      fileEnv: Object.fromEntries(hidden),
      secrets: {},
      memory_mb: r.memory_mb ?? f.memory_mb,
      cpus: r.cpus ?? f.cpus,
      options: optionsToForm(r.options, r.workdir, r.restart),
    }));
    if (r.image) pick(r.image);
    const same = lines(args.join("\n"));
    const kept = same.length === args.length && same.every((a, i) => a === args[i]);
    return kept ? [] : ["Check the arguments: one of them is empty or has a line break, which the form can't hold."];
  };

  /** Saves values as secrets; the names that were saved, or null when one was refused. */
  const saveAsSecrets = async (values: Record<string, string>): Promise<Record<string, string> | null> => {
    const saved: Record<string, string> = {};
    for (const [name, value] of Object.entries(values)) {
      secrets.current.add(value); // masked in any error from here on
      const target = secretRef(project, name);
      let r: SandboxAnswer<{ secrets: string[] }> | undefined;
      try {
        r = await api.sandbox_build_secrets?.("add", target, value);
      } catch (e) {
        r = { ok: false, code: "disconnected", error: String((e as Error)?.message ?? e) };
      }
      if (!alive.current || !r) return null;
      if (!r.ok) {
        refuse(r);
        return null;
      }
      saved[name] = target;
    }
    return saved;
  };

  const typedKeys = lines(form.env)
    .filter((l) => l.includes("="))
    .map((l) => ({ name: l.split("=")[0], value: l.slice(l.indexOf("=") + 1) }))
    .filter((v) => v.value && looksLikeKey(v.name));
  const saveTyped = async () => {
    setEnvBusy(true);
    const saved = await saveAsSecrets(Object.fromEntries(typedKeys.map((v) => [v.name, v.value])));
    if (!alive.current) return;
    setEnvBusy(false);
    if (saved) setForm((f) => ({ ...f, env: withoutNames(f.env, Object.keys(saved)), secrets: { ...f.secrets, ...saved } }));
  };

  const loadEnv = async (sources: string[]) => {
    if (!sources.length || !api.sandbox_env_file) return;
    setMessage(null);
    setEnvBusy(true);
    try {
      const r = await api.sandbox_env_file(sources.join("\n"));
      if (!alive.current) return;
      if (!r.ok) refuse(r);
      else {
        for (const v of r.variables) if (v.secret) secrets.current.add(v.value);
        setSaveKeys(true);
        setReadEnv({ variables: r.variables, problems: r.problems });
      }
    } catch (e) {
      if (alive.current) setMessage({ kind: "error", text: `Could not read it: ${String((e as Error)?.message ?? e)}` });
    } finally {
      if (alive.current) setEnvBusy(false);
    }
  };

  const pickEnv = async () => {
    try {
      const r = await api.pick_workflow_files?.("any", true);
      if (!alive.current || !r) return;
      if (r.error) setMessage({ kind: "error", text: r.error });
      else await loadEnv((r.files ?? []).map((f) => f.path));
    } catch (e) {
      if (alive.current) setMessage({ kind: "error", text: `Could not open the file picker: ${String((e as Error)?.message ?? e)}` });
    }
  };

  /** A dropped file has no path in the page: its text goes to the same reader. */
  const dropEnv = async (files: File[]) => {
    if (files.some((f) => f.size > 1024 * 1024)) {
      setMessage({ kind: "error", text: "That file is too big for an env file (1 MB at most)." });
      return;
    }
    const texts = await Promise.all(files.map((f) => f.text())).catch(() => null);
    if (!alive.current) return;
    if (texts) await loadEnv(texts.map((t) => `data:,${encodeURIComponent(t)}`));
    else setMessage({ kind: "error", text: "The dropped file could not be read." });
  };

  const takeEnv = async () => {
    if (!readEnv) return;
    const keys = saveKeys && api.sandbox_build_secrets ? readEnv.variables.filter((v) => v.secret && v.value) : [];
    setEnvBusy(true);
    const saved = await saveAsSecrets(Object.fromEntries(keys.map((v) => [v.name, v.value])));
    if (!alive.current) return;
    setEnvBusy(false);
    if (!saved) return;
    setForm((f) => {
      const fileEnv = { ...f.fileEnv };
      const refs = { ...f.secrets };
      for (const v of readEnv.variables) {
        delete fileEnv[v.name];
        delete refs[v.name];
        if (v.name in saved) refs[v.name] = saved[v.name];
        else fileEnv[v.name] = v.value;
      }
      return { ...f, fileEnv, secrets: refs };
    });
    const count = Object.keys(saved).length;
    const read = readEnv.variables.length;
    setMessage({ kind: "ok", text: `${read} variable${read === 1 ? "" : "s"} read, ${count} saved as secret${count === 1 ? "" : "s"}.` });
    setReadEnv(null);
  };

  const dropName = (name: string) =>
    setForm((f) => {
      const fileEnv = { ...f.fileEnv };
      const refs = { ...f.secrets };
      delete fileEnv[name];
      delete refs[name];
      return { ...f, fileEnv, secrets: refs };
    });

  const keyCount = readEnv?.variables.filter((v) => v.secret && v.value).length ?? 0;
  const hiddenNames = [...Object.keys(form.secrets ?? {}).map((name) => ({ name, saved: true })), ...Object.keys(form.fileEnv ?? {}).map((name) => ({ name, saved: false }))];
  const envPart = api.sandbox_env_file && (
    <div
      className={parts.env}
      role="group"
      aria-label="Env files"
      data-over={dragOver}
      onDragOver={(e) => {
        e.preventDefault();
        setDragOver(true);
      }}
      onDragLeave={() => setDragOver(false)}
      onDrop={(e) => {
        e.preventDefault();
        setDragOver(false);
        void dropEnv([...e.dataTransfer.files]);
      }}
    >
      <div className={parts.row}>
        {api.pick_workflow_files && (
          <button type="button" disabled={envBusy} onClick={() => void pickEnv()}>
            Load an env file
          </button>
        )}
        <span className={parts.help}>Or drop .env files here. With several, a later one wins; a line typed above wins over them.</span>
      </div>
      {readEnv && (
        <>
          <span>{readEnv.variables.length ? `Read: ${readEnv.variables.map((v) => v.name).join(", ")}` : "No variables in there."}</span>
          {readEnv.problems.map((p) => (
            <span key={p} className={parts.error}>
              {p}
            </span>
          ))}
          <div className={parts.row}>
            {keyCount > 0 && api.sandbox_build_secrets && (
              <label>
                <input type="checkbox" checked={saveKeys} onChange={(e) => setSaveKeys(e.target.checked)} />
                Save the {keyCount} that look{keyCount === 1 ? "s" : ""} like a key as secrets
              </label>
            )}
            <button type="button" disabled={envBusy || !readEnv.variables.length} onClick={() => void takeEnv()}>
              Use them
            </button>
            <button type="button" disabled={envBusy} onClick={() => setReadEnv(null)}>
              Discard
            </button>
          </div>
        </>
      )}
      {hiddenNames.length > 0 && (
        <div className={parts.chips}>
          {hiddenNames.map(({ name, saved }) => (
            <span key={name} className={parts.chip}>
              {name} {saved ? "(saved secret)" : "(value hidden)"}{" "}
              <button type="button" aria-label={`Remove ${name}`} onClick={() => dropName(name)}>
                ×
              </button>
            </span>
          ))}
        </div>
      )}
    </div>
  );

  const img = preview?.image ?? null;
  const notes: { warn: boolean; text: string }[] = [];
  if (preview && img && !img.has_shell)
    notes.push({ warn: false, text: "No shell inside: it runs its packaged command directly, so terminals and shell commands won't open." });
  if (preview && !preview.platform_ok) notes.push({ warn: true, text: gates.run.reason ?? "" });
  if (preview?.platform_known === false)
    notes.push({ warn: false, text: "Its platform is checked when the image is pulled: Run pulls it first." });
  if (preview?.registry === "offline" && preview.cached)
    notes.push({ warn: false, text: "The registry isn't answering; Run uses the copy already on this PC." });

  const gateButton = (a: ImageAction, label: string, onClick: () => void, extraDisabled = false) => {
    const g = gates[a];
    const id = `runimage-why-${a}`;
    return (
      <span className={styles.action}>
        <button type="button" disabled={!g.enabled || busy || extraDisabled} onClick={onClick} aria-describedby={g.reason ? id : undefined}>
          {label}
        </button>
        {g.reason && (
          <span id={id} className={styles.why}>
            {g.reason}
          </span>
        )}
      </span>
    );
  };

  const setMount = (id: string, on: boolean) =>
    setForm((f) => ({
      ...f,
      mounts: on
        ? [...f.mounts, { id, guest: `/mnt/${id}`, read_only: true }]
        : f.mounts.filter((m) => m.id !== id),
    }));

  return (
    <section className={styles.root} aria-label="Image">
      <form
        className={styles.lookup}
        onSubmit={(e) => {
          e.preventDefault();
          void lookUp(ref);
        }}
      >
        <label>
          Image
          <input value={ref} onChange={(e) => setRef(e.target.value)} placeholder="nginx:1.27 or ghcr.io/org/app:tag" />
        </label>
        <button type="submit" disabled={loading || !ref.trim()}>
          Look up
        </button>
      </form>

      <HubSearch api={api} onPick={pick} />
      <PasteRunLine
        api={api}
        onReading={applyReading}
        onVolume={(name, guest) => setForm((f) => ({ ...f, volumes: [...lines(f.volumes), `${name}:${guest}`].join("\n") }))}
        onEnvFile={api.pick_workflow_files && api.sandbox_env_file ? () => void pickEnv() : undefined}
      />
      {!preview && readEnv && envPart}

      {loading && <p role="status">Looking it up…</p>}

      {preview && (
        <dl className={styles.facts} aria-label="Image facts">
          <dt>Digest</dt>
          <dd title={img?.digest}>{img ? img.digest.slice(0, 19) : "not on this PC"}</dd>
          <dt>Tags</dt>
          <dd>{img?.tags.join(", ") || "none"}</dd>
          <dt>Origin</dt>
          <dd>{img ? img.origin : preview.registry === "local_only" ? "local" : "registry"}</dd>
          <dt>Platform</dt>
          <dd>{img?.platform ?? "unknown"}</dd>
          <dt>Used by</dt>
          <dd>{img ? `${img.containers} container${img.containers === 1 ? "" : "s"}` : "none"}</dd>
          <dt>Age</dt>
          <dd>{img ? formatAge(img.created, now()) : "unknown"}</dd>
          <dt>Disk</dt>
          <dd>{img ? `${formatMb(img.size_mb)} + about ${formatMb(img.disk_estimate_mb)} per container` : "unknown"}</dd>
        </dl>
      )}

      {notes.map((n) => (
        <p key={n.text} className={n.warn ? styles.warn : styles.note} role="note">
          {n.text}
        </p>
      ))}

      <div className={styles.actions} role="toolbar" aria-label="Image actions">
        {gateButton("refresh", "Refresh", () => void lookUp(preview?.ref ?? ref), !ref.trim())}
        {gateButton("pull", "Pull", () => void transfer("pull", ""))}
        {gateButton("export", "Export", () => setExportStage("confirm"), !exportPath.trim())}
      </div>

      <div className={styles.paths}>
        <label>
          Import from archive
          <input value={importPath} onChange={(e) => setImportPath(e.target.value)} placeholder="image.tar" />
        </label>
        {gateButton("import", "Import", () => void transfer("import", importPath.trim()), !importPath.trim())}
        <label>
          Export to
          <input
            value={exportPath}
            onChange={(e) => {
              setExportPath(e.target.value);
              setExportStage("idle");
            }}
            placeholder="image.tar"
          />
        </label>
      </div>

      {exportStage !== "idle" && (
        <div role="alertdialog" aria-label="Confirm export" className={styles.confirm}>
          <p>
            {exportStage === "confirm"
              ? `Write ${preview?.ref ?? ref} to ${exportPath.trim()}?`
              : `A file is already at ${exportPath.trim()}. Replace it?`}
          </p>
          <button type="button" onClick={() => void transfer("export", exportPath.trim(), exportStage === "replace")}>
            {exportStage === "confirm" ? "Export" : "Replace"}
          </button>
          <button type="button" onClick={() => setExportStage("idle")}>
            Keep it
          </button>
        </div>
      )}

      <section className={styles.registry} aria-label="Registry login">
        {connection && connection.state === "connected" ? (
          <p>
            Signed in to <strong>{connection.registry}</strong> as {connection.username} for {connection.project}.{" "}
            <button type="button" onClick={() => void revoke()}>
              Revoke
            </button>
          </p>
        ) : (
          <form onSubmit={(e) => void connect(e)} autoComplete="off">
            <label>
              Registry
              <input value={registry} onChange={(e) => setRegistry(e.target.value)} placeholder="ghcr.io" />
            </label>
            <label>
              User
              <input value={username} onChange={(e) => setUsername(e.target.value)} />
            </label>
            <label>
              Token
              <input type="password" autoComplete="new-password" value={secret} onChange={(e) => setSecret(e.target.value)} />
            </label>
            <button type="submit" disabled={!registry.trim() || !secret}>
              Connect
            </button>
            <span className={styles.why}>Kept on this PC{project ? ` for ${plainName(project)}` : ""} only; never shown in chat.</span>
          </form>
        )}
      </section>

      {preview && (
        <form
          className={styles.run}
          aria-label="Run"
          onSubmit={(e) => {
            e.preventDefault();
            void run();
          }}
        >
          <label>
            Name
            <input value={form.name} onChange={(e) => setForm({ ...form, name: e.target.value })} placeholder="auto" />
          </label>
          <label>
            Command
            <input
              value={form.command}
              onChange={(e) => setForm({ ...form, command: e.target.value })}
              placeholder={img?.default_command.length ? `image default: ${img.default_command.join(" ")}` : "image default"}
            />
          </label>
          <label>
            Arguments (one per line)
            <textarea value={form.args} onChange={(e) => setForm({ ...form, args: e.target.value })} rows={2} />
          </label>
          <label>
            Ports (8080, or 18080:8080)
            <textarea value={form.ports} onChange={(e) => setForm({ ...form, ports: e.target.value })} rows={2} />
          </label>
          <label>
            Named volumes (name:/path)
            <textarea value={form.volumes} onChange={(e) => setForm({ ...form, volumes: e.target.value })} rows={2} />
          </label>
          <fieldset>
            <legend>Approved folders</legend>
            {approved.length === 0 && <span className={styles.why}>No folders approved for this project.</span>}
            {approved.map((m) => {
              const on = form.mounts.find((x) => x.id === m.id);
              return (
                <div key={m.id} className={styles.mount}>
                  <label>
                    <input type="checkbox" checked={!!on} onChange={(e) => setMount(m.id, e.target.checked)} />
                    {m.label}
                  </label>
                  {on && (
                    <>
                      <input
                        aria-label={`${m.label} path in container`}
                        value={on.guest}
                        onChange={(e) =>
                          setForm({ ...form, mounts: form.mounts.map((x) => (x.id === m.id ? { ...x, guest: e.target.value } : x)) })
                        }
                      />
                      <label>
                        <input
                          type="checkbox"
                          checked={on.read_only}
                          disabled={m.read_only_only}
                          onChange={(e) =>
                            setForm({
                              ...form,
                              mounts: form.mounts.map((x) => (x.id === m.id ? { ...x, read_only: e.target.checked } : x)),
                            })
                          }
                        />
                        read-only
                      </label>
                    </>
                  )}
                </div>
              );
            })}
          </fieldset>
          <label>
            Environment (NAME=value)
            <textarea value={form.env} onChange={(e) => setForm({ ...form, env: e.target.value })} rows={2} />
          </label>
          {typedKeys.length > 0 && api.sandbox_build_secrets && (
            <p className={styles.note} role="note">
              {typedKeys.map((v) => v.name).join(", ")} look{typedKeys.length === 1 ? "s" : ""} like a key.{" "}
              <button type="button" disabled={envBusy} onClick={() => void saveTyped()}>
                Save as secret
              </button>
            </p>
          )}
          {envPart}
          <label>
            Memory MB
            <input type="number" value={form.memory_mb} onChange={(e) => setForm({ ...form, memory_mb: Number(e.target.value) })} />
          </label>
          <label>
            CPUs
            <input type="number" step="0.5" value={form.cpus} onChange={(e) => setForm({ ...form, cpus: Number(e.target.value) })} />
          </label>
          <RunOptions
            value={form.options ?? emptyOptions()}
            onChange={(options) => setForm((f) => ({ ...f, options }))}
            command={spec ? () => toRunLine({ ...spec, image: preview.ref }) : undefined}
          />

          {spec && (
            <dl className={styles.preview} aria-label="What will run">
              <dt>Command</dt>
              <dd>{spec.command ? spec.command.join(" ") : `image default${img?.default_command.length ? `: ${img.default_command.join(" ")}` : ""}`}</dd>
              <dt>Arguments</dt>
              <dd>{spec.args ? spec.args.join(" · ") : "image default"}</dd>
              <dt>Ports</dt>
              <dd>
                {spec.ports.length
                  ? spec.ports.map((p) => `127.0.0.1:${p.host_port || "free"} → ${p.guest_port}`).join(", ")
                  : "none"}
              </dd>
              <dt>Volumes</dt>
              <dd>{spec.volumes.map((v) => `${v.name} → ${v.guest}`).join(", ") || "none"}</dd>
              <dt>Folders</dt>
              <dd>
                {spec.mounts
                  .map((m) => `${approved.find((a) => a.id === m.id)?.label ?? m.id} → ${m.guest}${m.read_only ? " (read-only)" : ""}`)
                  .join(", ") || "none"}
              </dd>
              <dt>Environment</dt>
              <dd>{[...Object.keys(spec.env), ...Object.keys(spec.secrets ?? {}).map((name) => `${name} (secret)`)].join(", ") || "none"}</dd>
              <dt>Limits</dt>
              <dd>
                {formatMb(spec.limits.memory_mb)}, {spec.limits.cpus} CPU
              </dd>
            </dl>
          )}

          {problems.length > 0 && (
            <ul className={styles.problems} aria-label="Fix before running">
              {problems.map((p) => (
                <li key={p}>{p}</li>
              ))}
            </ul>
          )}

          <div className={styles.actions}>{gateButton("run", "Run", () => void run(), problems.length > 0)}</div>
        </form>
      )}

      {conflict && (
        <p className={styles.warn} role="note">
          {conflict.field === "name" ? `The name ${conflict.value} is taken.` : `Port ${conflict.value} is in use.`}{" "}
          <button type="button" onClick={retryWithSuggestion} disabled={busy}>
            Use {conflict.suggestion} and retry
          </button>
        </p>
      )}

      {tracked && (
        <p className={styles.job} role="status" aria-label="Job">
          {tracked.kind}: {tracked.job.state}
          {typeof tracked.job.progress === "number" ? ` ${Math.round(tracked.job.progress * 100)}%` : ""}
          {busy && (
            <button type="button" onClick={() => void cancel()}>
              Cancel
            </button>
          )}
        </p>
      )}

      {url && (
        <p className={styles.ok}>
          Open{" "}
          <a href={url} target="_blank" rel="noreferrer">
            {url}
          </a>
        </p>
      )}

      {message && (
        <p className={message.kind === "error" ? styles.error : styles.ok} role={message.kind === "error" ? "alert" : "status"}>
          {message.text}
        </p>
      )}
    </section>
  );
}

export default RunImage;

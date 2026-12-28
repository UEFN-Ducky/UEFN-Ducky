// The run form's rarer half: 'More options' (every safe option of docker run, one line of help
// each), 'Paste a docker run command' and the way back, 'Copy as command'. The backend reads a
// pasted line and checks every option (sandbox/run_line.rs, run_options.rs); nothing runs here.
import { useState } from "react";
import type { SandboxAnswer, SandboxRefusal } from "../../types/panel";
import { copyText } from "../../utils/copyText";
import styles from "./RunOptions.module.css";

// ── What the backend reads and answers ──

/** `RunOptions` of sandbox/run_options.rs: sizes in MB, times in seconds; only what is set. */
export interface RunOptionsValue {
  /** Absent or null keeps the image's; [] clears it. */
  entrypoint?: string[] | null;
  user?: string;
  group_add?: string[];
  hostname?: string;
  init?: boolean;
  read_only?: boolean;
  tmpfs?: { path: string; size: number }[];
  shm_size?: number;
  ulimits?: { name: string; soft: number; hard: number }[];
  stop_signal?: string;
  stop_timeout?: number | null;
  labels?: Record<string, string>;
  dns?: string[];
  dns_search?: string[];
  dns_option?: string[];
  add_host?: string[];
  health?: {
    command: string;
    interval?: number;
    timeout?: number;
    retries?: number;
    start_period?: number;
    start_interval?: number;
  } | null;
  no_healthcheck?: boolean;
  cap_drop?: string[];
  memory_reservation?: number;
  platform?: string;
  tty?: boolean;
  stdin_open?: boolean;
  remove_after?: boolean;
  expose?: string[];
  sysctls?: Record<string, string>;
}

export interface LineSaid {
  flag: string;
  why: string;
}

export interface LineQuestion {
  flag: string;
  kind: "folder" | "env_file" | "label_file";
  source: string;
  guest: string;
  ask: string;
}

/** `Reading` of sandbox/run_line.rs. */
export interface RunLineReading {
  image: string;
  name: string;
  args: string[] | null;
  workdir: string;
  ports: { host_ip: string; host_port: number; guest_port: number }[];
  publish_all: boolean;
  volumes: { name: string; guest: string }[];
  env: Record<string, string>;
  secret_names: string[];
  memory_mb: number | null;
  cpus: number | null;
  restart: string;
  start_with_ducky: boolean;
  options: RunOptionsValue;
  taken: string[];
  refused: LineSaid[];
  left_out: LineSaid[];
  questions: LineQuestion[];
  open: { flag: string; name: string; text: string }[];
  notes: string[];
}

/** The calls these parts make; the adapter stands in sandboxApi.ts. */
export interface RunOptionsApi {
  sandbox_run_line?(line: string): Promise<SandboxAnswer<{ reading: RunLineReading }>>;
}

// ── The fields as typed ──

/** Each field as text, one entry per line where there can be several. */
export interface OptionsForm {
  workdir: string;
  entrypoint: string;
  /** Start without the image's entry point. */
  no_entrypoint: boolean;
  user: string;
  group_add: string;
  hostname: string;
  restart: string;
  remove_after: boolean;
  init: boolean;
  tty: boolean;
  stdin_open: boolean;
  read_only: boolean;
  tmpfs: string;
  shm_size: string;
  memory_reservation: string;
  ulimits: string;
  stop_signal: string;
  stop_timeout: string;
  health_command: string;
  health_interval: string;
  health_timeout: string;
  health_retries: string;
  health_start_period: string;
  health_start_interval: string;
  no_healthcheck: boolean;
  dns: string;
  dns_search: string;
  dns_option: string;
  add_host: string;
  expose: string;
  sysctls: string;
  cap_drop: string;
  labels: string;
}

type TextField = { [K in keyof OptionsForm]: OptionsForm[K] extends string ? K : never }[keyof OptionsForm];
type FlagField = Exclude<keyof OptionsForm, TextField>;
type Field =
  | { key: TextField; label: string; help: string; kind: "text" | "lines" | "number"; hint?: string }
  | { key: "restart"; label: string; help: string; kind: "restart" }
  | { key: FlagField; label: string; help: string; kind: "flag" };

const GROUPS: { title: string; fields: Field[] }[] = [
  {
    title: "Start and stop",
    fields: [
      { key: "workdir", label: "Work folder", kind: "text", hint: "/app", help: "The folder the command starts in." },
      { key: "entrypoint", label: "Entry point", kind: "lines", hint: "/docker-entrypoint.sh", help: "Runs instead of the image's own; one word per line." },
      { key: "no_entrypoint", label: "No entry point", kind: "flag", help: "Runs the command as it is, without the image's entry point." },
      { key: "restart", label: "Start again", kind: "restart", help: "What happens when it ends or Ducky starts." },
      { key: "remove_after", label: "Remove when it ends", kind: "flag", help: "The container is deleted once it stops; volumes stay." },
      { key: "stop_signal", label: "Stop signal", kind: "text", hint: "SIGTERM", help: "What the program is sent to stop it." },
      { key: "stop_timeout", label: "Stop timeout (s)", kind: "number", hint: "10", help: "How long it may take to stop, up to 120." },
      { key: "init", label: "Clean up child processes", kind: "flag", help: "A small first process collects the ones that ended." },
      { key: "tty", label: "Terminal", kind: "flag", help: "For programs that want a terminal, like a shell." },
      { key: "stdin_open", label: "Keep input open", kind: "flag", help: "The program waits for input instead of ending." },
    ],
  },
  {
    title: "User and files",
    fields: [
      { key: "user", label: "Run as user", kind: "text", hint: "1000:1000", help: "A name or number, with a group when wanted." },
      { key: "group_add", label: "Extra groups", kind: "lines", hint: "video", help: "Groups the user is in too; one per line." },
      { key: "read_only", label: "Read-only root", kind: "flag", help: "The image's files can't be changed while it runs." },
      { key: "tmpfs", label: "Memory folders (path MB)", kind: "lines", hint: "/tmp 64", help: "Folders in memory, empty at each start; they count in its memory." },
      { key: "cap_drop", label: "Take rights away", kind: "lines", hint: "ALL", help: "Linux capabilities it does without." },
    ],
  },
  {
    title: "Health check",
    fields: [
      { key: "health_command", label: "Check command", kind: "text", hint: "curl -f http://localhost/ || exit 1", help: "Run again and again; it counts as healthy when it succeeds." },
      { key: "health_interval", label: "Check every (s)", kind: "number", hint: "30", help: "The time between two checks." },
      { key: "health_timeout", label: "Check timeout (s)", kind: "number", hint: "30", help: "A check that takes longer has failed." },
      { key: "health_retries", label: "Failed checks", kind: "number", hint: "3", help: "This many in a row make it unhealthy." },
      { key: "health_start_period", label: "Start period (s)", kind: "number", hint: "0", help: "Failures in this time don't count." },
      { key: "health_start_interval", label: "Check while starting (s)", kind: "number", hint: "5", help: "The time between checks until the first one succeeds." },
      { key: "no_healthcheck", label: "No health check", kind: "flag", help: "Turns the image's own check off." },
    ],
  },
  {
    title: "Network",
    fields: [
      { key: "hostname", label: "Host name", kind: "text", hint: "db", help: "What the container calls itself." },
      { key: "add_host", label: "Extra hosts", kind: "lines", hint: "db:10.0.0.5", help: "A name and its address; one per line." },
      { key: "expose", label: "Exposed ports", kind: "lines", hint: "9000", help: "Named for other containers, not opened on this PC." },
      { key: "dns", label: "DNS servers", kind: "lines", hint: "1.1.1.1", help: "Asked instead of the usual ones; at most 3." },
      { key: "dns_search", label: "Search domains", kind: "lines", hint: "example.com", help: "Added to short names." },
      { key: "dns_option", label: "DNS options", kind: "lines", hint: "ndots:2", help: "Settings of the name lookup." },
      { key: "sysctls", label: "Network settings", kind: "lines", hint: "net.core.somaxconn=1024", help: "Kernel settings of its own network (net.* only)." },
    ],
  },
  {
    title: "Limits and labels",
    fields: [
      { key: "shm_size", label: "Shared memory (MB)", kind: "number", hint: "64", help: "For databases and browsers; up to 1024, within its memory." },
      { key: "memory_reservation", label: "Reserved memory (MB)", kind: "number", hint: "256", help: "What it should keep when memory gets short." },
      { key: "ulimits", label: "Process limits", kind: "lines", hint: "nofile=1024:65536", help: "nofile, nproc or core: the usual and the highest value." },
      { key: "labels", label: "Labels", kind: "lines", hint: "team=web", help: "Notes on the container; one name=value per line." },
    ],
  },
];

const FIELDS = GROUPS.flatMap((g) => g.fields);

export const RESTART_RULES: { value: string; label: string }[] = [
  { value: "", label: "Never" },
  { value: "on-failure", label: "After a failure" },
  { value: "unless-stopped", label: "Start with Ducky, unless I stopped it" },
  { value: "always", label: "Always start with Ducky" },
];

export const emptyOptions = (): OptionsForm =>
  Object.fromEntries(FIELDS.map((f) => [f.key, f.kind === "flag" ? false : ""])) as unknown as OptionsForm;

/** The filled lines of a text field. */
export const lines = (text: string): string[] =>
  text
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);

/** The typed fields as the backend takes them; only what is set. What a value may be is checked
 * there, here only that it can be read. */
export function buildOptions(form: OptionsForm): { options: RunOptionsValue; problems: string[] } {
  const problems: string[] = [];
  const options: RunOptionsValue = {};
  const number = (key: TextField): number | undefined => {
    const text = form[key].trim();
    if (!text) return undefined;
    if (/^\d{1,9}$/.test(text)) return Number(text);
    problems.push(`${FIELDS.find((f) => f.key === key)?.label ?? key}: use a whole number.`);
    return undefined;
  };
  const pairs = (key: TextField, label: string): Record<string, string> => {
    const out: Record<string, string> = {};
    for (const l of lines(form[key])) {
      const i = l.indexOf("=");
      if (i > 0) out[l.slice(0, i)] = l.slice(i + 1);
      else problems.push(`${label} "${l}": use name=value.`);
    }
    return out;
  };

  const entry = lines(form.entrypoint);
  if (form.no_entrypoint && entry.length) problems.push("Choose one: an entry point of your own, or none.");
  else if (form.no_entrypoint) options.entrypoint = [];
  else if (entry.length) options.entrypoint = entry;

  for (const key of ["user", "hostname", "stop_signal"] as const) if (form[key].trim()) options[key] = form[key].trim();
  for (const key of ["group_add", "dns", "dns_search", "dns_option", "add_host", "cap_drop", "expose"] as const) {
    const list = lines(form[key]);
    if (list.length) options[key] = list;
  }
  for (const key of ["init", "read_only", "no_healthcheck", "tty", "stdin_open", "remove_after"] as const) if (form[key]) options[key] = true;
  for (const key of ["shm_size", "memory_reservation", "stop_timeout"] as const) {
    const n = number(key);
    if (n !== undefined) options[key] = n;
  }

  const tmpfs: NonNullable<RunOptionsValue["tmpfs"]> = [];
  for (const l of lines(form.tmpfs)) {
    const m = /^(\/\S*)(?:\s+(\d{1,9})(?:\s*MB)?)?$/i.exec(l);
    if (m) tmpfs.push({ path: m[1], size: Number(m[2] ?? 0) });
    else problems.push(`Memory folder "${l}": use /path and its MB, like /tmp 64.`);
  }
  if (tmpfs.length) options.tmpfs = tmpfs;

  const ulimits: NonNullable<RunOptionsValue["ulimits"]> = [];
  for (const l of lines(form.ulimits)) {
    const m = /^([a-z]+)=(\d{1,16})(?::(\d{1,16}))?$/.exec(l);
    if (m) ulimits.push({ name: m[1], soft: Number(m[2]), hard: Number(m[3] ?? m[2]) });
    else problems.push(`Process limit "${l}": use nofile=1024:65536.`);
  }
  if (ulimits.length) options.ulimits = ulimits;

  const labels = pairs("labels", "Label");
  if (Object.keys(labels).length) options.labels = labels;
  const sysctls = pairs("sysctls", "Network setting");
  if (Object.keys(sysctls).length) options.sysctls = sysctls;

  const times = {
    interval: number("health_interval"),
    timeout: number("health_timeout"),
    retries: number("health_retries"),
    start_period: number("health_start_period"),
    start_interval: number("health_start_interval"),
  };
  const set = Object.fromEntries(Object.entries(times).filter(([, n]) => n !== undefined));
  if (form.health_command.trim()) options.health = { command: form.health_command.trim(), ...set };
  else if (Object.keys(set).length) problems.push("Health check: its times need a check command.");
  if (options.health && form.no_healthcheck) problems.push("Choose one: a health check of your own, or none.");
  if (form.remove_after && form.restart) problems.push("Choose one: remove it when it ends, or start it again.");
  if (form.workdir.trim() && !form.workdir.trim().startsWith("/")) problems.push("Work folder: it must start with /.");
  return { options, problems };
}

/** The other way: what a pasted line said, as the fields show it. */
export function optionsToForm(o: RunOptionsValue, workdir = "", restart = ""): OptionsForm {
  const text = (n: number | null | undefined) => (n ? String(n) : "");
  const list = (items: string[] | undefined) => (items ?? []).join("\n");
  const pairs = (map: Record<string, string> | undefined) => list(Object.entries(map ?? {}).map(([k, v]) => `${k}=${v}`));
  return {
    ...emptyOptions(),
    workdir,
    restart,
    entrypoint: list(o.entrypoint ?? undefined),
    no_entrypoint: o.entrypoint?.length === 0,
    user: o.user ?? "",
    group_add: list(o.group_add),
    hostname: o.hostname ?? "",
    remove_after: !!o.remove_after,
    init: !!o.init,
    tty: !!o.tty,
    stdin_open: !!o.stdin_open,
    read_only: !!o.read_only,
    tmpfs: list(o.tmpfs?.map((t) => (t.size ? `${t.path} ${t.size}` : t.path))),
    shm_size: text(o.shm_size),
    memory_reservation: text(o.memory_reservation),
    ulimits: list(o.ulimits?.map((u) => `${u.name}=${u.soft}:${u.hard}`)),
    stop_signal: o.stop_signal ?? "",
    // 0 is a value here: stop it at once.
    stop_timeout: o.stop_timeout == null ? "" : String(o.stop_timeout),
    health_command: o.health?.command ?? "",
    health_interval: text(o.health?.interval),
    health_timeout: text(o.health?.timeout),
    health_retries: text(o.health?.retries),
    health_start_period: text(o.health?.start_period),
    health_start_interval: text(o.health?.start_interval),
    no_healthcheck: !!o.no_healthcheck,
    dns: list(o.dns),
    dns_search: list(o.dns_search),
    dns_option: list(o.dns_option),
    add_host: list(o.add_host),
    expose: list(o.expose),
    sysctls: pairs(o.sysctls),
    cap_drop: list(o.cap_drop),
    labels: pairs(o.labels),
  };
}

// ── Back to a command ──

/** What 'Copy as command' writes; the shape of RunImage's ContainerSpec. */
export interface CommandParts {
  /** As it was typed, without a digest. */
  image: string;
  name: string;
  command: string[] | null;
  args: string[] | null;
  ports: { host_port: number; guest_port: number }[];
  volumes: { name: string; guest: string }[];
  env: Record<string, string>;
  /** Names only: their values stay in this PC's credential store. */
  secrets?: Record<string, string>;
  limits: { memory_mb: number; cpus: number };
  workdir?: string;
  restart?: string;
  options?: RunOptionsValue;
}

/** One word for a shell: quoted only when it has to be. */
export const shellWord = (text: string): string => (/^[A-Za-z0-9_/:=.,@%+-]+$/.test(text) ? text : `'${text.replace(/'/g, `'\\''`)}'`);

/** The form as a `docker run` line. Ports stay on 127.0.0.1, as Ducky opens them. */
export function toRunLine(p: CommandParts): string {
  const out = ["docker", "run", "-d"];
  const add = (flag: string, value: string | number | null | undefined) => {
    if (value !== undefined && value !== null && value !== "") out.push(flag, shellWord(String(value)));
  };
  const o = p.options ?? {};
  // Docker takes one word here; the rest of an entry point goes in front of the command.
  const [entry, ...entryArgs] = o.entrypoint ?? [];
  add("--name", p.name);
  for (const port of p.ports) add("-p", `127.0.0.1:${port.host_port || ""}:${port.guest_port}`);
  for (const v of p.volumes) add("-v", `${v.name}:${v.guest}`);
  for (const [k, v] of Object.entries(p.env)) add("-e", `${k}=${v}`);
  for (const k of Object.keys(p.secrets ?? {})) add("-e", k);
  add("-m", `${p.limits.memory_mb}m`);
  add("--cpus", p.limits.cpus);
  add("-w", p.workdir);
  add("--restart", p.restart);
  if (o.entrypoint && !entry) out.push("--entrypoint", "''");
  add("--entrypoint", entry);
  add("--user", o.user);
  for (const g of o.group_add ?? []) add("--group-add", g);
  add("--hostname", o.hostname);
  const flags = { "--rm": o.remove_after, "--init": o.init, "-t": o.tty, "-i": o.stdin_open, "--read-only": o.read_only, "--no-healthcheck": o.no_healthcheck };
  for (const [flag, on] of Object.entries(flags)) if (on) out.push(flag);
  for (const t of o.tmpfs ?? []) add("--tmpfs", t.size ? `${t.path}:size=${t.size}m` : t.path);
  if (o.shm_size) add("--shm-size", `${o.shm_size}m`);
  if (o.memory_reservation) add("--memory-reservation", `${o.memory_reservation}m`);
  for (const u of o.ulimits ?? []) add("--ulimit", `${u.name}=${u.soft}:${u.hard}`);
  add("--stop-signal", o.stop_signal);
  add("--stop-timeout", o.stop_timeout);
  if (o.health) {
    add("--health-cmd", o.health.command);
    if (o.health.interval) add("--health-interval", `${o.health.interval}s`);
    if (o.health.timeout) add("--health-timeout", `${o.health.timeout}s`);
    if (o.health.retries) add("--health-retries", o.health.retries);
    if (o.health.start_period) add("--health-start-period", `${o.health.start_period}s`);
    if (o.health.start_interval) add("--health-start-interval", `${o.health.start_interval}s`);
  }
  for (const v of o.dns ?? []) add("--dns", v);
  for (const v of o.dns_search ?? []) add("--dns-search", v);
  for (const v of o.dns_option ?? []) add("--dns-option", v);
  for (const v of o.add_host ?? []) add("--add-host", v);
  for (const v of o.expose ?? []) add("--expose", v);
  for (const [k, v] of Object.entries(o.sysctls ?? {})) add("--sysctl", `${k}=${v}`);
  for (const v of o.cap_drop ?? []) add("--cap-drop", v);
  for (const [k, v] of Object.entries(o.labels ?? {})) add("--label", `${k}=${v}`);
  out.push(shellWord(p.image));
  for (const word of [...entryArgs, ...(p.command ?? []), ...(p.args ?? [])]) out.push(word === "" ? "''" : shellWord(word));
  return out.join(" ");
}

// ── Paste a docker run command ──

export interface PasteRunLineProps {
  api: RunOptionsApi;
  /** The line was read: fill the form. What can't be shown as it was comes back as notes. */
  onReading(reading: RunLineReading): string[];
  /** 'Keep a volume there' for a folder of this PC. */
  onVolume(name: string, guest: string): void;
  /** 'Pick the file' for --env-file. */
  onEnvFile?(): void;
}

/** A volume's name from the folder it stands for: `C:\my data` to `my-data`. */
export function volumeName(source: string, guest: string): string {
  const last = (path: string) => path.split(/[\\/]/).filter((part) => /[A-Za-z0-9]/.test(part) && !/[$%`()]/.test(part)).pop() ?? "";
  const slug = (last(source) || last(guest)).toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "");
  return slug || "data";
}

const failed = (e: unknown): SandboxRefusal => ({ ok: false, code: "disconnected", error: (e as Error)?.message || "Ducky-Backend is not answering." });

export function PasteRunLine({ api, onReading, onVolume, onEnvFile }: PasteRunLineProps) {
  const [line, setLine] = useState("");
  const [busy, setBusy] = useState(false);
  const [refusal, setRefusal] = useState<SandboxRefusal | null>(null);
  const [reading, setReading] = useState<RunLineReading | null>(null);
  const [notes, setNotes] = useState<string[]>([]);
  const [answers, setAnswers] = useState<Record<number, string>>({});
  if (!api.sandbox_run_line) return null;

  const read = async () => {
    setBusy(true);
    setRefusal(null);
    setReading(null);
    const reply = await (api.sandbox_run_line?.(line) ?? Promise.reject(new Error())).catch(failed);
    setBusy(false);
    if (!reply.ok) {
      setRefusal(reply);
      return;
    }
    setAnswers({});
    setReading(reply.reading);
    setNotes([...reply.reading.notes, ...onReading(reply.reading)]);
    setLine(""); // it may hold a password; the form has what it said
  };

  const answer = (i: number, text: string) => setAnswers((a) => ({ ...a, [i]: text }));
  const list = (label: string, className: string, items: string[]) =>
    items.length > 0 && (
      <ul className={className} aria-label={label}>
        {items.map((text, i) => (
          <li key={i}>{text}</li>
        ))}
      </ul>
    );

  return (
    <details className={styles.part}>
      <summary>Paste a docker run command</summary>
      <form
        className={styles.paste}
        aria-label="Paste a docker run command"
        onSubmit={(e) => {
          e.preventDefault();
          void read();
        }}
      >
        <label>
          Docker run line
          <textarea
            rows={3}
            spellCheck={false}
            value={line}
            placeholder="docker run -d -p 5432:5432 -e POSTGRES_PASSWORD=… postgres:17"
            onChange={(e) => setLine(e.target.value)}
          />
        </label>
        <button type="submit" disabled={busy || !line.trim()}>
          Fill the form
        </button>
        <span className={styles.help}>It fills the form and says what was left out. Nothing runs until you press Run.</span>
      </form>
      {refusal && (
        <p role="alert" className={styles.error}>
          {refusal.error} {refusal.fix}
        </p>
      )}
      {reading && (
        <div className={styles.result} role="status" aria-label="What was read">
          {reading.taken.length > 0 && (
            <div className={styles.chips}>
              <span>Taken over:</span>
              {reading.taken.map((flag) => (
                <span key={flag} className={styles.chip}>
                  {flag}
                </span>
              ))}
            </div>
          )}
          {list("Refused", styles.refused, reading.refused.map((s) => `Left out: ${s.flag} (${s.why})`))}
          {list("Still open", styles.open, reading.open.map((o) => `Fill in ${o.name || o.flag}: the line leaves it open (${o.text})`))}
          {reading.questions.map((q, i) => (
            <div key={i} className={styles.question}>
              <span>{answers[i] ?? q.ask}</span>
              {q.kind === "folder" && !answers[i] && (
                <>
                  <button
                    type="button"
                    onClick={() => {
                      const name = volumeName(q.source, q.guest);
                      onVolume(name, q.guest);
                      answer(i, `The volume ${name} is kept at ${q.guest}.`);
                    }}
                  >
                    Keep a volume there
                  </button>
                  <button type="button" onClick={() => answer(i, `Once it runs, open its Files and copy ${q.source} to ${q.guest}.`)}>
                    Copy it in
                  </button>
                </>
              )}
              {q.kind === "env_file" && onEnvFile && (
                <button type="button" onClick={onEnvFile}>
                  Pick the file
                </button>
              )}
            </div>
          ))}
          {list("Notes", styles.notes, notes)}
          {list("Not needed", styles.notes, reading.left_out.map((s) => `Not needed: ${s.flag} (${s.why})`))}
        </div>
      )}
    </details>
  );
}

// ── More options ──

export interface RunOptionsProps {
  api?: RunOptionsApi;
  value: OptionsForm;
  onChange(value: OptionsForm): void;
  /** The form as a command line, for 'Copy as command'. */
  command?: () => string;
  /** Tests hand their own. */
  copy?: (text: string) => Promise<boolean>;
}

export default function RunOptions({ value, onChange, command, copy = copyText }: RunOptionsProps) {
  const [copied, setCopied] = useState("");
  const [shown, setShown] = useState("");
  const set = FIELDS.filter((f) => (f.kind === "flag" ? value[f.key] : value[f.key].trim() !== "")).length;

  const doCopy = async () => {
    const line = command?.() ?? "";
    const ok = await copy(line).catch(() => false);
    setCopied(ok ? "Copied." : "Copying didn't work here; the line is below.");
    setShown(ok ? "" : line);
  };

  const field = (f: Field) => {
    const id = `run-option-${f.key}`;
    const help = (
      <span id={`${id}-help`} className={styles.help}>
        {f.help}
      </span>
    );
    if (f.kind === "flag") {
      return (
        <div key={f.key} className={styles.flag}>
          <label>
            <input type="checkbox" checked={value[f.key]} aria-describedby={`${id}-help`} onChange={(e) => onChange({ ...value, [f.key]: e.target.checked })} />
            {f.label}
          </label>
          {help}
        </div>
      );
    }
    const common = {
      id,
      value: value[f.key],
      "aria-describedby": `${id}-help`,
      onChange: (e: { target: { value: string } }) => onChange({ ...value, [f.key]: e.target.value }),
    };
    return (
      <div key={f.key} className={styles.field}>
        <label htmlFor={id}>{f.label}</label>
        {f.kind === "restart" ? (
          <select {...common}>
            {RESTART_RULES.map((r) => (
              <option key={r.value} value={r.value}>
                {r.label}
              </option>
            ))}
            {/* on-failure:5 from a pasted line */}
            {!RESTART_RULES.some((r) => r.value === value.restart) && <option value={value.restart}>{value.restart}</option>}
          </select>
        ) : f.kind === "lines" ? (
          <textarea {...common} rows={2} spellCheck={false} placeholder={f.hint} />
        ) : (
          <input {...common} inputMode={f.kind === "number" ? "numeric" : undefined} spellCheck={false} placeholder={f.hint} />
        )}
        {help}
      </div>
    );
  };

  return (
    <div className={styles.more}>
      <details className={styles.part}>
        <summary>More options{set ? ` (${set} set)` : ""}</summary>
        {GROUPS.map((g) => (
          <fieldset key={g.title}>
            <legend>{g.title}</legend>
            <div className={styles.grid}>{g.fields.map(field)}</div>
          </fieldset>
        ))}
      </details>
      {command && (
        <div className={styles.copy}>
          <button type="button" onClick={() => void doCopy()}>
            Copy as command
          </button>
          <span role="status" className={styles.help}>
            {copied}
          </span>
          {shown && <textarea aria-label="The command" readOnly rows={3} value={shown} />}
        </div>
      )}
    </div>
  );
}

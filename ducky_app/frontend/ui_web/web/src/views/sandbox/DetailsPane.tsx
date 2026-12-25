// Details for the selected sandbox row (S8.20): how it was started, what it uses, and for a
// sandbox, what its walls let it reach and what they last blocked. Env values are never drawn:
// only `env_names` are. The rules are read fresh on every selection (a new worktree changes them).
import { useCallback, useEffect, useState, type ReactNode } from "react";
import { LocalServersSwitch, canAllowLocal } from "../../components/SandboxSection";
import type { SandboxRow, SandboxWall } from "../../types/panel";
import { sandboxMeterMissing } from "../../types/sandboxFixtures";
import styles from "./DetailsPane.module.css";
import InspectPane, { type InspectApi } from "./InspectPane";
import { DetailCards, type DetailCard } from "./detailCards";
import { plainImage } from "./plainName";

/** One entry of the newest `logs/denials-*.json` (S3.9), as `sandbox_rules` returns it. */
export interface SandboxDenial {
  /** Unix seconds. */
  at?: number;
  /** What was tried: "write", "read", "connect", "exec"… */
  op?: string;
  /** The path or address the walls refused. */
  target: string;
  /** The program that tried it. */
  program?: string;
}

/** `sandbox_rules(conv_id)`: what a sandbox's walls let it change, read and reach. */
export interface SandboxRules {
  walls: SandboxWall;
  /** e.g. "AppContainer", "Landlock", "Seatbelt", "Ducky Linux VM". */
  walls_backend: string;
  /** Folders it can change (`policy_for`); a VM sandbox lists its five mounted folders. */
  write: string[];
  /** Toolchain folders it can read. */
  read: string[];
  /** `limits`: plain sentences where the walls are weaker (S3.9c); an older backend sends none. */
  network: { internet: boolean; home_network: boolean; this_pc: boolean; limits?: string[] };
  /** Up to 40 newest denials, filled by `sandbox_run(trace=true)`. */
  blocked: SandboxDenial[];
}

/** How a row was started, from `sandbox_overview`. No env values, ever. */
export interface SandboxRowDetails {
  command?: string[] | string;
  folder?: string;
  env_names?: string[];
  pid?: number;
  container?: string;
  image?: string;
  /** Inside port and the host port it is open on. */
  ports?: { port: number; host_port?: number }[];
  /** Unix seconds. */
  started?: number;
}

/** A sandbox's own facts, as `SandboxSection` shows them. */
export interface SandboxFolderDetails {
  folder: string;
  size_mb?: number;
  worktrees?: string[];
  networks?: string[];
  pictures?: { path: string; media_url: string }[];
}

export interface DetailsPaneProps {
  row: SandboxRow | null;
  details?: SandboxRowDetails | null;
  sandbox?: SandboxFolderDetails | null;
  /** Rules already in hand; when absent, `fetchRules` reads them for `row.conv_id`. */
  rules?: SandboxRules | null;
  fetchRules?: (convId: string, signal: AbortSignal) => Promise<SandboxRules>;
  /** Files and processes for containers (S8.43); absent = no Inspect section. */
  inspect?: InspectApi;
  /** The pane is off screen: Inspect and the cards load nothing. */
  hidden?: boolean;
  /** The cards under the facts (default: every card for the row's kind). */
  cards?: readonly DetailCard[];
}

const WALL_LABEL: Record<SandboxWall, string> = {
  native: "Walled",
  linux_vm: "Walled in Ducky's Linux VM",
  none: "No walls",
};

/** Last path segment, for the short "Can change" line. */
export function folderLabel(path: string): string {
  const parts = path.split(/[\\/]+/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : path;
}

const yesNo = (v: boolean) => (v ? "yes" : "no");

/** "Internet: yes · Home network: no · This PC's other programs: no". */
export function networkLine(n: SandboxRules["network"]): string {
  return `Internet: ${yesNo(n.internet)} · Home network: ${yesNo(n.home_network)} · This PC's other programs: ${yesNo(n.this_pc)}`;
}

/** "5173, open on 61544" per port, joined. */
export function portsLine(ports: SandboxRowDetails["ports"]): string {
  return (ports ?? []).map((p) => (p.host_port ? `${p.port}, open on ${p.host_port}` : String(p.port))).join(" · ");
}

function commandText(c: SandboxRowDetails["command"]): string {
  return Array.isArray(c) ? c.join(" ") : (c ?? "");
}

function when(at: number | undefined): string {
  return at ? new Date(at * 1000).toLocaleString() : "";
}

function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <>
      <dt className={styles.label}>{label}</dt>
      <dd className={styles.value}>{children}</dd>
    </>
  );
}

function usageText(row: SandboxRow): string {
  if (sandboxMeterMissing(row) || !row.meter) return "unavailable";
  const used = `${Math.round(row.meter.memory_mb)} MB · ${Math.round(row.meter.cpu_percent)}% CPU`;
  if (!row.limits) return used;
  const by = row.limits.enforced_by === "watchdog" ? "Ducky's watchdog" : "the OS";
  return `${used} (cap ${row.limits.memory_mb} MB, ${row.limits.cpus} core${row.limits.cpus === 1 ? "" : "s"}, held by ${by})`;
}

/** Fresh rules for the selected row: refetched on every selection or row update. */
function useRules(row: SandboxRow | null, given: SandboxRules | null | undefined, fetchRules: DetailsPaneProps["fetchRules"]) {
  const [state, setState] = useState<{ rules: SandboxRules | null; error: string; loading: boolean }>({
    rules: null,
    error: "",
    loading: false,
  });
  const [asked, setAsked] = useState(0);
  const reload = useCallback(() => setAsked((n) => n + 1), []);
  const convId = row?.conv_id ?? "";
  const key = row ? `${row.id}:${row.updated}:${asked}` : "";
  useEffect(() => {
    if (given !== undefined || !fetchRules || !convId) {
      setState({ rules: null, error: "", loading: false });
      return;
    }
    const ctl = new AbortController();
    setState({ rules: null, error: "", loading: true });
    fetchRules(convId, ctl.signal).then(
      (rules) => !ctl.signal.aborted && setState({ rules, error: "", loading: false }),
      (e: unknown) =>
        !ctl.signal.aborted && setState({ rules: null, error: e instanceof Error ? e.message : String(e), loading: false }),
    );
    return () => ctl.abort();
  }, [key, convId, given, fetchRules]);
  return { ...(given !== undefined ? { rules: given, error: "", loading: false } : state), reload };
}

function WallsSection({ rules, convId, onChanged }: { rules: SandboxRules; convId: string; onChanged: () => void }) {
  const [showRead, setShowRead] = useState(false);
  const badgeClass = rules.walls === "none" ? styles.badgeNone : styles.badge;
  return (
    <section className={styles.section} aria-label="Walls">
      <h4 className={styles.heading}>
        Walls{" "}
        <span className={badgeClass} data-testid="walls-badge">
          {WALL_LABEL[rules.walls]}
          {rules.walls_backend ? ` (${rules.walls_backend})` : ""}
        </span>
      </h4>
      <p className={styles.line} data-testid="walls-write">
        Can change:{" "}
        {rules.write.length
          ? rules.write.map((p, i) => (
              <span key={p} title={p}>
                {i ? ", " : ""}
                {folderLabel(p)}
              </span>
            ))
          : "nothing"}
      </p>
      <p className={styles.line}>
        <button
          type="button"
          className={styles.link}
          aria-expanded={showRead}
          onClick={() => setShowRead((v) => !v)}
          disabled={!rules.read.length}
        >
          Can read: {rules.read.length} toolchain folder{rules.read.length === 1 ? "" : "s"}
        </button>
      </p>
      {showRead && (
        <ul className={styles.list} aria-label="Toolchain folders">
          {rules.read.map((p) => (
            <li key={p}>{p}</li>
          ))}
        </ul>
      )}
      <p className={styles.line} data-testid="walls-network">
        {networkLine(rules.network)}
      </p>
      {rules.network.limits?.map((text, i) => (
        <p key={i} className={styles.limit} data-testid="walls-limit">
          {text}
        </p>
      ))}
      {/* What the refusals point the person to: Windows' walls keep a server in here closed until they allow it. */}
      {convId && rules.walls === "native" && canAllowLocal({ walls: "native", walls_backend: rules.walls_backend }) ? (
        <LocalServersSwitch convId={convId} on={rules.network.this_pc} onDone={onChanged} />
      ) : null}
      <h4 className={styles.heading}>Last blocked</h4>
      {rules.blocked.length ? (
        <ul className={styles.list} aria-label="Last blocked">
          {rules.blocked.map((d, i) => (
            <li key={`${d.at ?? 0}-${d.target}-${i}`}>
              {d.op ? <span className={styles.op}>{d.op}</span> : null} {d.target}
              {d.program ? <span className={styles.muted}> by {d.program}</span> : null}
              {d.at ? <span className={styles.muted}> · {when(d.at)}</span> : null}
            </li>
          ))}
        </ul>
      ) : (
        <p className={styles.muted}>Nothing blocked yet. Run with trace on to record what the walls refuse.</p>
      )}
    </section>
  );
}

export default function DetailsPane({ row, details, sandbox, rules: given, fetchRules, inspect, hidden, cards }: DetailsPaneProps) {
  const { rules, error, loading, reload } = useRules(row, given, fetchRules);
  if (!row) {
    return (
      <aside className={styles.pane} aria-label="Details">
        <p className={styles.muted}>Select a row to see how it was started and what it can reach.</p>
      </aside>
    );
  }
  const d = details ?? {};
  const cmd = commandText(d.command);
  const ports = d.ports?.length ? portsLine(d.ports) : (row.ports ?? []).join(" · ");
  const image = d.image ?? row.image;
  return (
    <aside className={styles.pane} aria-label="Details">
      <h3 className={styles.title}>{row.name}</h3>
      <dl className={styles.grid}>
        {cmd && (
          <Field label="Command">
            <code className={styles.code}>{cmd}</code>
          </Field>
        )}
        {d.folder && <Field label="Folder">{d.folder}</Field>}
        {d.env_names?.length ? <Field label="Env names">{d.env_names.join(", ")}</Field> : null}
        {d.pid ? <Field label="Process">pid {d.pid}</Field> : null}
        {d.container && <Field label="Container">{d.container}</Field>}
        {image && <Field label="Image"><span title={image}>{plainImage(image)}</span></Field>}
        {ports && <Field label="Ports">{ports}</Field>}
        {d.started ? <Field label="Started">{when(d.started)}</Field> : null}
        {/* A row that never had a meter (a stack's: the backend measures it on the Stats page only) shows none. */}
        {row.meter !== undefined && <Field label="Memory and CPU">{usageText(row)}</Field>}
      </dl>
      {sandbox && (
        <section className={styles.section} aria-label="Sandbox">
          <dl className={styles.grid}>
            <Field label="Sandbox folder">{sandbox.folder}</Field>
            {sandbox.size_mb !== undefined && <Field label="Size">{Math.round(sandbox.size_mb)} MB</Field>}
            {sandbox.worktrees?.length ? <Field label="Worktrees">{sandbox.worktrees.join(", ")}</Field> : null}
            {sandbox.networks?.length ? <Field label="Shared networks">{sandbox.networks.join(", ")}</Field> : null}
          </dl>
          {sandbox.pictures?.length ? (
            <div className={styles.pictures}>
              {sandbox.pictures.map((pic) => (
                <img key={pic.path} src={pic.media_url} alt="Sandbox evidence" loading="lazy" />
              ))}
            </div>
          ) : null}
        </section>
      )}
      {rules ? (
        <WallsSection rules={rules} convId={row.conv_id ?? ""} onChanged={reload} />
      ) : loading ? (
        <p className={styles.muted}>Reading the walls…</p>
      ) : error ? (
        <p className={styles.error} role="alert">
          Couldn't read the walls: {error}
        </p>
      ) : null}
      {hidden ? null : <DetailCards row={row} cards={cards} />}
      {inspect && row.kind === "container" ? <InspectPane row={row} api={inspect} hidden={hidden} /> : null}
    </aside>
  );
}

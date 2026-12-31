// 'Check this PC' (S8.35): runs the sandbox check (S8.34) on the person's click
// and lists its lines as they arrive, each with a tick or its fix. Also the
// Windows ceiling block: how much Windows lets Linux use, Open WSL Settings,
// and Update WSL when Windows can't hold the limits yet. Ducky never edits
// .wslconfig; these are the person's clicks only, never agent tools.
// A failed line Ducky can repair has a Fix button; the check runs again after it.
import { useEffect, useRef, useState } from "react";
import { copyTextOrThrow } from "../../utils/copyText";
import ResetDialog, { type ResetDialogApi } from "./ResetDialog";
import styles from "./CheckDialog.module.css";

export type CheckMode = "quick" | "full" | "cluster";

/** One line of sandbox_check_result: `{id, ok, text, fix, repair?}`. */
export interface CheckLine {
  id: string;
  ok: boolean;
  text: string;
  fix?: string | null;
  /** Ducky can do the fix; `admin`: Windows asks for an administrator first. */
  repair?: { id: string; admin: boolean } | null;
}

export interface Refusal {
  ok: false;
  code?: string;
  error: string;
  fix?: string;
}

/** Panel methods: sandbox_check(mode) → {id}; sandbox_check_result(id) → lines so far and done.
 *  `fix:<repair>` runs a line's repair: a job of one line. */
export interface CheckApi {
  start(mode: CheckMode | `fix:${string}`): Promise<{ id: string } | Refusal>;
  result(id: string): Promise<{ lines: CheckLine[]; done: boolean } | Refusal>;
}

/** The lines each check runs, in order, by the name the dialog gives them (`check.rs` QUICK, FULL, CLUSTER). */
export const CHECK_NAMES: Record<string, string> = {
  walls: "Walls",
  files: "Your files",
  local: "This PC",
  limits: "Limits",
  engine: "Linux VM",
  image: "Docker image",
  cap: "Memory cap",
  stack: "Stack",
  kube: "Kubernetes file",
  cluster: "Real cluster",
  // This PC's own lines come after a mode's; the rarer ones only when there is something to say.
  internet: "Internet",
  proxy: "Proxy",
  certificate: "Certificates",
  clock: "Clock",
  disk: "Disk",
  address: "Addresses",
  security: "Security program",
  place: "Project folder",
  home: "Data folder",
  root: "User",
  virtualization: "Virtualization",
  wsl: "WSL",
  memory: "WSL memory",
};
const PLANNED: Record<CheckMode, number> = { quick: 4, full: 9, cluster: 10 };

function isRefusal(r: unknown): r is Refusal {
  return !!r && typeof r === "object" && (r as { ok?: unknown }).ok === false;
}

function refusalLine(r: Refusal): string {
  return [r.error || "Refused", r.fix].filter(Boolean).join(" ");
}

function thrownText(e: unknown): string {
  if (e instanceof Error) return e.message;
  if (e && typeof e === "object" && "error" in e) return refusalLine({ ok: false, ...(e as { error: string }) });
  return String(e);
}

/** Copy results: one line each, failed ones with their fix. */
export function checkText(lines: readonly CheckLine[]): string {
  return lines.map((l) => `${l.ok ? "ok  " : "FAIL"} ${l.text}${!l.ok && l.fix ? ` (fix: ${l.fix})` : ""}`).join("\n");
}

// ── Windows ceiling ──────────────────────────────────────────────────────────

export type CapsLevel = "total" | "each" | "watched";

/** Clamp a budget to Windows' ceiling for Linux; `clamped` says it was held down. */
export function clampToCeiling(budgetGb: number, totalGb: number): { gb: number; clamped: boolean } {
  return budgetGb > totalGb ? { gb: totalGb, clamped: true } : { gb: budgetGb, clamped: false };
}

export interface WslCeilingProps {
  /** The machine's total Windows lets Linux use (S6.12), in GB. */
  totalGb: number;
  /** caps_level (S6.14) and, below total, its sentence. */
  caps?: CapsLevel | null;
  capsWhy?: string | null;
  /** The containers budget, shown clamped when above the ceiling. */
  budgetGb?: number | null;
  /** wsl_open_settings: a `not_found` refusal means WSL Settings isn't installed. */
  openWslSettings?: () => Promise<unknown>;
  /** walls_update_wsl: `wsl.exe --update`, then a restart of Ducky's own machine. */
  updateWsl?: () => Promise<unknown>;
  /** Read the level again after an update. */
  onReread?: () => void;
}

export function WslCeiling({ totalGb, caps, capsWhy, budgetGb, openWslSettings, updateWsl, onReread }: WslCeilingProps) {
  const [busy, setBusy] = useState(false);
  const [manual, setManual] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const ceiling = `Windows lets Linux use up to ${totalGb} GB on this PC.`;
  const budget = budgetGb != null ? clampToCeiling(budgetGb, totalGb) : null;

  const open = async () => {
    if (!openWslSettings) return;
    setMessage(null);
    try {
      const r = await openWslSettings();
      if (isRefusal(r)) {
        if (r.code === "not_found") setManual(true);
        else setMessage(refusalLine(r));
      }
    } catch (e) {
      setMessage(thrownText(e));
    }
  };

  const update = async () => {
    if (!updateWsl) return;
    setBusy(true);
    setMessage(null);
    try {
      const r = await updateWsl();
      if (isRefusal(r)) {
        setMessage(r.code === "forbidden" ? "Windows didn't get permission." : refusalLine(r));
      } else {
        setMessage("WSL is updated; Ducky restarted its own machine.");
        onReread?.();
      }
    } catch (e) {
      setMessage(thrownText(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className={styles.ceiling} aria-label="Windows limits">
      <p className={styles.line}>
        <span>{ceiling}</span>
        {openWslSettings && (
          <button type="button" onClick={() => void open()}>
            Open WSL Settings
          </button>
        )}
      </p>
      {budget?.clamped && (
        <p className={styles.line} data-testid="budget-clamped">
          Budget {budget.gb} GB (asked {budgetGb} GB): {ceiling}
        </p>
      )}
      {manual && (
        <div className={styles.manual}>
          <span>WSL Settings isn't installed. Add these two lines to .wslconfig in your user folder:</span>
          <pre data-testid="wslconfig-lines">{`[wsl2]\nmemory=${Math.max(totalGb, budgetGb ?? 0)}GB`}</pre>
        </div>
      )}
      {caps && caps !== "total" && (
        <p className={styles.line}>
          <span>{capsWhy || "Ducky's watchdog holds the limits on this PC."}</span>
          {updateWsl && (
            <button type="button" disabled={busy} onClick={() => void update()}>
              {busy ? "Updating WSL…" : "Update WSL"}
            </button>
          )}
        </p>
      )}
      {message && (
        <p className={styles.message} role="status">
          {message}
        </p>
      )}
    </div>
  );
}

// ── Check dialog ─────────────────────────────────────────────────────────────

export interface CheckDialogProps {
  api: CheckApi;
  onClose(): void;
  /** Windows only: the ceiling block. */
  wsl?: WslCeilingProps | null;
  /** How often to ask for more lines while the check runs. */
  pollMs?: number;
  /** Defaults to the app's own copy. */
  copy?: (text: string) => Promise<void>;
  /** sandbox_reset: shows 'Reset…'. */
  reset?: ResetDialogApi | null;
}

export function CheckDialog({ api, onClose, wsl, pollMs = 1000, copy = copyTextOrThrow, reset }: CheckDialogProps) {
  const [cluster, setCluster] = useState(false);
  const [lines, setLines] = useState<CheckLine[]>([]);
  const [running, setRunning] = useState(false);
  const [mode, setMode] = useState<CheckMode | null>(null);
  const [done, setDone] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [fixing, setFixing] = useState<string | null>(null);
  const [fixed, setFixed] = useState<string | null>(null);
  const [resetting, setResetting] = useState(false);
  const run = useRef(0);

  useEffect(
    () => () => {
      run.current += 1; // stop polling on close
    },
    [],
  );

  /** Runs one job, its lines handed on as they come, and answers the last of them; null when
   *  another job took over. */
  const follow = async (what: CheckMode | `fix:${string}`, mine: number, onLines?: (lines: CheckLine[]) => void): Promise<CheckLine[] | null> => {
    const started = await api.start(what);
    if (isRefusal(started)) throw started;
    for (;;) {
      if (run.current !== mine) return null;
      const r = await api.result(started.id);
      if (run.current !== mine) return null;
      if (isRefusal(r)) throw r;
      onLines?.(r.lines);
      if (r.done) return r.lines;
      await new Promise((res) => setTimeout(res, pollMs));
    }
  };

  const start = async (mode: CheckMode) => {
    const mine = ++run.current;
    setMode(mode);
    setLines([]);
    setDone(false);
    setError(null);
    setFixed(null);
    setCopied(false);
    setRunning(true);
    try {
      if (await follow(mode, mine, setLines)) setDone(true);
    } catch (e) {
      if (run.current === mine) setError(isRefusal(e) ? refusalLine(e) : thrownText(e));
    } finally {
      if (run.current === mine) setRunning(false);
    }
  };

  /** A line's repair, then the same check again: a repaired line turns green there. */
  const repair = async (id: string) => {
    const mine = ++run.current;
    setFixing(id);
    setError(null);
    setFixed(null);
    let text = "";
    try {
      const said = await follow(`fix:${id}`, mine);
      if (!said) return;
      const [line] = said;
      if (!line?.ok) throw { ok: false, error: line?.text || "The fix didn't finish.", fix: line?.fix ?? undefined };
      text = line.text;
    } catch (e) {
      if (run.current === mine) setError(isRefusal(e) ? refusalLine(e) : thrownText(e));
      return;
    } finally {
      if (run.current === mine) setFixing(null);
    }
    await start(mode ?? "quick");
    if (run.current === mine + 1) setFixed(`Fixed: ${text}.`);
  };

  const copyResults = async () => {
    const text = checkText(lines);
    try {
      await copy(text);
      setCopied(true);
    } catch (e) {
      setError(thrownText(e));
    }
  };

  const failed = lines.filter((l) => !l.ok).length;
  // What is still to come, so the whole check shows from the start.
  const planned = running && mode ? Object.keys(CHECK_NAMES).slice(0, PLANNED[mode]) : [];
  const waiting = planned.filter((id) => !lines.some((l) => l.id === id));
  const busy = running || !!fixing;

  if (resetting && reset) return <ResetDialog api={reset} onClose={() => setResetting(false)} />;
  return (
    <div className={styles.shade} onMouseDown={(e) => void (e.target === e.currentTarget && onClose())}>
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Check this PC"
      className={styles.dialog}
      onKeyDown={(e) => {
        if (e.key === "Escape") onClose();
      }}
    >
      <h2 className={styles.title}>Check this PC</h2>
      <div className={styles.controls}>
        <span className={styles.modes}>
          <button type="button" autoFocus className={mode === "quick" ? styles.on : styles.mode} disabled={busy} onClick={() => void start("quick")}>
            Quick check
          </button>
          <button type="button" className={mode && mode !== "quick" ? styles.on : styles.mode} disabled={busy} onClick={() => void start(cluster ? "cluster" : "full")}>
            Full check
          </button>
        </span>
        <label className={styles.option}>
          <input type="checkbox" checked={cluster} disabled={busy} onChange={(e) => setCluster(e.target.checked)} />
          also a real cluster
        </label>
        {running && <span className={styles.progress}>{`${lines.length} of ${Math.max(planned.length, lines.length)} done`}</span>}
        {done && (
          <span className={styles.progress} role="status">
            {failed ? `${failed} of ${lines.length} failed.` : `All ${lines.length} passed.`}
          </span>
        )}
      </div>

      {lines.length > 0 || waiting.length > 0 ? (
        <ul className={styles.lines} aria-label="Check results">
          {lines.map((l, i) => (
            // Two projects in a bad place are two lines with one id.
            <li key={`${l.id}-${i}`} data-line={l.id} data-ok={String(l.ok)}>
              <span className={l.ok ? styles.ok : styles.fail} aria-label={l.ok ? "ok" : "failed"}>
                {l.ok ? "✓" : "✗"}
              </span>
              <b>{CHECK_NAMES[l.id] ?? l.id}</b>
              <span className={styles.said}>
                {l.text}
                {!l.ok && l.fix && <span className={styles.fix}>{l.fix}</span>}
                {!l.ok && l.repair && (
                  <button
                    type="button"
                    className={styles.repair}
                    disabled={busy}
                    aria-label={`Fix ${CHECK_NAMES[l.id] ?? l.id}`}
                    title={l.repair.admin ? "Windows asks for an administrator first" : undefined}
                    onClick={() => l.repair && void repair(l.repair.id)}
                  >
                    {fixing === l.repair.id ? "Fixing…" : l.repair.admin ? "Fix (asks for an administrator)" : "Fix"}
                  </button>
                )}
              </span>
            </li>
          ))}
          {waiting.map((id, i) => (
            <li key={id} data-wait={id}>
              <span className={i ? styles.wait : styles.now} aria-hidden="true">{i ? "·" : "◌"}</span>
              <b className={i ? styles.wait : undefined}>{CHECK_NAMES[id]}</b>
              <span className={styles.said}>{i ? "waiting" : "checking…"}</span>
            </li>
          ))}
          {running && waiting.length === 0 && (
            <li data-wait="pc">
              <span className={styles.now} aria-hidden="true">◌</span>
              <b>This PC itself</b>
              <span className={styles.said}>checking its internet, clock and disk…</span>
            </li>
          )}
        </ul>
      ) : (
        <p className={styles.note}>
          Runs in a throwaway sandbox: your own sandboxes and files are never touched.
        </p>
      )}
      {fixed && (
        <p className={styles.note} role="status">
          {fixed}
        </p>
      )}
      {error && (
        <p className={styles.message} role="alert">
          {error}
        </p>
      )}
      {wsl && <WslCeiling {...wsl} />}
      <div className={styles.foot}>
        {reset && (
          <button type="button" className={styles.ghost} disabled={busy} onClick={() => setResetting(true)}>
            Reset…
          </button>
        )}
        {lines.length > 0 && !busy && (
          <button type="button" className={styles.ghost} onClick={() => void copyResults()}>
            {copied ? "Copied" : "Copy results"}
          </button>
        )}
        <button type="button" onClick={onClose}>
          Close
        </button>
      </div>
    </div>
    </div>
  );
}

export default CheckDialog;

// Engine line under the Sandboxes and Images pages: the sandbox VM's state, its
// sizes and the sandboxes' total, with Start / Stop and the WSL fix. What is rarely
// needed (limits, the check, Remove) waits in the menu at its end.
// It reads `vm` and `totals` from the sandbox_overview reply the view already
// holds (no second request) and never starts the machine by itself.
import { useRef, useState, type ReactNode } from "react";
import { Icons } from "../../icons/Icons";
import type { SandboxOverview } from "../../types/panel";
import { CheckDialog, type CheckApi, type WslCeilingProps } from "./CheckDialog";
import type { ResetDialogApi } from "./ResetDialog";
import styles from "./EngineBar.module.css";

export type SandboxVmState = "running" | "starting" | "stopping" | "stopped" | "setting_up" | "unavailable";
/** Why the VM can't run; `wsl_off` gets the Turn on WSL button. */
export type SandboxVmReason = "wsl_off" | "virtualization_off" | "unsupported" | "disk_full" | "other";

/** A newly pinned engine version (S6.15): never a reset, the old client and data stay until the new one passes. */
export interface SandboxVmUpgrade {
  state: "waiting" | "upgrading" | "migration_offered" | "failed" | "done";
  from_version: string;
  to_version: string;
  /** waiting: what still runs; failed: what went wrong. */
  detail?: string;
}

export interface SandboxVmInfo {
  state: SandboxVmState;
  /** Running containers, by name; Stop's confirm lists them. */
  running?: string[];
  /** Setting up: the step in words ("building the sandbox image") and 0-100 when known. */
  setup_step?: string;
  setup_percent?: number;
  reason?: string;
  reason_code?: SandboxVmReason;
  fix?: string;
  machine_mb?: number;
  upgrade?: SandboxVmUpgrade | null;
}

export interface SandboxTotals {
  images: number;
  images_mb: number;
  sandboxes: number;
  sandboxes_mb: number;
}

/** `sandbox_health`'s `vm`: `not_responding` is a machine that is on and gives no answer. */
export interface EngineHealth {
  state?: string;
  text?: string;
  fix?: string;
}

/** The part of sandbox_overview the bar reads. `vm` is null on Linux until containers were set up. */
export interface EngineBarOverview extends Pick<SandboxOverview, "os"> {
  vm?: SandboxVmInfo | null;
  totals?: SandboxTotals | null;
}

/** Each action returns the backend reply; `{ ok: false, error, fix? }` is shown as the refusal. */
export type EngineAction = () => Promise<unknown>;
export interface EngineBarActions {
  start?: EngineAction;
  stop?: EngineAction;
  /** sandbox_vm_remove (S8.10). */
  removeVm?: EngineAction;
  /** S8.5's Turn on WSL. */
  turnOnWsl?: EngineAction;
  /** S6.15/S7.16 guarded migration to an incompatible new engine. */
  migrate?: EngineAction;
  /** Put the kept engine back after a failed update. */
  recover?: EngineAction;
}

/** What the VM's containers use now against their budget. */
export interface EngineUse {
  memory_mb: number;
  cpu_percent: number;
  budget_mb: number;
  cores: number;
}

const gb = (mb: number) => String(Math.round((mb / 1024) * 10) / 10);

export interface EngineBarProps {
  overview: EngineBarOverview | null;
  actions: EngineBarActions;
  use?: EngineUse | null;
  /** The memory the machine itself takes from this PC now. */
  holdsMb?: number | null;
  /** Opens the budgets dialog: shows 'Limits…'. */
  onLimits?: () => void;
  /** From SandboxPageProps: call on opening a confirm, call the result on close. */
  captureFocus?: () => () => void;
  /** sandbox_check / sandbox_check_result (S8.34): shows 'Check this PC'. */
  checks?: CheckApi;
  /** Windows: the ceiling block shown in the check dialog. */
  wsl?: WslCeilingProps | null;
  /** sandbox_reset: shows 'Reset…' in the check dialog. */
  reset?: ResetDialogApi | null;
  health?: EngineHealth | null;
}

export function formatSize(mb: number): string {
  if (mb < 1024) return `${Math.round(mb)} MB`;
  return `${(mb / 1024).toFixed(1)} GB`;
}

function plural(n: number, word: string): string {
  return `${n} ${word}${n === 1 ? "" : "s"}`;
}

export function vmStateText(vm: SandboxVmInfo): string {
  switch (vm.state) {
    case "running":
      // No list yet is not zero: the first open said "0 containers" before the rows came.
      return vm.running ? `running · ${plural(vm.running.length, "container")}` : "running · counting containers…";
    case "setting_up":
      return `setting up: ${vm.setup_step || "preparing"}`;
    case "unavailable":
      return `can't run: ${vm.reason || "unknown reason"}`;
    default:
      return vm.state;
  }
}

function refusalText(r: unknown): string | null {
  if (r && typeof r === "object" && (r as { ok?: unknown }).ok === false) {
    const { error, fix } = r as { error?: string; fix?: string };
    return [error || "Refused", fix].filter(Boolean).join(" ");
  }
  return null;
}

export function errorText(e: unknown): string {
  if (e instanceof Error) return e.message;
  if (e && typeof e === "object") {
    const t = refusalText({ ok: false, ...(e as object) });
    if (t) return t;
  }
  return String(e);
}

interface ConfirmBoxProps {
  title: string;
  confirmLabel: string;
  children: ReactNode;
  onConfirm(): void;
  onCancel(): void;
}

/** Inline confirm used by the bar and the Images page. */
export function ConfirmBox({ title, confirmLabel, children, onConfirm, onCancel }: ConfirmBoxProps) {
  return (
    <div
      role="alertdialog"
      aria-label={title}
      className={styles.confirm}
      onKeyDown={(e) => {
        if (e.key === "Escape") onCancel();
      }}
    >
      <strong>{title}</strong>
      <div className={styles.confirmBody}>{children}</div>
      <div className={styles.buttons}>
        <button type="button" className={styles.danger} onClick={onConfirm}>
          {confirmLabel}
        </button>
        <button type="button" autoFocus onClick={onCancel}>
          Cancel
        </button>
      </div>
    </div>
  );
}

type Pending = "stop" | "remove" | "migrate" | "revive" | null;

export function EngineBar({ overview, actions, use, holdsMb, onLimits, captureFocus, checks, wsl, reset, health }: EngineBarProps) {
  const [confirm, setConfirm] = useState<Pending>(null);
  const [checking, setChecking] = useState(false);
  const [restore, setRestore] = useState<null | (() => void)>(null);
  const [busy, setBusy] = useState(false);
  const [migrating, setMigrating] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  /** What an action that went through has to say: a start names the containers that don't run. */
  const [told, setTold] = useState<string | null>(null);
  /** A start that is still on its way says so: no fault, and over once the VM runs. */
  const [coming, setComing] = useState<string | null>(null);
  const [menu, setMenu] = useState(false);
  const menuButton = useRef<HTMLButtonElement>(null);

  if (!overview) return null;
  const { os, vm, totals } = overview;
  const linux = os === "linux";

  const open = (which: Exclude<Pending, null>) => {
    setRestore(() => captureFocus?.() ?? null);
    setConfirm(which);
  };
  const close = () => {
    setConfirm(null);
    restore?.();
    setRestore(null);
  };
  const run = async (action: EngineAction | undefined) => {
    close();
    if (!action) return;
    setBusy(true);
    setMessage(null);
    setTold(null);
    setComing(null);
    try {
      const answer: unknown = await action();
      const refused = refusalText(answer);
      if (refused && (answer as { code?: unknown }).code === "setting_up") {
        setComing(refused);
        return;
      }
      setMessage(refused);
      const note = answer && typeof answer === "object" ? (answer as { note?: unknown }).note : null;
      if (!refused && typeof note === "string" && note) setTold(note);
    } catch (e) {
      setMessage(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const migrate = async () => {
    setMigrating(true);
    try {
      await run(actions.migrate);
    } finally {
      setMigrating(false);
    }
  };

  /** Stop, then start: what a machine that gives no answer needs. A refused stop is the answer. */
  const revive = async () => {
    const stopped = await actions.stop?.();
    return refusalText(stopped) ? stopped : actions.start?.();
  };
  const silent = health?.state === "not_responding" && !!actions.stop && !!actions.start;

  const lastKnown = !!vm && (vm.state === "stopped" || vm.state === "unavailable");
  const sizes = [
    !linux && vm?.machine_mb != null ? `machine ${formatSize(vm.machine_mb)}` : "",
    totals ? `images ${formatSize(totals.images_mb)}` : "",
  ]
    .filter(Boolean)
    .join(" · ");
  const upgrade = !linux && vm?.upgrade && vm.upgrade.state !== "done" ? vm.upgrade : null;
  // The click shows at once; the overview's own "upgrading" follows with its next poll.
  const upgradeState = upgrade && migrating ? "upgrading" : upgrade?.state;
  const running = vm?.running ?? [];
  const live = use && (linux || vm?.state === "running") ? use : null;
  const full = live?.budget_mb ? Math.min(1, live.memory_mb / live.budget_mb) : 0;
  const removable = !linux && !!vm && vm.state !== "setting_up" && vm.state !== "stopping" && !!actions.removeVm;
  /** One entry of the menu: it closes the menu, and the focus goes back to its button first. */
  const entry = (label: string, act: () => void, danger = false, disabled = false) => (
    <button type="button" className={danger ? styles.menuDanger : undefined} disabled={disabled} onClick={() => {
      setMenu(false);
      menuButton.current?.focus();
      act();
    }}>{label}</button>
  );

  return (
    <section className={styles.bar} aria-label="Sandbox engine" data-os={os}>
      <div className={styles.line}>
        <span className={styles.dot} data-state={linux ? "running" : vm?.state ?? "stopped"} aria-hidden="true" />
        <span className={styles.title}>{linux ? "Sandboxes · native walls" : "Sandbox VM"}</span>
        {!linux && vm && <span data-testid="vm-state">{vmStateText(vm)}</span>}
        {!linux && !vm && <span data-testid="vm-state">not set up</span>}
        {live && (
          <span className={styles.use} data-testid="engine-use">
            <span>Memory <b>{live.memory_mb < 102 ? formatSize(live.memory_mb) : gb(live.memory_mb)}</b> of {gb(live.budget_mb)} GB</span>
            <meter className={`sandbox-tab__meter${full >= 0.9 ? " is-high" : full >= 0.8 ? " is-warn" : ""}`} min={0} max={1} value={full}
              aria-label="Memory budget" />
            <span>CPU <b>{Math.round(live.cpu_percent)}%</b> of {live.cores} cores</span>
          </span>
        )}
        {!linux && vm?.state === "running" && holdsMb ? (
          <span title={`Memory of this PC the machine holds now${os === "windows" ? ", together with your own WSL" : ""}`}>holds <b>{formatSize(holdsMb)}</b></span>
        ) : null}
        {sizes && !live && (
          <span data-testid="vm-sizes">
            {sizes}
            {lastKnown ? " (last known)" : ""}
          </span>
        )}
        {totals && !live && <span data-testid="sandbox-total">sandboxes {formatSize(totals.sandboxes_mb)}</span>}
        <span className={styles.buttons}>
        {/* The first start sets the VM up; without it nothing in the tab could. */}
        {!linux && !vm && actions.start && (
          <button type="button" disabled={busy} onClick={() => run(actions.start)}>
            {busy ? "Starting…" : "Start"}
          </button>
        )}
        {!linux && vm && (
          <>
            {vm.state === "stopped" && actions.start && (
              <button type="button" disabled={busy} onClick={() => run(actions.start)}>
                {busy ? "Starting…" : "Start"}
              </button>
            )}
            {vm.reason_code === "wsl_off" && actions.turnOnWsl && (
              <button type="button" disabled={busy} onClick={() => run(actions.turnOnWsl)}>
                Turn on WSL
              </button>
            )}
          </>
        )}
        {/* On Linux too: its containers run in a VM, and the slow one is stopped here. */}
        {vm && (vm.state === "running" || vm.state === "starting") && actions.stop && (
          <button type="button" disabled={busy} onClick={() => open("stop")}>
            Stop
          </button>
        )}
        {onLimits || checks || removable ? (
          <span className={`${styles.more}${menu ? ` ${styles.isOpen}` : ""}`}
            onBlur={(e) => void (!e.currentTarget.contains(e.relatedTarget) && setMenu(false))}
            onKeyDown={(e) => {
              if (e.key !== "Escape" || !menu) return;
              e.stopPropagation();
              setMenu(false);
              menuButton.current?.focus();
            }}>
            <button ref={menuButton} type="button" className={styles.moreButton} title="More" aria-label="More for the sandbox engine" aria-expanded={menu}
              onClick={() => setMenu((o) => !o)}><Icons.MoreHorizontal /></button>
            <span className={styles.menu}>
              {onLimits ? entry("Limits…", onLimits) : null}
              {checks ? entry("Check this PC", () => {
                setRestore(() => captureFocus?.() ?? null);
                setChecking(true);
              }) : null}
              {removable ? entry("Remove the sandbox VM…", () => open("remove"), true, busy) : null}
            </span>
          </span>
        ) : null}
        </span>
      </div>

      {!linux && vm?.state === "setting_up" && vm.setup_percent != null && (
        <progress
          className={styles.progress}
          max={100}
          value={vm.setup_percent}
          aria-label={`Setting up: ${vm.setup_step || "preparing"}`}
        />
      )}
      {!linux && vm?.state === "unavailable" && vm.fix && <p className={styles.note}>{vm.fix}</p>}
      {lastKnown && vm?.state === "stopped" && actions.start && (
        <p className={styles.note}>Images and sizes are the last known; Start the VM to refresh them.</p>
      )}

      {silent && (
        <p role="status" className={styles.error}>
          {[health?.text ?? "Ducky's Linux VM is on but gives no answer.", health?.fix].filter(Boolean).join(" ")}{" "}
          <button type="button" disabled={busy} onClick={() => open("revive")}>
            {busy ? "Starting again…" : "Stop and start"}
          </button>
        </p>
      )}

      {upgrade && (
        <div className={styles.upgrade} role="status" data-upgrade={upgradeState}>
          {upgradeState === "waiting" && (
            <>
              {actions.migrate && running.length > 0 ? (
                <span>
                  Engine {upgrade.to_version} is ready. Stop {plural(running.length, "container")} to migrate:{" "}
                  {running.join(", ")}.
                </span>
              ) : (
                <span>
                  Engine {upgrade.to_version} is ready; the update waits until nothing runs in the machine
                  {upgrade.detail ? ` (${upgrade.detail})` : ""}.
                </span>
              )}
              {actions.migrate && (
                <button type="button" disabled={busy || running.length > 0} onClick={() => open("migrate")}>
                  Migrate…
                </button>
              )}
            </>
          )}
          {upgradeState === "upgrading" && (
            <span>
              Updating the engine {upgrade.from_version} → {upgrade.to_version}: stopping the VM, starting it with the
              new engine, checking it…
            </span>
          )}
          {upgradeState === "migration_offered" && (
            <>
              <span>
                Engine {upgrade.to_version} needs a migration. {upgrade.from_version} keeps running until you
                choose.
              </span>
              {actions.migrate && (
                <button type="button" disabled={busy || running.length > 0} onClick={() => open("migrate")}>
                  Migrate…
                </button>
              )}
            </>
          )}
          {upgradeState === "failed" && (
            <>
              <span>
                Update to {upgrade.to_version} failed{upgrade.detail ? `: ${upgrade.detail}` : ""}. Ducky kept engine{" "}
                {upgrade.from_version} and its data.
              </span>
              {actions.recover && (
                <button type="button" disabled={busy} onClick={() => run(actions.recover)}>
                  Recover
                </button>
              )}
              {actions.migrate && (
                <button type="button" disabled={busy || running.length > 0} onClick={() => open("migrate")}>
                  Try again…
                </button>
              )}
            </>
          )}
        </div>
      )}

      {message && (
        <p role="alert" className={styles.error}>
          {message}
        </p>
      )}
      {told && (
        <p role="status" className={styles.note}>
          {told}
        </p>
      )}
      {coming && vm?.state !== "running" && (
        <p role="status" className={styles.note}>
          {coming}
        </p>
      )}

      {checking && checks && (
        <CheckDialog
          api={checks}
          wsl={os === "windows" ? wsl : null}
          reset={reset}
          onClose={() => {
            setChecking(false);
            restore?.();
            setRestore(null);
          }}
        />
      )}

      {confirm === "stop" && (
        <ConfirmBox title="Stop the sandbox VM?" confirmLabel="Stop the VM" onCancel={close} onConfirm={() => run(actions.stop)}>
          {running.length ? (
            <>
              This stops {plural(running.length, "running container")}:
              <ul>
                {running.map((n) => (
                  <li key={n}>{n}</li>
                ))}
              </ul>
            </>
          ) : (
            "No containers are running."
          )}
        </ConfirmBox>
      )}
      {confirm === "revive" && (
        <ConfirmBox title="Stop and start the sandbox VM?" confirmLabel="Stop and start" onCancel={close} onConfirm={() => run(revive)}>
          Containers in it stop. Their data stays.
        </ConfirmBox>
      )}
      {confirm === "remove" && (
        <ConfirmBox
          title="Remove the sandbox VM?"
          confirmLabel="Remove the VM"
          onCancel={close}
          onConfirm={() => run(actions.removeVm)}
        >
          This deletes the machine{vm?.machine_mb != null ? ` (${formatSize(vm.machine_mb)})` : ""} and its images
          {totals ? ` (${formatSize(totals.images_mb)})` : ""}
          {running.length ? `, and stops ${plural(running.length, "running container")}` : ""}. Ducky sets it up again
          the next time a sandbox needs it.
        </ConfirmBox>
      )}
      {confirm === "migrate" && upgrade && (
        <ConfirmBox
          title={`Migrate to engine ${upgrade.to_version}?`}
          confirmLabel="Migrate"
          onCancel={close}
          onConfirm={() => void migrate()}
        >
          Ducky stops the VM, starts it with the new engine and checks it. Engine {upgrade.from_version} and its data stay
          until the new one passes; if it fails, Ducky goes back to {upgrade.from_version}.
        </ConfirmBox>
      )}
    </section>
  );
}

export default EngineBar;

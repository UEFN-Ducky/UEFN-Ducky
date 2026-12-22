// Sandbox budgets and per-row caps (S8.28): the engine bar's use line with its
// 'Limits…' button, the budgets popover (three groups, idle minutes, the total),
// and a row's own 'Limits' popover. Native inputs only.
import { useState } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import { requestOpenSandboxTab } from "../../navigation/openSandboxTab";
import type { SandboxBudget, SandboxBudgetKind, SandboxLimits, SandboxReply, SandboxRow } from "../../types/panel";
import { formatMb } from "./StatsPane";
import styles from "./LimitsPopover.module.css";

/** The pane name Settings › App data opens the Sandbox tab with. */
export const LIMITS_PANE = "limits";

export const GROUP_LABELS: Record<SandboxBudgetKind, string> = {
  containers: "Containers",
  clusters: "Kubernetes clusters",
  apps: "Apps and terminals",
};
const ORDER: SandboxBudgetKind[] = ["containers", "clusters", "apps"];

/** `sandbox_set_budget`'s setting names (S8.23); 0 = automatic. */
export const BUDGET_FIELDS: Record<SandboxBudgetKind, { memory: string; cpus: string }> = {
  containers: { memory: "sandbox_memory_budget_gb", cpus: "sandbox_cpu_budget" },
  clusters: { memory: "sandbox_cluster_memory_gb", cpus: "sandbox_cluster_cpu_budget" },
  apps: { memory: "sandbox_apps_memory_gb", cpus: "sandbox_apps_cpu_budget" },
};
export const IDLE_FIELD = "sandbox_idle_stop_minutes";
export type BudgetPatch = Record<string, number>;
export type SetBudget = (patch: BudgetPatch) => Promise<SandboxReply<object>>;

/** A refusal may carry a question: confirm it and the call is sent again with force. */
export type SandboxAsk = { ask?: string };
export type SetLimits = (
  rowId: string,
  limits: Omit<SandboxLimits, "enforced_by">,
  force?: boolean,
) => Promise<SandboxReply<object> & SandboxAsk>;

export type SandboxOs = "windows" | "macos" | "linux";

/** One budget as the popover shows it: the budget plus who holds it. */
export interface BudgetGroup extends SandboxBudget {
  enforced_by?: SandboxLimits["enforced_by"];
}

export interface LimitsInfo {
  os: SandboxOs;
  budgets: BudgetGroup[];
  idle_stop_minutes: number;
  /** S6.14's cap level; anything below "total" shows `caps_why`. */
  level?: string;
  caps_why?: { why: string; fix?: string };
  /** macOS: the Linux VM's memory today. */
  vm_memory_mb?: number;
  /** This PC's memory. */
  pc_memory_mb?: number;
  /** Windows: the most memory it lets all Linux distros use together. */
  linux_ceiling_mb?: number | null;
}

const OS_NAME: Record<SandboxOs, string> = { windows: "Windows", linux: "Linux", macos: "macOS" };

/** 'held by Windows', or Ducky's watchdog with its check interval. */
export function heldByText(kind: SandboxBudgetKind, os: SandboxOs, by: BudgetGroup["enforced_by"]): string {
  if (by === "watchdog") return `held by Ducky, checked every ${kind === "apps" ? 5 : 15} s`;
  return `held by ${OS_NAME[os]}`;
}

const gb = (mb: number) => Math.round((mb / 1024) * 10) / 10;

interface Draft {
  autoMemory: boolean;
  autoCores: boolean;
  gb: number;
  cores: number;
}

export interface LimitsPopoverProps {
  info: LimitsInfo;
  setBudget: SetBudget;
  /** S6.13's `resize_vm` (macOS). */
  resizeVm?(memoryMb: number): Promise<SandboxReply<object>>;
  /** `wsl_open_settings` (Windows). */
  openWslSettings?(): Promise<unknown>;
  onClose(): void;
}

/** One figure of a budget: slider, number and its own Automatic. */
function Figure({ label, name, unit, value, max, step, auto, onValue, onAuto, autoLabel }: {
  label: string;
  /** The start of each input's accessible name. */
  name: string;
  unit: string;
  value: number;
  max: number;
  step: number;
  auto: boolean;
  autoLabel: string;
  onValue(n: number): void;
  onAuto(on: boolean): void;
}) {
  const min = step;
  return (
    <div className={styles.figure}>
      <span>{label}</span>
      <input type="range" min={min} max={max} step={step} value={value} disabled={auto} aria-label={`${name} slider`}
        onChange={(e) => onValue(Number(e.target.value))} />
      <span className={styles.number}>
        <input type="number" min={min} max={max} step={step} value={value} disabled={auto} aria-label={unit ? `${name} ${unit}` : name}
          onChange={(e) => onValue(Number(e.target.value))} />
        {unit}
      </span>
      <label className={styles.auto}>
        <input type="checkbox" checked={auto} aria-label={autoLabel} onChange={(e) => onAuto(e.target.checked)} />
        Automatic
      </label>
    </div>
  );
}

/** The budgets dialog: three groups, idle minutes, their total, Save. */
export function LimitsPopover({ info, setBudget, resizeVm, openWslSettings, onClose }: LimitsPopoverProps) {
  const { confirm } = useConfirmModal();
  const groups = ORDER.map((k) => info.budgets.find((b) => b.kind === k)).filter((b): b is BudgetGroup => !!b);
  const [drafts, setDrafts] = useState<Record<string, Draft>>(() =>
    Object.fromEntries(groups.map((b) => [b.kind, {
      autoMemory: b.auto_memory ?? b.auto, autoCores: b.auto_cpus ?? b.auto, gb: gb(b.memory_mb), cores: b.cpus,
    }])),
  );
  const [idle, setIdle] = useState(info.idle_stop_minutes);
  const [resize, setResize] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const edit = (kind: string, d: Partial<Draft>) => setDrafts((s) => ({ ...s, [kind]: { ...s[kind], ...d } }));

  const total = groups.reduce((a, b) => a + drafts[b.kind].gb, 0);
  const containers = drafts.containers;
  const offerResize =
    info.os === "macos" && !!resizeVm && !!containers && info.vm_memory_mb != null && containers.gb * 1024 > info.vm_memory_mb;

  const save = async () => {
    const lowered = groups.filter((b) => {
      const d = drafts[b.kind];
      return !d.autoMemory && b.used_memory_mb != null && b.used_memory_mb > d.gb * 1024;
    });
    if (lowered.length) {
      const message = lowered
        .map((b) => `${GROUP_LABELS[b.kind]} use ${formatMb(b.used_memory_mb!)} now. A ${drafts[b.kind].gb} GB budget will stop the largest ones.`)
        .join("\n");
      if ((await confirm({ title: "Lower the budget?", message, confirmLabel: "Lower it", danger: true })) !== true) return;
    }
    const patch: BudgetPatch = { [IDLE_FIELD]: idle };
    for (const b of groups) {
      const d = drafts[b.kind];
      patch[BUDGET_FIELDS[b.kind].memory] = d.autoMemory ? 0 : d.gb;
      patch[BUDGET_FIELDS[b.kind].cpus] = d.autoCores ? 0 : d.cores;
    }
    setBusy(true);
    setError("");
    try {
      const r = await setBudget(patch);
      if (!r.ok) return setError(r.fix ? `${r.error} ${r.fix}` : r.error);
      if (offerResize && resize) {
        const v = await resizeVm!(containers.gb * 1024);
        if (!v.ok) return setError(v.fix ? `${v.error} ${v.fix}` : v.error);
      }
      onClose();
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  };

  // A slider that reaches the PC's own memory, never past it once that is known.
  const maxGb = info.pc_memory_mb ? Math.max(1, Math.floor(info.pc_memory_mb / 1024)) : 64;
  const maxCores = 64;

  return (
    <div className={styles.shade} onMouseDown={(e) => void (e.target === e.currentTarget && onClose())}>
    <div className={styles.dialog} role="dialog" aria-modal="true" aria-label="Sandbox limits"
      onKeyDown={(e) => void (e.key === "Escape" && onClose())}>
      <h2 className={styles.title}>Limits</h2>
      {groups.map((b) => {
        const d = drafts[b.kind];
        const label = GROUP_LABELS[b.kind];
        return (
          <fieldset key={b.kind} className={styles.group} data-testid={`group-${b.kind}`}>
            <legend>
              {label}
              <span className={b.enforced_by === "watchdog" ? styles.heldByDucky : styles.held}>{heldByText(b.kind, info.os, b.enforced_by)}</span>
              {b.used_memory_mb != null ? <span className={styles.used}>{`${formatMb(b.used_memory_mb)} in use`}</span> : null}
            </legend>
            <Figure label="Memory" name={`${label} memory`} unit="GB" value={d.gb} max={Math.max(maxGb, d.gb)} step={0.5} auto={d.autoMemory} autoLabel={`${label} automatic`}
              onValue={(n) => edit(b.kind, { gb: n })} onAuto={(on) => edit(b.kind, { autoMemory: on })} />
            <Figure label="Cores" name={`${label} cores`} unit="" value={d.cores} max={maxCores} step={1} auto={d.autoCores} autoLabel={`${label} cores automatic`}
              onValue={(n) => edit(b.kind, { cores: n })} onAuto={(on) => edit(b.kind, { autoCores: on })} />
          </fieldset>
        );
      })}
      <div className={styles.group}>
      <label className={styles.row}>
        Stop the Linux VM after
        <input type="number" min={1} max={240} value={idle} aria-label="Idle minutes" onChange={(e) => setIdle(Number(e.target.value))} />
        idle minutes
      </label>
      <p className={styles.note} data-testid="limits-total">
        At most <b>{Math.round(total * 10) / 10} GB</b> in total{info.pc_memory_mb ? ` on this ${Math.round(info.pc_memory_mb / 1024)} GB PC` : ""}.
        {" "}Automatic: a quarter of the PC's memory (2 to 8 GB) and half its cores.
      </p>
      {info.linux_ceiling_mb ? (
        <p className={styles.note}>
          Windows lets Linux use up to <b>{formatMb(info.linux_ceiling_mb)}</b> on this PC.{" "}
          {openWslSettings ? (
            <button type="button" className={styles.link} onClick={() => void openWslSettings()}>Open WSL Settings</button>
          ) : null}
        </p>
      ) : null}
      {info.level && info.level !== "total" && info.caps_why ? (
        <p className={styles.note} data-testid="caps-why">
          {info.caps_why.why}
          {info.caps_why.fix ? ` ${info.caps_why.fix}` : ""}
        </p>
      ) : null}
      {offerResize ? (
        <label className={styles.row}>
          <input type="checkbox" checked={resize} onChange={(e) => setResize(e.target.checked)} />
          Resize the Linux VM (containers restart)
        </label>
      ) : null}
      {error ? <p className={styles.error} role="alert">{error}</p> : null}
      </div>
      <div className={styles.actions}>
        <button type="button" className={styles.ghost} onClick={onClose}>Cancel</button>
        <button type="button" className={styles.primary} disabled={busy} onClick={() => void save()}>Save</button>
      </div>
    </div>
    </div>
  );
}

/** A row's 'Limits' button: memory and CPU caps for one app, container, service or cluster. */
export function RowLimitsButton({ row, setLimits, title = row.name, className = "settings-btn" }: {
  row: SandboxRow;
  setLimits: SetLimits;
  /** What the popover is for, e.g. "shop › api". */
  title?: string;
  className?: string;
}) {
  const { confirm } = useConfirmModal();
  const [open, setOpen] = useState(false);
  const [memory, setMemory] = useState(row.limits?.memory_mb ?? 512);
  const [cpus, setCpus] = useState(row.limits?.cpus ?? 1);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const apply = async () => {
    setBusy(true);
    setError("");
    try {
      let r = await setLimits(row.id, { memory_mb: memory, cpus });
      if (!r.ok && r.ask) {
        if ((await confirm({ title: `Limits for ${row.name}`, message: r.ask, confirmLabel: "Apply anyway", danger: true })) !== true) return;
        r = await setLimits(row.id, { memory_mb: memory, cpus }, true);
      }
      if (!r.ok) return setError(r.fix ? `${r.error} ${r.fix}` : r.error);
      setOpen(false);
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  };

  return (
    <span className={styles.anchor}>
      <button type="button" className={className} aria-expanded={open} onClick={() => setOpen((o) => !o)}>Limits</button>
      {open ? (
        <div className={styles.popover} role="dialog" aria-label={`Limits for ${row.name}`}
          onKeyDown={(e) => void (e.key === "Escape" && setOpen(false))}>
          <h3 className={styles.popTitle}>Limits for {title}</h3>
          <label className={styles.cap}>
            <span>Memory cap</span>
            <input type="number" min={64} step={64} value={memory} aria-label="Memory cap (MB)" onChange={(e) => setMemory(Number(e.target.value))} />
            <span>MB</span>
          </label>
          <label className={styles.cap}>
            <span>CPU cap</span>
            <input type="number" min={0.25} step={0.25} value={cpus} aria-label="CPU cap" onChange={(e) => setCpus(Number(e.target.value))} />
            <span>cores</span>
          </label>
          <p className={styles.note}>{row.meter ? `Uses ${formatMb(row.meter.memory_mb)} now · applies at once` : "Applies at once"}</p>
          {error ? <p className={styles.error} role="alert">{error}</p> : null}
          <div className={styles.actions}>
            <button type="button" className={styles.primary} disabled={busy} onClick={() => void apply()}>Apply</button>
          </div>
        </div>
      ) : null}
    </span>
  );
}

/** Settings › App data's 'Sandbox limits…': the Sandbox tab with the budgets popover open. */
export function openSandboxLimits(): void {
  // ponytail: no chat behind this target; S8.11's opener keeps a target only with a conv_id.
  requestOpenSandboxTab({ conv_id: "", pane: LIMITS_PANE });
}

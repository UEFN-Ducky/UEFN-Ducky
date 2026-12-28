// The sandbox's settings on one page: read together, saved together. The generation the page
// read goes back with the save, so a change made in another window is never overwritten.
// What moves data, holds a secret or opens the sandbox further has its own dialog: the page
// shows it and opens that dialog, and never saves it itself.
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import type { SandboxBudgetKind, SandboxReply } from "../../types/panel";
import { BUDGET_FIELDS, GROUP_LABELS, IDLE_FIELD, PROJECTS_FIELD, ProjectBudgets, type ProjectBudgetMap } from "./LimitsPopover";
import styles from "./SettingsPage.module.css";

/** The saved fields by their settings names; 0, empty and false mean off or automatic. */
export interface SettingsValues {
  sandbox_memory_budget_gb: number;
  sandbox_cpu_budget: number;
  sandbox_cluster_memory_gb: number;
  sandbox_cluster_cpu_budget: number;
  sandbox_apps_memory_gb: number;
  sandbox_apps_cpu_budget: number;
  sandbox_idle_stop_minutes: number;
  sandbox_project_budgets: ProjectBudgetMap;
  sandbox_cleanup_days: number;
  sandbox_cleanup_gb: number;
  sandbox_autostart: unknown[];
  sandbox_notices: Record<string, unknown>;
  sandbox_data_dir: string;
  sandbox_vm_disk_gb: number;
  sandbox_slow_vm: boolean;
  sandbox_proxy: Record<string, unknown>;
  sandbox_certs: unknown[];
  sandbox_mirrors: Record<string, unknown>;
  sandbox_home_ports: boolean;
  sandbox_own_kubectl: boolean;
  sandbox_engine_door: boolean;
}

/** `sandbox_settings_get`'s answer, and `sandbox_settings_set`'s after a save. */
export interface SettingsAnswer {
  settings: SettingsValues;
  /** What 0 means on this PC, by field. */
  automatic: Partial<Record<keyof SettingsValues, number>>;
  /** Memory each running project uses now, in MB. */
  projects_use: Record<string, number>;
  /** On a Mac or Windows on ARM: that the new features come later there. */
  later_line?: string | null;
}

/** The fields another dialog saves. */
export type SettingsDialog =
  | "sandbox_data_dir"
  | "sandbox_vm_disk_gb"
  | "sandbox_slow_vm"
  | "sandbox_proxy"
  | "sandbox_certs"
  | "sandbox_mirrors"
  | "sandbox_home_ports"
  | "sandbox_own_kubectl"
  | "sandbox_engine_door";

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface SettingsPageApi {
  settings_get(): Promise<SandboxReply<SettingsAnswer>>;
  /** Only the changed fields, with the generation they were read at. */
  settings_set(settings: Partial<SettingsValues>, generation: number): Promise<SandboxReply<SettingsAnswer>>;
  /** Opens the dialog that saves `field`; resolves when it closed. Absent = no button. */
  open_dialog?(field: SettingsDialog): Promise<unknown>;
}

const KINDS: SandboxBudgetKind[] = ["containers", "clusters", "apps"];
const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

/** The fields of `draft` that differ from `saved`. */
export function changedFields(saved: SettingsValues, draft: SettingsValues): Partial<SettingsValues> {
  return Object.fromEntries(Object.entries(draft).filter(([key, value]) => !same(value, saved[key as keyof SettingsValues])));
}

/** A start entry's name: a project's name, or an object that carries it. */
function entryName(entry: unknown): string {
  if (typeof entry === "string") return entry;
  const e = (entry ?? {}) as { project?: unknown; name?: unknown };
  return String(e.project ?? e.name ?? "Unnamed project");
}

function Card({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section aria-label={title} className={styles.card}>
      <h3>{title}</h3>
      {children}
    </section>
  );
}

interface Loaded extends SettingsAnswer {
  generation: number;
}

export default function SettingsPage({ api, narrow = false }: { api: SettingsPageApi; narrow?: boolean }) {
  const [page, setPage] = useState<Loaded | null>(null);
  const [draft, setDraft] = useState<SettingsValues | null>(null);
  const [error, setError] = useState("");
  const [stale, setStale] = useState(false);
  const [saved, setSaved] = useState(false);
  const [busy, setBusy] = useState(false);
  // Only the newest read or save may fill the page, and none after it closed.
  const turn = useRef(0);

  const take = useCallback((r: Loaded) => {
    setPage(r);
    setDraft(r.settings);
    setStale(false);
    setError("");
  }, []);

  const load = useCallback(async () => {
    const mine = ++turn.current;
    setSaved(false);
    try {
      const r = await api.settings_get();
      if (mine !== turn.current) return;
      if (r.ok) take(r);
      else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
    } catch (e) {
      if (mine === turn.current) setError((e as Error).message);
    }
  }, [api, take]);

  useEffect(() => {
    void load();
    return () => {
      turn.current++;
    };
  }, [load]);

  if (!page || !draft) {
    return (
      <div className={styles.page} data-narrow={String(narrow)}>
        {error ? (
          <p className={styles.error} role="alert">
            {error} <button type="button" onClick={() => void load()}>Load again</button>
          </p>
        ) : (
          <p role="status">Loading…</p>
        )}
      </div>
    );
  }

  const changes = changedFields(page.settings, draft);
  const dirty = Object.keys(changes).length > 0;
  const set = <K extends keyof SettingsValues>(key: K, value: SettingsValues[K]) => {
    setSaved(false);
    setDraft((d) => (d ? { ...d, [key]: value } : d));
  };

  async function save() {
    const mine = ++turn.current;
    setBusy(true);
    setError("");
    try {
      const r = await api.settings_set(changes, page!.generation);
      if (mine !== turn.current) return;
      if (r.ok) {
        take(r);
        setSaved(true);
      } else {
        setStale(r.code === "stale_generation");
        setError(r.fix && r.code !== "stale_generation" ? `${r.error} ${r.fix}` : r.error);
      }
    } catch (e) {
      if (mine === turn.current) setError((e as Error).message);
    } finally {
      setBusy(false);
    }
  }

  const number = (key: keyof SettingsValues, name: string, unit: string, min: number, max: number, step = 1) => (
    <label>
      <input type="number" min={min} max={max} step={step} value={Number(draft[key])} aria-label={name}
        onChange={(e) => set(key, Number(e.target.value) as never)} />
      {unit}
    </label>
  );
  // An open dialog saves its own field, so the page reads again after it. With unsaved
  // changes here that read would drop them: save or load again first.
  const change = (field: SettingsDialog, what: string) =>
    api.open_dialog ? (
      <button type="button" aria-label={`Change ${what}`} disabled={dirty || busy} title={dirty ? "Save your changes first" : undefined}
        onClick={() => void api.open_dialog!(field).then(load, (e: Error) => setError(e.message))}>
        Change…
      </button>
    ) : null;
  const shown = (field: SettingsDialog, label: string, value: ReactNode) => (
    <div className={styles.row}>
      <span className={styles.label}>{label}</span>
      <span className={styles.value}>{value}</span>
      {change(field, label.toLowerCase())}
    </div>
  );
  const chip = (on: boolean) => <span className={`${styles.chip} ${on ? styles.on : ""}`}>{on ? "On" : "Off"}</span>;
  const count = (n: number, one: string) => (n === 0 ? "None" : `${n} ${one}${n === 1 ? "" : "s"}`);
  const s = page.settings;
  const auto = page.automatic;
  const containersGb = draft.sandbox_memory_budget_gb || auto.sandbox_memory_budget_gb || 0;

  return (
    <div className={styles.page} data-narrow={String(narrow)}>
      {page.later_line ? <p className={styles.muted}>{page.later_line}</p> : null}
      <div className={styles.cards}>
        <Card title="Budgets">
          {KINDS.map((kind) => {
            const memory = BUDGET_FIELDS[kind].memory as "sandbox_memory_budget_gb";
            const cpus = BUDGET_FIELDS[kind].cpus as "sandbox_cpu_budget";
            const label = GROUP_LABELS[kind];
            return (
              <div key={kind} className={styles.row}>
                <span className={styles.label}>{label}</span>
                {number(memory, `${label} memory GB`, "GB", 0, 64, 0.5)}
                {number(cpus, `${label} cores`, "cores", 0, 64)}
                <span className={styles.muted}>{`Automatic: ${auto[memory] ?? "?"} GB, ${auto[cpus] ?? "?"} cores`}</span>
              </div>
            );
          })}
          <p className={styles.muted}>0 = automatic.</p>
          <h4>Per project</h4>
          <ProjectBudgets budgets={draft[PROJECTS_FIELD]} usedMb={page.projects_use} totalGb={containersGb} onChange={(next) => set(PROJECTS_FIELD, next)} />
        </Card>

        <Card title="VM">
          <div className={styles.row}>
            <span className={styles.label}>Stop the Linux VM when idle</span>
            {number(IDLE_FIELD, "Idle minutes", "minutes", 1, 240)}
          </div>
          {shown("sandbox_vm_disk_gb", "Disk size", s.sandbox_vm_disk_gb ? `${s.sandbox_vm_disk_gb} GB` : "As it was made")}
          {shown("sandbox_slow_vm", "Slow VM", chip(s.sandbox_slow_vm))}
        </Card>

        <Card title="Data">
          {shown("sandbox_data_dir", "Location", s.sandbox_data_dir || "Ducky's own folder")}
        </Card>

        <Card title="Cleanup">
          <div className={styles.row}>
            <span className={styles.label}>Clean up what is unused for</span>
            {number("sandbox_cleanup_days", "Cleanup days", "days", 0, 365)}
          </div>
          <div className={styles.row}>
            <span className={styles.label}>Clean up past</span>
            {number("sandbox_cleanup_gb", "Cleanup GB", "GB", 0, 2048)}
          </div>
          <p className={styles.muted}>0 = never. Volumes and backups are never cleaned up.</p>
        </Card>

        <Card title="Start with Ducky">
          {draft.sandbox_autostart.length === 0 ? (
            <p className={styles.muted}>No project starts with Ducky.</p>
          ) : (
            <ul className={styles.list}>
              {draft.sandbox_autostart.map((entry, i) => (
                <li key={`${entryName(entry)}-${i}`} className={styles.row}>
                  <span className={styles.label}>{entryName(entry)}</span>
                  <button type="button" aria-label={`Don't start ${entryName(entry)}`}
                    onClick={() => set("sandbox_autostart", draft.sandbox_autostart.filter((_, at) => at !== i))}>
                    Remove
                  </button>
                </li>
              ))}
            </ul>
          )}
        </Card>

        <Card title="Network">
          {shown("sandbox_proxy", "Proxy", Object.keys(s.sandbox_proxy).length ? "Set" : "None")}
          {shown("sandbox_certs", "Certificates", count(s.sandbox_certs.length, "certificate"))}
          {shown("sandbox_mirrors", "Registry mirrors", count(Object.keys(s.sandbox_mirrors).length, "mirror"))}
          {shown("sandbox_home_ports", "Ports on the home network", chip(s.sandbox_home_ports))}
          {shown("sandbox_own_kubectl", "Own kubectl", chip(s.sandbox_own_kubectl))}
          {shown("sandbox_engine_door", "Own tools on the engine", chip(s.sandbox_engine_door))}
        </Card>
      </div>

      <div className={styles.actions}>
        {error ? <p className={styles.error} role="alert">{error}</p> : null}
        {saved && !dirty ? <p className={styles.muted} role="status">Saved</p> : null}
        {stale ? <button type="button" onClick={() => void load()}>Load again</button> : null}
        <button type="button" className={styles.save} disabled={!dirty || busy || stale} onClick={() => void save()}>Save</button>
      </div>
    </div>
  );
}

// Two rules on the Settings page, both off at first: cleaning up unused images and build cache
// on its own, and the projects that start with Ducky. Volumes and backups are never cleaned up.
import { useCallback, useEffect, useRef, useState } from "react";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./StoragePage.module.css";

export type CleanupMode = "off" | "age" | "size";

export interface CleanupRule {
  mode: CleanupMode;
  days: number;
  /** Build cache goes earlier than the rest. */
  build_hours: number;
  gb: number;
}

export interface CleanupLast {
  /** Unix seconds. */
  at: number;
  count: number;
  removed: string[];
  failed: string[];
  freed_mb: number | null;
  /** Why it didn't run; "" when it did. */
  error: string;
}

export interface CleanupNow {
  /** False: the VM sleeps and is not woken to look. */
  awake: boolean;
  count: number;
  items: { id: string; name: string; kind: string; size_mb: number | null; unused_days: number }[];
  total_mb: number;
  /** How many have no known size. */
  unmeasured: number;
}

export interface StartProject {
  project: string;
  name: string;
  chat_id: string;
  chat_title?: string;
  on: boolean;
}

type Saved = { rule: CleanupRule; start: CleanupRule; last: CleanupLast | null };

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface ScheduleCardApi {
  /** sandbox_schedule("get") */
  rule(): Promise<SandboxAnswer<Saved>>;
  /** sandbox_schedule("set", rule) */
  setRule(rule: CleanupRule): Promise<SandboxAnswer<Saved>>;
  /** sandbox_schedule("preview", rule): removes nothing. */
  wouldGo(rule: CleanupRule): Promise<SandboxAnswer<CleanupNow>>;
  /** sandbox_autostart("", false): only lists. */
  projects(): Promise<SandboxAnswer<{ projects: StartProject[] }>>;
  /** sandbox_autostart(project, on) */
  setProject(project: string, on: boolean): Promise<SandboxAnswer<{ projects: StartProject[] }>>;
}

const size = (mb: number) => (mb >= 1024 ? `${(mb / 1024).toFixed(1).replace(/\.0$/, "")} GB` : `${Math.round(mb)} MB`);

const MODES: { id: CleanupMode; label: string }[] = [
  { id: "off", label: "Off" },
  { id: "age", label: "By age" },
  { id: "size", label: "By size" },
];

const same = (a: CleanupRule, b: CleanupRule) => a.mode === b.mode && a.days === b.days && a.build_hours === b.build_hours && a.gb === b.gb;
const whole = (n: number) => Number.isInteger(n) && n >= 1;

function ruleText(rule: CleanupRule): string {
  return rule.mode === "age" ? `Older than ${rule.days} day${rule.days === 1 ? "" : "s"}` : `Down to ${rule.gb} GB`;
}

function nowText(now: CleanupNow): string {
  if (!now.awake) return "Ducky's Linux VM is asleep, so what would go now isn't known";
  if (now.count === 0) return "nothing would go now";
  const total = `${size(now.total_mb)} would go now`;
  return now.unmeasured ? `${total}, and ${now.unmeasured} of unknown size` : total;
}

function lastText(last: CleanupLast): string {
  if (last.error) return `It didn't run: ${last.error}`;
  const freed = last.freed_mb === null ? "" : `, ${size(last.freed_mb)} freed`;
  const failed = last.failed.length ? `, ${last.failed.length} couldn't be removed` : "";
  return `${last.count} removed${freed}${failed}`;
}

export default function ScheduleCard({ api, waitMs = 400 }: { api: ScheduleCardApi; waitMs?: number }) {
  const [saved, setSaved] = useState<Saved | null>(null);
  const [rule, setRule] = useState<CleanupRule | null>(null);
  const [now, setNow] = useState<CleanupNow | null>(null);
  const [projects, setProjects] = useState<StartProject[] | null>(null);
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState("");
  const [startMsg, setStartMsg] = useState("");
  const live = useRef(true);

  const take = useCallback((r: SandboxAnswer<Saved>) => {
    if (!live.current) return;
    if (!r.ok) return setMsg(r.error);
    setMsg("");
    setSaved(r);
    setRule(r.rule);
  }, []);

  useEffect(() => {
    live.current = true;
    void api.rule().then(take);
    void api.projects().then((r) => {
      if (!live.current) return;
      if (r.ok) setProjects(r.projects);
      else setStartMsg(r.error);
    });
    return () => {
      live.current = false;
    };
  }, [api, take]);

  const valid = !!rule && whole(rule.days) && whole(rule.build_hours) && whole(rule.gb);

  // What the rule on screen would remove, saved or not; asked once the typing rests.
  useEffect(() => {
    setNow(null);
    if (!rule || rule.mode === "off" || !valid) return;
    let stopped = false;
    const timer = setTimeout(() => {
      void api.wouldGo(rule).then((r) => {
        if (stopped) return;
        if (r.ok) setNow(r);
        else setMsg(r.error);
      });
    }, waitMs);
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [api, rule, valid, waitMs]);

  async function save() {
    if (!rule) return;
    setBusy(true);
    take(await api.setRule(rule));
    if (live.current) setBusy(false);
  }

  async function flip(p: StartProject) {
    setBusy(true);
    const r = await api.setProject(p.project, !p.on);
    if (!live.current) return;
    setBusy(false);
    setStartMsg(r.ok ? "" : r.error);
    if (r.ok) setProjects(r.projects);
  }

  const number = (key: "days" | "build_hours" | "gb", label: string, unit: string) =>
    rule && (
      <label>
        {label}{" "}
        <input type="number" min={1} step={1} aria-label={label} value={Number.isNaN(rule[key]) ? "" : rule[key]} onChange={(e) => setRule({ ...rule, [key]: e.target.valueAsNumber })} /> {unit}
      </label>
    );

  return (
    <>
      <section aria-label="Clean up on its own" className={styles.card}>
        <div className={styles.cardHead}>
          <h3>Clean up on its own</h3>
          {saved && <span className={`${styles.badge} ${saved.rule.mode === "off" ? "" : styles.safe}`}>{saved.rule.mode === "off" ? "Off" : ruleText(saved.rule)}</span>}
        </div>
        <p className={styles.muted}>
          Removes unused images and build cache, at most once a day while the Linux VM is awake and no job runs. Volumes and backups always stay.
        </p>
        {rule && (
          <>
            <div role="radiogroup" aria-label="Cleanup rule" className={styles.cardHead}>
              {MODES.map((m) => (
                <label key={m.id}>
                  <input type="radio" name="sandbox-cleanup-rule" checked={rule.mode === m.id} onChange={() => setRule({ ...rule, mode: m.id })} /> {m.label}
                </label>
              ))}
            </div>
            {rule.mode === "age" && (
              <div className={styles.cardHead}>
                {number("days", "Unused for", "days")}
                {number("build_hours", "Build cache unused for", "hours")}
              </div>
            )}
            {rule.mode === "size" && <div className={styles.cardHead}>{number("gb", "Keep images and cache under", "GB")}</div>}
            {rule.mode !== "off" && !valid && <p className={styles.warn}>Use whole numbers from 1.</p>}
            {rule.mode !== "off" && valid && (
              <>
                <p data-testid="would-go">
                  {ruleText(rule)} · {now ? nowText(now) : "looking…"}. Volumes stay.
                </p>
                {rule.mode === "age" && <p className={styles.muted}>Age counts from when Ducky first saw something unused.</p>}
                {!!now?.items.length && (
                  <ul className={styles.list}>
                    {now.items.map((i) => (
                      <li key={i.id}>
                        {i.name}
                        <span className={styles.muted}>
                          {i.size_mb === null ? "size not measured" : size(i.size_mb)} · unused {i.unused_days} day{i.unused_days === 1 ? "" : "s"}
                        </span>
                      </li>
                    ))}
                  </ul>
                )}
              </>
            )}
            <div className={styles.apply}>
              <button type="button" disabled={busy || !valid || !saved || same(rule, saved.rule)} onClick={() => void save()}>
                Save
              </button>
            </div>
          </>
        )}
        {saved?.last && (
          <p className={styles.muted} data-testid="last-cleanup" title={[...saved.last.removed, ...saved.last.failed].join("\n")}>
            Last time, {new Date(saved.last.at * 1000).toLocaleString()}: {lastText(saved.last)}
          </p>
        )}
        {msg && <p role="alert">{msg}</p>}
      </section>

      <section aria-label="Start with Ducky" className={styles.card}>
        <h3>Start with Ducky</h3>
        <p className={styles.muted}>A minute after Ducky opens, these projects start one after another. That wakes the Linux VM.</p>
        {projects?.length === 0 && <p className={styles.muted}>No projects yet.</p>}
        {!!projects?.length && (
          <ul className={styles.list}>
            {projects.map((p) => (
              <li key={`${p.chat_id}/${p.project}`}>
                <label>
                  <input type="checkbox" role="switch" aria-label={`Start ${p.name} with Ducky`} checked={p.on} disabled={busy} onChange={() => void flip(p)} />
                  {p.name}
                </label>
                {p.chat_title && <span className={styles.muted}>{p.chat_title}</span>}
              </li>
            ))}
          </ul>
        )}
        {startMsg && <p role="alert">{startMsg}</p>}
      </section>
    </>
  );
}

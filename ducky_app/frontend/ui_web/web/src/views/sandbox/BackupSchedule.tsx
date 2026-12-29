// A volume's backups by the clock: off, every day or every week, and how many of them stay.
// A choice counts at once. Backups made by hand are never removed by it.
import { useEffect, useRef, useState } from "react";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./VolumesPage.module.css";

export type BackupEvery = "off" | "day" | "week";

export interface BackupRule {
  every: BackupEvery;
  keep: number;
  /** Stop what uses the volume for the copy, and start it again. */
  stop: boolean;
}

export interface VolumeSchedule {
  volume_id: string;
  volume: string;
  project: string;
  chat_id: string;
  rule: BackupRule;
  running: boolean;
  /** Unix seconds, like every time here: the next one, or the next try. null = off. */
  next: number | null;
  /** Set once it is due and not made yet. */
  due_since: number | null;
  /** False: the Linux machine sleeps and is not woken for a backup. */
  awake: boolean;
  last: { at: number; id: string; size_mb: number; stopped: string[]; note: string } | null;
  failed: { at: number; why: string } | null;
}

type One = Promise<SandboxAnswer<{ schedule: VolumeSchedule }>>;

export interface BackupScheduleApi {
  /** Every volume that ever had a schedule. */
  all(): Promise<SandboxAnswer<{ schedules: VolumeSchedule[] }>>;
  get(volume_id: string): One;
  set(volume_id: string, rule: BackupRule): One;
  /** The scheduled backup now, due or not. */
  tryNow(volume_id: string): One;
}

const OFF: BackupRule = { every: "off", keep: 7, stop: false };
const CHOICES: { id: BackupEvery; label: string }[] = [
  { id: "off", label: "Off" },
  { id: "day", label: "Every day" },
  { id: "week", label: "Every week" },
];
const KEEPS = [1, 2, 3, 5, 7, 14, 30];
const DAY = 86400;

const when = (t: number) => new Date(t * 1000).toLocaleString();

/** When the next one comes, in words. */
export function nextText(s: VolumeSchedule, now: number): string {
  if (s.running) return "Backing up now…";
  if (s.next === null) return "";
  if (s.due_since !== null && !s.awake) return `Due since ${when(s.due_since)}: it is made when the Linux machine runs next.`;
  if (s.failed) return `Next try: ${when(Math.max(s.next, now))} or when the Linux machine runs next.`;
  if (s.due_since !== null) return "Due now: it is made within a few minutes.";
  return `Next: ${s.next - now <= DAY ? "tonight" : new Date(s.next * 1000).toLocaleDateString()} or when the Linux machine runs next.`;
}

function lastText(last: NonNullable<VolumeSchedule["last"]>): string {
  const how = last.stopped.length ? `${last.stopped.join(", ")} was stopped for it.` : "Nothing used the volume.";
  return `Last one: ${when(last.at)}, checked. ${how}`;
}

interface Props {
  api: BackupScheduleApi;
  volumeId: string;
  name: string;
  /** Absent = it never had a schedule. */
  state?: VolumeSchedule;
  /** What uses the volume now, in plain names. */
  uses: string[];
  now: number;
  pollMs?: number;
  onChange: (state: VolumeSchedule) => void;
  /** A backup that ran has ended: the page's list is old. */
  onEnded?: () => void;
}

export default function BackupSchedule({ api, volumeId, name, state, uses, now, pollMs = 1000, onChange, onEnded }: Props) {
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState("");
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => void (alive.current = false);
  }, []);
  const rule = state?.rule ?? OFF;
  const running = !!state?.running;

  const calls = useRef({ onChange, onEnded });
  calls.current = { onChange, onEnded };
  useEffect(() => {
    if (!running) return;
    let timer: ReturnType<typeof setTimeout>;
    let stopped = false;
    const look = async () => {
      const r = await api.get(volumeId).catch(() => null);
      if (stopped) return;
      if (r?.ok && !r.schedule.running) {
        calls.current.onChange(r.schedule);
        calls.current.onEnded?.();
      } else timer = setTimeout(() => void look(), pollMs);
    };
    timer = setTimeout(() => void look(), pollMs);
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [api, volumeId, running, pollMs]);

  async function ask(call: One) {
    setBusy(true);
    setMsg("");
    const r = await call.catch((e: unknown) => ({ ok: false as const, error: String((e as Error)?.message ?? e), fix: undefined }));
    if (!alive.current) return;
    setBusy(false);
    if (r.ok) onChange(r.schedule);
    else setMsg(r.fix ? `${r.error} ${r.fix}` : r.error);
  }
  const save = (change: Partial<BackupRule>) => void ask(api.set(volumeId, { ...rule, ...change }));

  const label = CHOICES.find((c) => c.id === rule.every)?.label ?? "Off";
  const keeps = KEEPS.includes(rule.keep) ? KEEPS : [...KEEPS, rule.keep].sort((a, b) => a - b);
  const users = uses.join(", ");

  return (
    <details aria-label={`Scheduled backups of ${name}`}>
      <summary className={styles.muted}>
        Backups by themselves: {label}
        {state?.failed ? " · the last try failed" : ""}
      </summary>
      <div className={styles.actions} role="radiogroup" aria-label={`Back up ${name} by itself`}>
        {CHOICES.map((c) => (
          <label key={c.id}>
            <input type="radio" name={`backup-every-${volumeId}`} checked={rule.every === c.id} disabled={busy} onChange={() => save({ every: c.id })} /> {c.label}
          </label>
        ))}
        {rule.every !== "off" && (
          <label>
            Keep the last{" "}
            <select aria-label="Keep the last" value={rule.keep} disabled={busy} onChange={(e) => save({ keep: Number(e.target.value) })}>
              {keeps.map((n) => (
                <option key={n} value={n}>
                  {n}
                </option>
              ))}
            </select>
          </label>
        )}
      </div>
      {rule.every !== "off" && (
        <>
          <div className={styles.actions}>
            <label>
              <input type="checkbox" checked={rule.stop} disabled={busy} onChange={(e) => save({ stop: e.target.checked })} /> Stop {users || "what uses it"} for the copy, then start it again
            </label>
          </div>
          {!rule.stop && <p className={styles.muted}>{users ? `While ${users} runs, no backup is made.` : "While something uses the volume, no backup is made."}</p>}
          <p className={styles.muted}>Older scheduled backups go once a new one is checked. Backups you make yourself stay.</p>
          {state && <p role="status">{nextText(state, now)}</p>}
        </>
      )}
      {state?.last && <p className={styles.muted}>{lastText(state.last)}</p>}
      {state?.last?.note && <p className={styles.warn}>{state.last.note}</p>}
      {state?.failed && rule.every !== "off" && !running && (
        <div className={styles.actions}>
          <span className={styles.warn}>
            Failed {when(state.failed.at)}: {state.failed.why} No older backup was removed.
          </span>
          <button type="button" disabled={busy} onClick={() => void ask(api.tryNow(volumeId))}>
            Try now
          </button>
        </div>
      )}
      {msg && <p role="alert">{msg}</p>}
    </details>
  );
}

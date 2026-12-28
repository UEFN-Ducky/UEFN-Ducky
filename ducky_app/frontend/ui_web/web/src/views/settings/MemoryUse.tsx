/**
 * Who uses the memory, chat by chat (Settings > General): one line in plain words, then Ducky
 * itself, each chat, the Linux VM and the rest, biggest first. The rows add up to the total.
 * It looks only while it is on screen.
 */
import { useCallback, useEffect, useRef, useState } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import type { MemoryUseAnswer, MemoryUseRow } from "../../types/panel";
import { setVisibleInterval } from "../../utils/visibleInterval";
import styles from "./MemoryUse.module.css";

const LOOK_MS = 5_000;
/** Rows shown before "Show all". */
const FEW = 8;

export interface MemoryUseApi {
  /** null: this PC could not be looked at. */
  look: () => Promise<MemoryUseAnswer | null>;
  stop: (chatId: string) => Promise<{ ok: boolean; error?: string }>;
}

export function fmtSize(mb: number): string {
  return mb < 1024 ? `${mb} MB` : `${(mb / 1024).toFixed(1)} GB`;
}

/** What a row is made of: "agent 0.6 GB · programs 2.0 GB". Parts under 1 MB are left out. */
function partsOf(row: MemoryUseRow): string {
  const parts: [string, number | undefined][] = [
    ["window", row.window_mb],
    ["background", row.background_mb],
    ["plugins", row.plugins_mb],
    ["agent", row.agent_mb],
    ["shells", row.shells_mb],
    ["programs", row.programs_mb],
    ["containers", row.containers_mb],
    ["file cache", row.file_cache_mb],
  ];
  return parts.filter(([, mb]) => mb).map(([name, mb]) => `${name} ${fmtSize(mb ?? 0)}`).join(" · ");
}

interface Group {
  key: string;
  title: string;
  mb: number;
  rows: MemoryUseRow[];
  team: boolean;
}

/** Chats of one team together, everything else a group of its own; biggest first. */
export function groupRows(rows: MemoryUseRow[]): Group[] {
  const groups = new Map<string, Group>();
  for (const row of rows) {
    const team = Boolean(row.team_id);
    const key = team ? `team:${row.team_id}` : `${row.kind}:${row.id ?? ""}`;
    const group = groups.get(key) ?? { key, title: team ? row.team || "A team" : row.title, mb: 0, rows: [], team };
    group.mb += row.mb;
    group.rows.push(row);
    groups.set(key, group);
  }
  return [...groups.values()].sort((a, b) => b.mb - a.mb);
}

function Bar({ mb, total }: { mb: number; total: number }) {
  return (
    <div className={styles.bar} aria-hidden>
      <i style={{ width: `${total ? Math.max(1, Math.round((mb / total) * 100)) : 0}%` }} />
    </div>
  );
}

function Row({ row, total, stopping, onStop }: { row: MemoryUseRow; total: number; stopping: boolean; onStop: (row: MemoryUseRow) => void }) {
  return (
    <li className={styles.row} data-kind={row.kind}>
      <div className={styles.line}>
        <span className={styles.name} title={row.title}>{row.title}</span>
        <span className={styles.size}>{fmtSize(row.mb)}</span>
        {row.kind === "chat" ? (
          <button type="button" className={styles.stop} disabled={stopping} aria-label={`Stop ${row.title}`} onClick={() => onStop(row)}>
            {stopping ? "Stopping…" : "Stop"}
          </button>
        ) : null}
      </div>
      <Bar mb={row.mb} total={total} />
      <div className={styles.facts}>
        <span>{partsOf(row)}</span>
        {row.programs?.map((p) => <span key={p.name} className={styles.chip}>{p.count > 1 ? `${p.count} × ${p.name}` : p.name}</span>)}
      </div>
    </li>
  );
}

export default function MemoryUse({ api }: { api: MemoryUseApi }) {
  const { confirm } = useConfirmModal();
  const [seen, setSeen] = useState<MemoryUseAnswer | null>(null);
  const [failed, setFailed] = useState(false);
  const [error, setError] = useState("");
  const [stopping, setStopping] = useState<string[]>([]);
  const [all, setAll] = useState(false);
  const looking = useRef(false);
  const mounted = useRef(true);

  const look = useCallback(async () => {
    // A slow look is waited for, never doubled.
    if (looking.current) return;
    looking.current = true;
    const answer = await api.look().catch(() => null);
    looking.current = false;
    if (!mounted.current) return;
    if (answer) setSeen(answer);
    setFailed(!answer);
  }, [api]);

  useEffect(() => {
    mounted.current = true;
    void look();
    const stop = setVisibleInterval(() => void look(), LOOK_MS);
    return () => {
      mounted.current = false;
      stop();
    };
  }, [look]);

  const onStop = async (row: MemoryUseRow) => {
    const id = row.id;
    if (!id) return;
    const sure = await confirm({
      title: "Stop this chat?",
      message: `"${row.title}" stops working, and its terminals and programs close. The chat and its files stay. Containers keep running: stop them in the Sandbox tab.`,
      confirmLabel: "Stop",
      danger: true,
    });
    if (sure !== true) return;
    setError("");
    setStopping((ids) => [...ids, id]);
    const done = await api.stop(id).catch(() => ({ ok: false, error: undefined }));
    if (!mounted.current) return;
    setStopping((ids) => ids.filter((other) => other !== id));
    if (!done.ok) setError(done.error || `Could not stop "${row.title}".`);
    void look();
  };

  if (!seen) {
    return <p className={styles.quiet}>{failed ? "Could not look at this PC's memory. Trying again." : "Looking…"}</p>;
  }
  const groups = groupRows(seen.rows);
  const shown = all ? groups : groups.slice(0, FEW);
  const rowOf = (row: MemoryUseRow) => (
    <Row key={`${row.kind}:${row.id ?? ""}`} row={row} total={seen.total_mb} stopping={stopping.includes(row.id ?? "")} onStop={(r) => void onStop(r)} />
  );
  return (
    <div className={styles.card} data-testid="memory-use">
      <p className={styles.headline}>{seen.text}</p>
      {error ? <p role="alert" className={styles.error}>{error}</p> : null}
      <ul className={styles.list}>
        {shown.map((group) =>
          group.team ? (
            <li key={group.key} className={styles.row} data-kind="team">
              <details>
                <summary className={styles.line}>
                  <span className={styles.name} title={group.title}>{group.title}</span>
                  <span className={styles.chip}>{group.rows.length === 1 ? "1 chat" : `${group.rows.length} chats`}</span>
                  <span className={styles.size}>{fmtSize(group.mb)}</span>
                </summary>
                <ul className={styles.inner}>{group.rows.map(rowOf)}</ul>
              </details>
              <Bar mb={group.mb} total={seen.total_mb} />
            </li>
          ) : (
            group.rows.map(rowOf)
          ),
        )}
      </ul>
      {groups.length > FEW ? (
        <button type="button" className={styles.stop} onClick={() => setAll(!all)}>{all ? "Show fewer" : `Show all ${groups.length}`}</button>
      ) : null}
      {seen.ended.length ? (
        <div className={styles.ended}>
          <h4>Ended in the last ten minutes</h4>
          <ul>{seen.ended.map((row) => <li key={`${row.id}:${row.name}`}>{row.text}</li>)}</ul>
        </div>
      ) : null}
    </div>
  );
}

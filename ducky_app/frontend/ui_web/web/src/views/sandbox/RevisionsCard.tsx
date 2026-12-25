// A project's applied revisions: what changed, how it ended, two side by side, and the way
// back. Going back is the present change apply (sandbox_change_propose / _apply): it returns a
// service's image to its last healthy run, so a revision with another image can't be applied
// from here and the card says so instead of applying something else.
import { useCallback, useEffect, useRef, useState } from "react";
import type { SandboxAnswer, SandboxReply } from "../../types/panel";
import type { RecoveryField, RecoveryPreview, RecoveryResult } from "./ActivityPane";
import table from "./ActivityPane.module.css";
import styles from "./StoragePage.module.css";

export type RevisionState = "healthy" | "unhealthy" | "done" | "failed" | "cancelled" | "running" | "applied" | "unresolved" | "settled" | "rolled_back";

export interface Revision {
  id: string;
  chat_id: string;
  project: string;
  /** The project's name on its rows, which the change calls take. */
  row_project: string;
  /** Its number within the project, from 1. */
  generation: number;
  /** The one that runs now. */
  newest: boolean;
  /** Unix seconds it was applied. */
  at: number;
  summary: string;
  state: RevisionState;
  services: string[];
  /** Image reference -> digest. */
  images: Record<string, string>;
  /** `service.setting` -> value; a secret is "hidden #n", the same number for the same value. */
  fields: Record<string, string>;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface RevisionsCardApi {
  /** sandbox_revisions */
  revisions(cursor: string, limit: number): Promise<SandboxReply<{ items: Revision[]; next_cursor: string | null }>>;
  /** sandbox_change_propose: changes nothing. */
  propose(project: string, service: string, field: RecoveryField): Promise<SandboxAnswer<RecoveryPreview>>;
  /** sandbox_change_apply */
  apply(project: string, service: string, previewId: number): Promise<SandboxAnswer<RecoveryResult>>;
}

const PAGE = 20;

const STATE: Record<RevisionState, { text: string; tone: string }> = {
  healthy: { text: "Healthy", tone: styles.safe },
  done: { text: "Started", tone: styles.safe },
  unhealthy: { text: "Not healthy", tone: styles.risk },
  failed: { text: "Failed", tone: styles.risk },
  unresolved: { text: "Interrupted", tone: styles.risk },
  cancelled: { text: "Cancelled", tone: "" },
  running: { text: "Starting", tone: "" },
  applied: { text: "Applied", tone: "" },
  settled: { text: "Settled", tone: "" },
  rolled_back: { text: "Rolled back", tone: "" },
};

const sameProject = (a: Revision, b: Revision) => a.project === b.project && a.chat_id === b.chat_id;

/** Every field that differs between two revisions, by name. */
export function difference(before: Revision, after: Revision): { field: string; before?: string; after?: string }[] {
  const all = new Set([...Object.keys(before.fields), ...Object.keys(after.fields)]);
  return [...all]
    .sort()
    .filter((f) => before.fields[f] !== after.fields[f])
    .map((field) => ({ field, before: before.fields[field], after: after.fields[field] }));
}

/** `postgres:17` and `docker.io/library/postgres:17` are one image. */
const plainImage = (image: string) => image.replace(/^docker\.io\//, "").replace(/^library\//, "");

/** The services whose image differs between `to` and what runs now. */
export function imagesToReturn(to: Revision, now: Revision): { service: string; image: string }[] {
  return to.services
    .map((service) => ({ service, image: to.fields[`${service}.image`] ?? "" }))
    .filter((s) => s.image && now.services.includes(s.service) && s.image !== now.fields[`${s.service}.image`]);
}

interface Step {
  service: string;
  /** The image this revision ran. */
  image: string;
  preview?: RecoveryPreview["preview"];
  error?: string;
  done?: boolean;
}

export default function RevisionsCard({ api }: { api: RevisionsCardApi }) {
  const [rows, setRows] = useState<Revision[] | null>(null);
  const [next, setNext] = useState<string | null>(null);
  const [picked, setPicked] = useState<string[]>([]);
  const [back, setBack] = useState<{ to: Revision; others: boolean; steps: Step[] } | null>(null);
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState("");
  const live = useRef(true);

  const load = useCallback(
    async (cursor: string) => {
      const r = await api.revisions(cursor, PAGE);
      if (!live.current) return;
      if (!r.ok) {
        setMsg(r.error);
        setRows((old) => old ?? []);
        return;
      }
      setMsg("");
      setRows((old) => (cursor ? [...(old ?? []), ...r.items] : r.items));
      setNext(r.next_cursor);
    },
    [api],
  );

  useEffect(() => {
    live.current = true;
    void load("");
    return () => {
      live.current = false;
    };
  }, [load]);

  const toggle = (id: string) => setPicked((old) => (old.includes(id) ? old.filter((x) => x !== id) : [...old, id].slice(-2)));

  /** The preview only: nothing changes before Apply. */
  async function goBack(to: Revision) {
    const now = rows?.find((r) => r.newest && sameProject(r, to));
    if (!now) return;
    setBusy(true);
    setMsg("");
    const images = imagesToReturn(to, now);
    const others = difference(to, now).some((d) => !/\.image(_id)?$/.test(d.field));
    const steps: Step[] = [];
    for (const { service, image } of images) {
      const r = await api.propose(to.row_project, service, "image");
      steps.push(r.ok ? { service, image, preview: r.preview } : { service, image, error: r.error });
    }
    if (!live.current) return;
    setBusy(false);
    setBack({ to, others, steps });
  }

  async function apply(step: Step) {
    if (!back || !step.preview) return;
    setBusy(true);
    const r = await api.apply(back.to.row_project, step.service, step.preview.id);
    if (!live.current) return;
    setBusy(false);
    const after: Step = r.ok ? { ...step, done: true } : { ...step, preview: undefined, error: r.error };
    setBack({ ...back, steps: back.steps.map((s) => (s.service === step.service ? after : s)) });
    if (r.ok) void load("");
  }

  // Oldest of the two on the left, whatever order they were ticked in.
  const two = (rows ?? []).filter((r) => picked.includes(r.id)).sort((a, b) => a.at - b.at || a.generation - b.generation);
  const [before, after] = two;
  const changes = before && after && sameProject(before, after) ? difference(before, after) : null;

  return (
    <section aria-label="Revisions" className={styles.card}>
      <div className={styles.cardHead}>
        <h3>Revisions</h3>
        <span className={styles.right}>Tick two to compare them</span>
      </div>
      {msg && <p role="alert">{msg}</p>}
      {rows === null && <p>Loading…</p>}
      {rows?.length === 0 && !msg && <p className={styles.muted}>No Compose project was applied from this tab yet.</p>}
      {!!rows?.length && (
        <ul className={styles.list}>
          {rows.map((r) => (
            <li key={r.id}>
              <label>
                <input type="checkbox" aria-label={`Compare ${r.project} rev ${r.generation}`} checked={picked.includes(r.id)} onChange={() => toggle(r.id)} />
                {r.project} rev {r.generation}
              </label>
              <span className={`${styles.badge} ${STATE[r.state]?.tone ?? ""}`}>{STATE[r.state]?.text ?? r.state}</span>
              <span>{r.summary}</span>
              <span className={styles.muted} title={Object.entries(r.images).map(([ref, id]) => `${ref} ${id}`).join("\n")}>
                {new Date(r.at * 1000).toLocaleString()}
              </span>
              {r.newest ? (
                <span className={styles.badge}>Current</span>
              ) : (
                <button type="button" disabled={busy} aria-label={`Go back to ${r.project} rev ${r.generation}`} onClick={() => void goBack(r)}>
                  Go back to this
                </button>
              )}
            </li>
          ))}
        </ul>
      )}
      {next && (
        <button type="button" onClick={() => void load(next)}>
          Show older ones
        </button>
      )}

      {two.length === 2 && !changes && <p className={styles.warn}>These two belong to different projects. Tick two of the same one.</p>}
      {changes && (
        <table className={table.changes} aria-label="Difference">
          <thead>
            <tr>
              <th>Setting</th>
              <th>Rev {before.generation}</th>
              <th>Rev {after.generation}</th>
            </tr>
          </thead>
          <tbody>
            {changes.length === 0 && (
              <tr>
                <td colSpan={3}>No difference.</td>
              </tr>
            )}
            {changes.map((c) => (
              <tr key={c.field}>
                <td>{c.field}</td>
                <td>{c.before ?? "—"}</td>
                <td>{c.after ?? "—"}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}

      {back && (
        <div role="group" aria-label="Go back preview" className={styles.result}>
          <p>
            Back to {back.to.project} rev {back.to.generation}. Nothing changes until you apply; volumes keep their data.
          </p>
          {back.steps.length === 0 && <p className={styles.muted}>No image differs from what runs now, so there is nothing to put back from here.</p>}
          {back.steps.map((s) => {
            const fits = !!s.preview && plainImage(s.preview.to.image) === plainImage(s.image);
            return (
              <div key={s.service} className={styles.cardHead}>
                <b>{s.service}</b>
                {s.preview && (
                  <span>
                    {s.preview.from.image} → {s.preview.to.image}
                  </span>
                )}
                {s.error && <span role="alert">{s.error}</span>}
                {s.preview && !fits && <span className={styles.warn}>Ducky can only return to the last healthy run, and that one isn't this revision ({s.image}).</span>}
                {s.done && <span className={`${styles.badge} ${styles.safe}`}>Applied</span>}
                {fits && !s.done && (
                  <button type="button" disabled={busy} onClick={() => void apply(s)}>
                    Apply to {s.service}
                  </button>
                )}
              </div>
            );
          })}
          {back.others && <p className={styles.muted}>Other settings changed too. Only images go back here; change the rest in the Compose file.</p>}
          <button type="button" onClick={() => setBack(null)}>
            Close
          </button>
        </div>
      )}
    </section>
  );
}

// Images page of the Sandbox tab: every sandbox image with its size, age, the
// chat that built it (or 'shared') and what uses it. Delete asks first and goes
// through the shell's `image_remove` command (sandbox_image_remove); a refusal
// shows its reason. While the VM is stopped the rows are the last known list.
import { useState } from "react";
import type { SandboxPageProps, SandboxRow } from "./pageContract";
import { ConfirmBox, errorText, formatSize } from "./EngineBar";
import styles from "./ImagesPage.module.css";

export interface SandboxImageRow extends SandboxRow {
  name: string;
  /** null: not measured (shown as "—", never "0 MB"). */
  size_mb: number | null;
  /** Unix seconds the image was built or pulled; 0 = unknown. */
  created: number;
  /** The chat that built it; none = shared. */
  conv_id?: string;
  chat_title?: string;
  /** Containers using it; an image in use stays. */
  in_use_by?: string[];
  /** From the saved list, not a live engine. */
  stale?: boolean;
  /** Unix seconds a live engine last confirmed the row. */
  updated?: number;
}

/** Shell command ids this page runs; the shell maps them to the backend methods. */
export const IMAGE_REMOVE_COMMAND = "image_remove"; // sandbox_image_remove
export const VM_START_COMMAND = "vm_start";

const sizeText = (mb: number | null) => (mb ? formatSize(mb) : "—");

export function formatAge(created: number, nowMs: number = Date.now()): string {
  if (!(created > 0)) return "—";
  const s = Math.max(0, Math.floor(nowMs / 1000 - created));
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 86400) return `${Math.floor(s / 3600)} h`;
  return `${Math.floor(s / 86400)} d`;
}

function chatLabel(r: SandboxImageRow): string {
  return r.chat_title || r.conv_id || "shared";
}

export function ImagesPage(p: SandboxPageProps) {
  const images = p.rows as readonly SandboxImageRow[];
  const [asking, setAsking] = useState<SandboxImageRow | null>(null);
  const [restore, setRestore] = useState<null | (() => void)>(null);
  const [refusals, setRefusals] = useState<Record<string, string>>({});

  const canDelete = p.commands.some((c) => c.id === IMAGE_REMOVE_COMMAND);
  const canStart = p.commands.some((c) => c.id === VM_START_COMMAND);
  const cached = p.load === "offline" || images.some((r) => r.stale);
  const lastSeen = Math.max(0, ...images.map((r) => r.updated ?? 0));
  const totalMb = images.reduce((n, r) => n + (r.size_mb || 0), 0);

  const ask = (r: SandboxImageRow) => {
    setRestore(() => p.captureFocus());
    setAsking(r);
  };
  const close = () => {
    setAsking(null);
    restore?.();
    setRestore(null);
  };
  const remove = async (r: SandboxImageRow) => {
    close();
    setRefusals((m) => {
      const next = { ...m };
      delete next[r.id];
      return next;
    });
    try {
      await p.runCommand(IMAGE_REMOVE_COMMAND, [r.id]);
    } catch (e) {
      setRefusals((m) => ({ ...m, [r.id]: errorText(e) }));
    }
  };

  return (
    <div className={styles.page} data-narrow={String(p.narrow)}>
      <h3 className={styles.heading}>
        Images · {images.length}
        {totalMb > 0 ? ` · ${formatSize(totalMb)}` : ""}
      </h3>

      {p.load === "loading" && images.length > 0 && (
        <p className={styles.note} role="status">
          Showing the last known images while the list refreshes.
        </p>
      )}
      {cached && p.load !== "loading" && (
        <p className={styles.note} role="status">
          Last known images{lastSeen ? ` (as of ${new Date(lastSeen * 1000).toLocaleString()})` : ""}. The sandbox VM
          isn't answering.
          {canStart && (
            <>
              {" "}
              <button type="button" onClick={() => void p.runCommand(VM_START_COMMAND, []).catch(() => undefined)}>
                Start
              </button>{" "}
              to refresh.
            </>
          )}
        </p>
      )}
      {p.load === "error" && p.error && (
        <p className={styles.error} role="alert">
          {p.error}
        </p>
      )}
      {p.load === "loading" && images.length === 0 && <p className={styles.note}>Loading images…</p>}
      {p.load !== "loading" && images.length === 0 && <p className={styles.note}>No sandbox images yet.</p>}

      {images.length > 0 && (
        <table className={styles.table}>
          <thead>
            <tr>
              <th scope="col">Name</th>
              <th scope="col">Size</th>
              <th scope="col">Age</th>
              <th scope="col">Chat</th>
              <th scope="col">In use</th>
              {canDelete && <th scope="col">
                <span className={styles.hidden}>Actions</span>
              </th>}
            </tr>
          </thead>
          <tbody>
            {images.map((r) => {
              const users = r.in_use_by ?? [];
              const pending = p.rowState.pending.get(r.id);
              const refusal = refusals[r.id];
              return (
                <tr key={r.id} data-row={r.id} data-stale={r.stale ? "true" : undefined}>
                  <td data-label="Name">{r.name}</td>
                  <td data-label="Size">{sizeText(r.size_mb)}</td>
                  <td data-label="Age">{formatAge(r.created)}</td>
                  <td data-label="Chat">{chatLabel(r)}</td>
                  <td data-label="In use">{users.length ? `yes · ${users.join(", ")}` : "no"}</td>
                  {canDelete && (
                    <td data-label="">
                      {pending ? (
                        <span>{pending === IMAGE_REMOVE_COMMAND ? "deleting…" : `${pending}…`}</span>
                      ) : (
                        <button
                          type="button"
                          disabled={users.length > 0}
                          aria-label={`Delete ${r.name}`}
                          onClick={() => ask(r)}
                        >
                          Delete
                        </button>
                      )}
                      {users.length > 0 && (
                        <span className={styles.reason}>Stays while {users.join(", ")} uses it</span>
                      )}
                      {refusal && (
                        <span className={styles.error} role="alert">
                          Couldn't delete {r.name}: {refusal}
                        </span>
                      )}
                    </td>
                  )}
                </tr>
              );
            })}
          </tbody>
        </table>
      )}

      {asking && (
        <ConfirmBox
          title={`Delete image ${asking.name}?`}
          confirmLabel="Delete"
          onCancel={close}
          onConfirm={() => void remove(asking)}
        >
          {asking.size_mb ? `This frees ${formatSize(asking.size_mb)}. ` : ""}A sandbox that needs it builds or pulls it again.
        </ConfirmBox>
      )}
    </div>
  );
}

export default ImagesPage;

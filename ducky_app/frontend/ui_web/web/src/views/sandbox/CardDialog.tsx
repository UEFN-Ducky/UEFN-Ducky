// Dialogs over the Sandbox tab: a card in one, and one that asks for a single line of text.
import { Suspense, useEffect, useRef, useState, type FormEvent, type ReactNode } from "react";
import styles from "./CheckDialog.module.css";
import { PageBoundary } from "./detailCards";
import { captureFocusReturn, modalKeys } from "./pageContract";

/** A card in a dialog over the tab: Escape, the shade and Close end it, and focus goes back. */
export function CardDialog({ title, onClose, children }: { title: string; onClose: () => void; children: ReactNode }) {
  const box = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const back = captureFocusReturn();
    box.current?.focus();
    return back;
  }, []);
  return (
    <div className={styles.shade} onMouseDown={(e) => void (e.target === e.currentTarget && onClose())}>
      <div ref={box} role="dialog" aria-modal="true" aria-label={title} tabIndex={-1} className={styles.dialog}
        onKeyDown={(e) => modalKeys(e, onClose)}>
        <h2 className={styles.title}>{title}</h2>
        <PageBoundary name={title}>
          <Suspense fallback={<p role="status">Loading…</p>}>{children}</Suspense>
        </PageBoundary>
        <div className={styles.foot}>
          <button type="button" onClick={onClose}>Close</button>
        </div>
      </div>
    </div>
  );
}

export interface AskTextProps {
  title: string;
  label: string;
  /** What the answer is for, in one sentence. */
  note?: string;
  initial?: string;
  confirmLabel: string;
  /** Runs with the typed text; a refusal's sentence stays in the dialog, null closes it. */
  onConfirm(text: string): Promise<string | null>;
  onClose(): void;
}

/** Asks for one line, runs what it is for, and stays open with the reason when that is refused. */
export function AskText({ title, label, note, initial = "", confirmLabel, onConfirm, onClose }: AskTextProps) {
  const [text, setText] = useState(initial);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError("");
    const why = await onConfirm(text.trim()).catch((err: Error) => err.message || "It didn't work.");
    if (why === null) return onClose();
    setBusy(false);
    setError(why);
  };
  return (
    <CardDialog title={title} onClose={onClose}>
      <form onSubmit={(e) => void submit(e)} style={{ display: "flex", flexWrap: "wrap", alignItems: "center", gap: 8 }}>
        <label style={{ display: "flex", flex: "1 1 200px", flexDirection: "column", gap: 4 }}>
          {label}
          <input type="text" value={text} onChange={(e) => setText(e.target.value)} spellCheck={false} autoComplete="off" />
        </label>
        <button type="submit" disabled={busy || !text.trim()}>{confirmLabel}</button>
      </form>
      {note ? <p className={styles.note}>{note}</p> : null}
      {error ? <p role="alert" className={styles.message}>{error}</p> : null}
    </CardDialog>
  );
}

// One text file of a container, edited in place. A save sends back the print the file was opened
// with (`seen`); a file that changed in the container meanwhile is never overwritten: Reload
// fetches it and keeps the typed text to copy. Leaving with unsaved text asks first.
import { useCallback, useEffect, useRef, useState, type KeyboardEvent } from "react";
import type { editor } from "monaco-editor";
import { UnsavedChangesModal } from "../../components/UnsavedChangesModal";
import { useAppearanceOptional } from "../../theme/AppearanceContext";
import { copyTextOrThrow } from "../../utils/copyText";
import { CodeEditor, prefersPlainEditor } from "../../verse-editor/components/CodeEditor";
import { MONACO_EMBEDDED_OVERFLOW_OPTIONS } from "../../verse-editor/monaco/embeddedEditorOverflow";
import { ensureMonacoFontReady } from "../../verse-editor/monaco/resolveMonacoFontFamily";
import { setupMonaco } from "../../verse-editor/monaco/setupMonaco";
import { applyVerseMonacoTheme } from "../../verse-editor/monaco/verseTheme";
import { monacoLanguageForPath } from "../../verse-editor/utils/isVerseFile";
import own from "./FileEditor.module.css";
import styles from "./InspectPane.module.css";

export type OpenedFile =
  /** `read_only` is the reason it can't be saved, null when it can. */
  | { kind: "text"; path: string; text: string; size: number; seen: string; read_only: string | null }
  | { kind: "binary" | "large"; path: string; size: number; read_only: string };

/** `code` "conflict": the file changed in the container since it was opened; nothing was written. */
export type SavedFile = { ok: true; seen: string } | { ok: false; code: string; error: string };

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface FileEditorApi {
  /** sandbox_file_open; rejects with the backend's sentence. */
  open(rowId: string, path: string, signal: AbortSignal): Promise<OpenedFile>;
  /** sandbox_file_write; `seen` comes from the open or the save before. */
  save(rowId: string, path: string, text: string, seen: string): Promise<SavedFile>;
}

export interface FileEditorProps {
  api: FileEditorApi;
  rowId: string;
  path: string;
  /** The person left the editor; unsaved text was saved or given up. */
  onClose: () => void;
  /** Another file was picked, but the person stays with this one's unsaved text. */
  onStay?: (rowId: string, path: string) => void;
  /** Force the plain text box (phones use it anyway). */
  plain?: boolean;
}

type Shown = { rowId: string; path: string };

const errText = (e: unknown) => (e instanceof Error ? e.message : String(e));
const nameOf = (path: string) => path.split("/").filter(Boolean).pop() ?? path;

/** A text box gives every line end back as `\n`: the file's own CRLF ends are put back. */
export function withLineEnds(text: string, original: string): string {
  return original.includes("\r\n") ? text.replace(/\r?\n/g, "\r\n") : text;
}

interface EditorBoxProps {
  /** A new one starts a new model: the file, and each time it is loaded. */
  model: string;
  path: string;
  value: string;
  readOnly: boolean;
  label: string;
  onChange: (text: string) => void;
}

/** Ducky's Monaco with the file's own language; the plain box when it can't start. */
function MonacoBox({ model, path, value, readOnly, label, onChange }: EditorBoxProps) {
  const host = useRef<HTMLDivElement>(null);
  const box = useRef<editor.IStandaloneCodeEditor | null>(null);
  const appearance = useAppearanceOptional();
  const latest = useRef({ value, onChange, appearance, readOnly });
  latest.current = { value, onChange, appearance, readOnly };
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    let gone = false;
    const undo: (() => void)[] = [];
    void (async () => {
      try {
        const monaco = await setupMonaco();
        const look = latest.current.appearance;
        if (look) applyVerseMonacoTheme(monaco, look.cssVars, look.foundation);
        const fontFamily = look ? await ensureMonacoFontReady(look.cssVars, 13) : undefined;
        if (gone || !host.current) return;
        // A path no project file has, so the project's own editors never meet this model.
        const uri = monaco.Uri.from({ scheme: "ducky-container", path: `/${encodeURIComponent(model)}${path}` });
        monaco.editor.getModel(uri)?.dispose();
        const text = monaco.editor.createModel(latest.current.value, monacoLanguageForPath(path), uri);
        undo.push(() => text.dispose());
        const ed = monaco.editor.create(host.current, {
          model: text,
          theme: "verse-dark",
          readOnly: latest.current.readOnly,
          ariaLabel: label,
          automaticLayout: true,
          fontSize: 13,
          ...(fontFamily ? { fontFamily } : {}),
          fontLigatures: false,
          detectIndentation: true,
          minimap: { enabled: false },
          wordWrap: "off",
          scrollBeyondLastLine: false,
          ...MONACO_EMBEDDED_OVERFLOW_OPTIONS,
        });
        undo.push(() => ed.dispose());
        box.current = ed;
        const sub = ed.onDidChangeModelContent(() => latest.current.onChange(ed.getValue()));
        undo.push(() => sub.dispose());
      } catch {
        if (!gone) setFailed(true);
      }
    })();
    return () => {
      gone = true;
      box.current = null;
      for (const step of undo.reverse()) step();
    };
  }, [model, path, label]);

  // Revert: the text set from outside, as an edit, so Ctrl+Z still brings the typed one back.
  useEffect(() => {
    const text = box.current?.getModel();
    if (!text || text.getValue() === value) return;
    text.pushEditOperations([], [{ range: text.getFullModelRange(), text: value }], () => null);
  }, [value]);
  useEffect(() => box.current?.updateOptions({ readOnly }), [readOnly]);

  if (failed) return <CodeEditor plain className={own.editor} path={path} label={label} value={value} readOnly={readOnly} onChange={(t) => onChange(withLineEnds(t, value))} />;
  return <div ref={host} className={own.editor} />;
}

export default function FileEditor({ api, rowId, path, onClose, onStay, plain }: FileEditorProps) {
  const [shown, setShown] = useState<Shown>({ rowId, path });
  const [file, setFile] = useState<OpenedFile | null>(null);
  const [text, setText] = useState("");
  const [loads, setLoads] = useState(0);
  const [error, setError] = useState("");
  const [conflict, setConflict] = useState(false);
  const [saving, setSaving] = useState(false);
  /** Typed text a reload replaced: kept to copy until the person lets it go. */
  const [kept, setKept] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  /** Where the person wants to go while text is unsaved. */
  const [leaving, setLeaving] = useState<"close" | "switch" | null>(null);
  const [usePlain] = useState(() => plain || prefersPlainEditor());
  const request = useRef<AbortController | null>(null);
  // A new `api` object from the parent must not load the file again over typed text.
  const calls = useRef(api);
  calls.current = api;

  const load = useCallback(
    (at: Shown) => {
      request.current?.abort();
      const mine = new AbortController();
      request.current = mine;
      setFile(null);
      setError("");
      setConflict(false);
      calls.current.open(at.rowId, at.path, mine.signal).then(
        (opened) => {
          if (mine.signal.aborted) return;
          setFile(opened);
          setText(opened.kind === "text" ? opened.text : "");
          setLoads((n) => n + 1);
        },
        (e) => {
          if (!mine.signal.aborted) setError(errText(e));
        },
      );
    },
    [],
  );

  useEffect(() => {
    load(shown);
    return () => request.current?.abort();
  }, [load, shown]);

  const name = nameOf(shown.path);
  const opened = file?.kind === "text" ? file : null;
  const dirty = opened !== null && text !== opened.text;
  const canSave = dirty && !opened.read_only && !saving;

  const go = (where: "close" | "switch") => {
    setLeaving(null);
    if (where === "close") return onClose();
    setKept(null);
    setShown({ rowId, path });
  };

  // Another file was picked in the list.
  const elsewhere = rowId !== shown.rowId || path !== shown.path;
  useEffect(() => {
    if (!elsewhere) return setLeaving((where) => (where === "switch" ? null : where));
    if (dirty || saving) setLeaving("switch");
    else go("switch");
    // Only a new pick asks: not each typed letter.
  }, [rowId, path]);

  const save = async (): Promise<boolean> => {
    if (!opened || !canSave) return !dirty;
    const [sent, to] = [text, request.current];
    setSaving(true);
    setError("");
    try {
      const done = await calls.current.save(shown.rowId, shown.path, sent, opened.seen);
      if (to !== request.current || to?.signal.aborted) return false;
      if (!done.ok) {
        if (done.code === "conflict") setConflict(true);
        else setError(done.error);
        return false;
      }
      setConflict(false);
      setFile({ ...opened, text: sent, seen: done.seen });
      return true;
    } catch (e) {
      if (!to?.signal.aborted) setError(errText(e));
      return false;
    } finally {
      setSaving(false);
    }
  };

  const reload = () => {
    if (dirty) {
      setKept(text);
      setCopied(false);
    }
    load(shown);
  };

  const copyKept = async () => {
    try {
      await copyTextOrThrow(kept ?? "");
      setCopied(true);
    } catch {
      setError("The text could not be copied; select it below and copy it yourself.");
    }
  };

  const onKeyDown = (e: KeyboardEvent) => {
    if (e.key.toLowerCase() !== "s" || !(e.ctrlKey || e.metaKey) || e.shiftKey || e.altKey) return;
    e.preventDefault();
    void save();
  };

  const box = opened && { path: shown.path, label: `Text of ${name}`, value: text, readOnly: !!opened.read_only || saving };
  return (
    <section className={styles.viewer} aria-label={`Edit ${name}`} onKeyDown={onKeyDown}>
      <div className={styles.toolbar}>
        <span className={styles.mono}>{shown.path}</span>
        {dirty && (
          <span className={styles.note} data-testid="unsaved">
            ● Unsaved
          </span>
        )}
        <button type="button" className={styles.button} onClick={() => void save()} disabled={!canSave}>
          {saving ? "Saving…" : "Save"}
        </button>
        <button type="button" className={styles.button} onClick={() => opened && setText(opened.text)} disabled={!dirty || saving}>
          Revert
        </button>
        <button type="button" className={styles.button} onClick={() => (dirty ? setLeaving("close") : onClose())} disabled={saving}>
          Close
        </button>
      </div>

      {conflict && (
        <div className={styles.confirm} role="alert">
          <span className={styles.note}>{name} changed in the container since you opened it. Reload?</span>
          <button type="button" className={styles.button} onClick={reload}>
            Reload
          </button>
          <button type="button" className={styles.button} onClick={() => setConflict(false)}>
            Keep editing
          </button>
        </div>
      )}
      {error && (
        <p className={styles.error} role="alert">
          {error}{" "}
          {!file && (
            <button type="button" className={styles.button} onClick={() => load(shown)}>
              Retry
            </button>
          )}
        </p>
      )}
      {kept !== null && (
        <div className={styles.block}>
          <div className={styles.confirm}>
            <span className={styles.note}>Your text from before the reload</span>
            <button type="button" className={styles.button} onClick={() => void copyKept()}>
              {copied ? "Copied" : "Copy"}
            </button>
            <button type="button" className={styles.button} onClick={() => setKept(null)}>
              Discard
            </button>
          </div>
          <pre className={styles.pre} data-testid="kept-text">
            {kept}
          </pre>
        </div>
      )}

      {!file && !error && <p className={styles.muted}>Opening…</p>}
      {file?.read_only && (
        <p className={styles.note} data-testid="read-only">
          Read only: {file.read_only}
        </p>
      )}
      {opened &&
        box &&
        (usePlain ? (
          <CodeEditor plain className={own.editor} {...box} onChange={(t) => setText(withLineEnds(t, opened.text))} />
        ) : (
          <MonacoBox {...box} model={`${shown.rowId}#${loads}`} onChange={setText} />
        ))}

      {leaving && (
        <UnsavedChangesModal
          fileName={name}
          saving={saving}
          onSave={() => {
            const where = leaving;
            void save().then((ok) => (ok ? go(where) : setLeaving(null)));
          }}
          onDiscard={() => go(leaving)}
          onCancel={() => {
            if (leaving === "switch") onStay?.(shown.rowId, shown.path);
            setLeaving(null);
          }}
        />
      )}
    </section>
  );
}

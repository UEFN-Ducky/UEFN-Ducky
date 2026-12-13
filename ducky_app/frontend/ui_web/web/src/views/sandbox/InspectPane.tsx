// Inspect a container's files and processes without a shell (S8.43). Works on images with no
// terminal program: the backend reads them from outside. Nothing loads until asked: one
// directory or one file at a time, no polling, no file content collected on its own, and late
// replies for a row or version no longer selected are dropped. Copy out writes only a new file in
// this sandbox's own work folder (S7.25), after a preview; it never writes anywhere else.
import { useCallback, useEffect, useRef, useState, type KeyboardEvent } from "react";
import type { SandboxRow } from "../../types/panel";
import styles from "./InspectPane.module.css";

// ── API (served by sandbox_inspect / sandbox_files / sandbox_copy_out) ──

export interface InspectMount {
  host: string;
  guest: string;
  read_only: boolean;
  /** The walls refuse reads through this mount. */
  denied?: boolean;
}

export interface InspectSummary {
  image: string;
  /** Content digest, e.g. "sha256:…" ('' when unknown). */
  digest: string;
  health: "healthy" | "unhealthy" | "starting" | "none";
  /** False for a shell-free image; files and processes still work. */
  has_shell: boolean;
  mounts: InspectMount[];
}

export interface InspectProcess {
  pid: number;
  name: string;
  memory_mb?: number;
  cpu_percent?: number;
}

export interface InspectPage<T> {
  items: T[];
  next_cursor: string | null;
}

export interface InspectEntry {
  name: string;
  kind: "dir" | "file" | "link";
  size?: number;
}

export type InspectDir =
  | { kind: "dir"; path: string; entries: InspectEntry[]; truncated?: boolean }
  | { kind: "denied"; path: string; reason: string };

export type InspectFile =
  | { kind: "text"; path: string; text: string; size: number; truncated: boolean }
  | { kind: "binary"; path: string; size: number }
  | { kind: "denied"; path: string; reason: string };

/** Where a copy lands (a new file in the sandbox's work folder), or why it was refused. */
export type CopyResult =
  | { work_path: string; size_bytes: number }
  | { refused: "exists" | "too_large" | "denied" };

const REFUSED_TEXT: Record<"exists" | "too_large" | "denied", string> = {
  exists: "A file with that name is already in the work folder.",
  too_large: "The file is too large to copy.",
  denied: "The walls block copying this file.",
};

export interface InspectApi {
  summary(rowId: string, signal: AbortSignal): Promise<InspectSummary>;
  processes(rowId: string, cursor: string, signal: AbortSignal): Promise<InspectPage<InspectProcess>>;
  listDir(rowId: string, path: string, signal: AbortSignal): Promise<InspectDir>;
  readFile(rowId: string, path: string, signal: AbortSignal): Promise<InspectFile>;
  /** Dry run: the new file it would make in this sandbox's work folder, or a refusal. */
  copyPreview(rowId: string, path: string, signal: AbortSignal): Promise<CopyResult>;
  /** Copies into the work folder without overwriting; the backend picks the destination. */
  copyOut(rowId: string, path: string, signal: AbortSignal): Promise<CopyResult>;
}

export interface InspectPaneProps {
  row: SandboxRow;
  api: InspectApi;
  /** Hidden panes load nothing. */
  hidden?: boolean;
}

type Tab = "summary" | "processes" | "files";
type Load<T> = { state: "idle" | "loading" } | { state: "ready"; value: T } | { state: "error"; error: string };

const errText = (e: unknown) => (e instanceof Error ? e.message : String(e));
const isAbort = (e: unknown) => e instanceof DOMException && e.name === "AbortError";

/** "/a/b" -> [{label:"/",path:"/"},{label:"a",path:"/a"},{label:"b",path:"/a/b"}]. */
export function breadcrumbs(path: string): { label: string; path: string }[] {
  const parts = path.split("/").filter(Boolean);
  return [{ label: "/", path: "/" }, ...parts.map((p, i) => ({ label: p, path: "/" + parts.slice(0, i + 1).join("/") }))];
}

export function joinPath(dir: string, name: string): string {
  return dir === "/" ? `/${name}` : `${dir}/${name}`;
}

export function parentPath(path: string): string {
  const parts = path.split("/").filter(Boolean);
  return parts.length <= 1 ? "/" : "/" + parts.slice(0, -1).join("/");
}

export function sizeText(bytes: number | undefined): string {
  if (bytes === undefined) return "";
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

/**
 * One request slot: a new request aborts the previous one, and a reply only lands if its slot
 * is still the newest for the same row version. Changing rows aborts everything.
 */
function useSlot(version: string) {
  const ctl = useRef<AbortController | null>(null);
  const seq = useRef(0);
  useEffect(
    () => () => {
      ctl.current?.abort();
      seq.current++;
    },
    [version],
  );
  return useCallback(
    async <T,>(run: (signal: AbortSignal) => Promise<T>, land: (r: { ok: true; value: T } | { ok: false; error: string }) => void) => {
      ctl.current?.abort();
      const mine = new AbortController();
      ctl.current = mine;
      const n = ++seq.current;
      try {
        const value = await run(mine.signal);
        if (n === seq.current && !mine.signal.aborted) land({ ok: true, value });
      } catch (e) {
        if (n === seq.current && !mine.signal.aborted && !isAbort(e)) land({ ok: false, error: errText(e) });
      }
    },
    [],
  );
}

function Retry({ error, onRetry }: { error: string; onRetry: () => void }) {
  return (
    <p className={styles.error} role="alert">
      {error}{" "}
      <button type="button" className={styles.button} onClick={onRetry}>
        Retry
      </button>
    </p>
  );
}

function SummaryTab({ row, api, version }: { row: SandboxRow; api: InspectApi; version: string }) {
  const [s, setS] = useState<Load<InspectSummary>>({ state: "idle" });
  const slot = useSlot(version);
  const load = useCallback(() => {
    setS({ state: "loading" });
    void slot(
      (sig) => api.summary(row.id, sig),
      (r) => setS(r.ok ? { state: "ready", value: r.value } : { state: "error", error: r.error }),
    );
  }, [api, row.id, slot]);
  useEffect(load, [load, version]);
  if (s.state === "error") return <Retry error={s.error} onRetry={load} />;
  if (s.state !== "ready") return <p className={styles.muted}>Reading…</p>;
  const v = s.value;
  return (
    <div className={styles.block}>
      <dl className={styles.grid}>
        <dt>Image</dt>
        <dd>{v.image}</dd>
        {v.digest && (
          <>
            <dt>Digest</dt>
            <dd className={styles.mono}>{v.digest}</dd>
          </>
        )}
        <dt>Health</dt>
        <dd data-testid="inspect-health">{v.health === "none" ? "no health check" : v.health}</dd>
      </dl>
      {!v.has_shell && (
        <p className={styles.note} data-testid="no-shell">
          This image has no shell. Files and processes are read from outside it.
        </p>
      )}
      <h5 className={styles.heading}>Mounts</h5>
      {v.mounts.length ? (
        <ul className={styles.list} aria-label="Mounts">
          {v.mounts.map((m) => (
            <li key={m.guest}>
              <span className={styles.mono}>{m.guest}</span> ← {m.host}
              {m.read_only ? " · read-only" : ""}
              {m.denied ? <span className={styles.denied}> · blocked by the walls</span> : null}
            </li>
          ))}
        </ul>
      ) : (
        <p className={styles.muted}>No mounts.</p>
      )}
    </div>
  );
}

function ProcessesTab({ row, api, version }: { row: SandboxRow; api: InspectApi; version: string }) {
  const [items, setItems] = useState<InspectProcess[]>([]);
  const [cursor, setCursor] = useState<string | null>("");
  const [st, setSt] = useState<{ loading: boolean; error: string }>({ loading: false, error: "" });
  const slot = useSlot(version);
  const fetchPage = useCallback(
    (from: string, reset: boolean) => {
      setSt({ loading: true, error: "" });
      void slot(
        (sig) => api.processes(row.id, from, sig),
        (r) => {
          if (!r.ok) return setSt({ loading: false, error: r.error });
          setItems((prev) => (reset ? r.value.items : [...prev, ...r.value.items]));
          setCursor(r.value.next_cursor);
          setSt({ loading: false, error: "" });
        },
      );
    },
    [api, row.id, slot],
  );
  useEffect(() => {
    setItems([]);
    setCursor("");
    fetchPage("", true);
  }, [fetchPage, version]);
  return (
    <div className={styles.block}>
      <div className={styles.toolbar}>
        <button type="button" className={styles.button} onClick={() => fetchPage("", true)} disabled={st.loading}>
          Refresh
        </button>
      </div>
      {items.length ? (
        <table className={styles.table} aria-label="Processes">
          <thead>
            <tr>
              <th>PID</th>
              <th>Name</th>
              <th>Memory</th>
              <th>CPU</th>
            </tr>
          </thead>
          <tbody>
            {items.map((p) => (
              <tr key={p.pid}>
                <td>{p.pid}</td>
                <td className={styles.mono}>{p.name}</td>
                <td>{p.memory_mb !== undefined ? `${Math.round(p.memory_mb)} MB` : "–"}</td>
                <td>{p.cpu_percent !== undefined ? `${Math.round(p.cpu_percent)}%` : "–"}</td>
              </tr>
            ))}
          </tbody>
        </table>
      ) : !st.loading && !st.error ? (
        <p className={styles.muted}>No processes running.</p>
      ) : null}
      {st.loading && <p className={styles.muted}>Reading…</p>}
      {st.error && <Retry error={st.error} onRetry={() => fetchPage(items.length && cursor ? cursor : "", !items.length)} />}
      {cursor && !st.loading && !st.error ? (
        <button type="button" className={styles.button} onClick={() => fetchPage(cursor, false)}>
          Load more
        </button>
      ) : null}
    </div>
  );
}

type CopyState =
  | { step: "idle" }
  | { step: "busy" }
  | { step: "preview"; work_path: string; size_bytes: number }
  | { step: "done"; work_path: string }
  | { step: "refused"; reason: "exists" | "too_large" | "denied" }
  | { step: "error"; error: string };

const baseName = (p: string) => p.split(/[\\/]/).filter(Boolean).pop() ?? p;

function FilesTab({ row, api, version }: { row: SandboxRow; api: InspectApi; version: string }) {
  const [dir, setDir] = useState("/");
  const [listing, setListing] = useState<Load<InspectDir>>({ state: "idle" });
  const [active, setActive] = useState(0);
  const [file, setFile] = useState<Load<InspectFile>>({ state: "idle" });
  const [copy, setCopy] = useState<CopyState>({ step: "idle" });
  const dirSlot = useSlot(version);
  const fileSlot = useSlot(version);
  const copySlot = useSlot(version);
  const listRef = useRef<HTMLUListElement>(null);

  const openDir = useCallback(
    (path: string) => {
      setDir(path);
      setActive(0);
      setFile({ state: "idle" });
      setCopy({ step: "idle" });
      setListing({ state: "loading" });
      void dirSlot(
        (sig) => api.listDir(row.id, path, sig),
        (r) => setListing(r.ok ? { state: "ready", value: r.value } : { state: "error", error: r.error }),
      );
    },
    [api, row.id, dirSlot],
  );

  const openFile = useCallback(
    (path: string) => {
      setCopy({ step: "idle" });
      setFile({ state: "loading" });
      void fileSlot(
        (sig) => api.readFile(row.id, path, sig),
        (r) => setFile(r.ok ? { state: "ready", value: r.value } : { state: "error", error: r.error }),
      );
    },
    [api, row.id, fileSlot],
  );

  useEffect(() => {
    openDir("/");
  }, [openDir, version]);

  const entries = listing.state === "ready" && listing.value.kind === "dir" ? listing.value.entries : [];

  const choose = (e: InspectEntry) => {
    const path = joinPath(dir, e.name);
    if (e.kind === "dir") openDir(path);
    else openFile(path);
  };

  const onKey = (ev: KeyboardEvent<HTMLUListElement>) => {
    if (!entries.length && ev.key !== "Backspace") return;
    if (ev.key === "ArrowDown") setActive((i) => Math.min(entries.length - 1, i + 1));
    else if (ev.key === "ArrowUp") setActive((i) => Math.max(0, i - 1));
    else if (ev.key === "Home") setActive(0);
    else if (ev.key === "End") setActive(entries.length - 1);
    else if (ev.key === "Enter" && entries[active]) choose(entries[active]);
    else if (ev.key === "Backspace" && dir !== "/") openDir(parentPath(dir));
    else return;
    ev.preventDefault();
  };

  const filePath = file.state === "ready" ? file.value.path : "";
  const startCopy = () => {
    if (!filePath) return;
    setCopy({ step: "busy" });
    void copySlot(
      (sig) => api.copyPreview(row.id, filePath, sig),
      (r) =>
        setCopy(
          !r.ok
            ? { step: "error", error: r.error }
            : "refused" in r.value
              ? { step: "refused", reason: r.value.refused }
              : { step: "preview", ...r.value },
        ),
    );
  };
  const confirmCopy = () => {
    setCopy({ step: "busy" });
    void copySlot(
      (sig) => api.copyOut(row.id, filePath, sig),
      (r) =>
        setCopy(
          !r.ok
            ? { step: "error", error: r.error }
            : "refused" in r.value
              ? { step: "refused", reason: r.value.refused }
              : { step: "done", work_path: r.value.work_path },
        ),
    );
  };

  return (
    <div className={styles.block}>
      <nav aria-label="Path" className={styles.crumbs}>
        {breadcrumbs(dir).map((c, i, all) => (
          <span key={c.path}>
            {i > 1 ? <span className={styles.sep}>/</span> : null}
            <button
              type="button"
              className={styles.crumb}
              aria-current={i === all.length - 1 ? "location" : undefined}
              onClick={() => openDir(c.path)}
            >
              {c.label}
            </button>
          </span>
        ))}
      </nav>
      {listing.state === "loading" && <p className={styles.muted}>Reading…</p>}
      {listing.state === "error" && <Retry error={listing.error} onRetry={() => openDir(dir)} />}
      {listing.state === "ready" && listing.value.kind === "denied" && (
        <p className={styles.denied} data-testid="dir-denied">
          The walls block this folder: {listing.value.reason}
        </p>
      )}
      {listing.state === "ready" && listing.value.kind === "dir" && (
        <>
          {entries.length ? (
            <ul
              ref={listRef}
              className={styles.files}
              role="listbox"
              aria-label="Files"
              tabIndex={0}
              aria-activedescendant={entries[active] ? `inspect-entry-${active}` : undefined}
              onKeyDown={onKey}
            >
              {entries.map((e, i) => (
                <li
                  key={e.name}
                  id={`inspect-entry-${i}`}
                  role="option"
                  aria-selected={i === active}
                  className={i === active ? styles.activeEntry : styles.entry}
                  onClick={() => {
                    setActive(i);
                    choose(e);
                  }}
                >
                  <span className={styles.kind}>{e.kind === "dir" ? "▸" : e.kind === "link" ? "↪" : "·"}</span>
                  <span className={styles.mono}>{e.name}</span>
                  {e.kind !== "dir" && <span className={styles.size}>{sizeText(e.size)}</span>}
                </li>
              ))}
            </ul>
          ) : (
            <p className={styles.muted}>Empty folder.</p>
          )}
          {listing.value.truncated && <p className={styles.note}>Only the first entries are listed.</p>}
        </>
      )}

      {file.state === "loading" && <p className={styles.muted}>Opening…</p>}
      {file.state === "error" && <Retry error={file.error} onRetry={() => filePath && openFile(filePath)} />}
      {file.state === "ready" && (
        <section className={styles.viewer} aria-label="File">
          <div className={styles.toolbar}>
            <span className={styles.mono}>{file.value.path}</span>
            {file.value.kind !== "denied" && (
              <button type="button" className={styles.button} onClick={startCopy} disabled={copy.step === "busy"}>
                Copy to work folder…
              </button>
            )}
          </div>
          {file.value.kind === "text" && (
            <>
              {file.value.truncated && (
                <p className={styles.note} data-testid="file-truncated">
                  Showing the first {sizeText(new Blob([file.value.text]).size)} of {sizeText(file.value.size)}.
                </p>
              )}
              <pre className={styles.pre} data-testid="file-text">
                {file.value.text}
              </pre>
            </>
          )}
          {file.value.kind === "binary" && (
            <p className={styles.note} data-testid="file-binary">
              Binary file ({sizeText(file.value.size)}): not shown. Copy it out to open it.
            </p>
          )}
          {file.value.kind === "denied" && (
            <p className={styles.denied} data-testid="file-denied">
              The walls block this file: {file.value.reason}
            </p>
          )}
          {copy.step === "preview" && (
            <div className={styles.confirm} data-testid="copy-preview">
              <span title={copy.work_path}>
                {baseName(copy.work_path)}, {sizeText(copy.size_bytes)}, into this sandbox's work folder
              </span>
              <button type="button" className={styles.button} onClick={confirmCopy}>
                Copy
              </button>
              <button type="button" className={styles.button} onClick={() => setCopy({ step: "idle" })}>
                Cancel
              </button>
            </div>
          )}
          {copy.step === "refused" && (
            <p className={styles.denied} role="alert" data-testid="copy-refused">
              {REFUSED_TEXT[copy.reason]} Nothing was copied.
            </p>
          )}
          {copy.step === "done" && (
            <p className={styles.ok} data-testid="copy-done">
              Saved as {copy.work_path}
            </p>
          )}
          {copy.step === "error" && (
            <p className={styles.error} role="alert">
              {copy.error}
            </p>
          )}
        </section>
      )}
    </div>
  );
}

const TABS: { id: Tab; label: string }[] = [
  { id: "summary", label: "Summary" },
  { id: "processes", label: "Processes" },
  { id: "files", label: "Files" },
];

export default function InspectPane({ row, api, hidden }: InspectPaneProps) {
  const [tab, setTab] = useState<Tab>("summary");
  // A new row or a newer version of it starts over; late replies for the old one are dropped.
  const version = `${row.id}:${row.updated}`;
  if (hidden) return null;
  const onTabKey = (ev: KeyboardEvent<HTMLDivElement>) => {
    const i = TABS.findIndex((t) => t.id === tab);
    const next = ev.key === "ArrowRight" ? (i + 1) % TABS.length : ev.key === "ArrowLeft" ? (i - 1 + TABS.length) % TABS.length : -1;
    if (next < 0) return;
    ev.preventDefault();
    setTab(TABS[next].id);
  };
  return (
    <section className={styles.pane} aria-label="Inspect">
      <div role="tablist" aria-label="Inspect" className={styles.tabs} onKeyDown={onTabKey}>
        {TABS.map((t) => (
          <button
            key={t.id}
            type="button"
            role="tab"
            aria-selected={tab === t.id}
            tabIndex={tab === t.id ? 0 : -1}
            className={tab === t.id ? styles.tabActive : styles.tab}
            onClick={() => setTab(t.id)}
          >
            {t.label}
          </button>
        ))}
      </div>
      <div role="tabpanel">
        {tab === "summary" && <SummaryTab key={version} row={row} api={api} version={version} />}
        {tab === "processes" && <ProcessesTab key={version} row={row} api={api} version={version} />}
        {tab === "files" && <FilesTab key={version} row={row} api={api} version={version} />}
      </div>
    </section>
  );
}

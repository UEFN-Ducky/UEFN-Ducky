// Inspect a container's files and processes without a shell (S8.43). Works on images with no
// terminal program: the backend reads them from outside. Nothing loads until asked: one
// directory or one file at a time, no polling, no file content collected on its own, and late
// replies for a row or version no longer selected are dropped. Copy out writes only a new file in
// this sandbox's own work folder (S7.25), after a preview; it never writes anywhere else.
// Into the container (`InspectWriteApi`): copy a file or folder in, edit, delete, a new folder.
// What replaces or deletes asks first, and nothing is offered on a read-only mount.
import { Suspense, lazy, useCallback, useEffect, useRef, useState, type DragEvent, type KeyboardEvent, type MouseEvent } from "react";
import type { SandboxRow } from "../../types/panel";
import { dragHasOsFiles } from "../../utils/osFileDrag";
import type { FileEditorApi } from "./FileEditor";
import own from "./InspectFiles.module.css";
import styles from "./InspectPane.module.css";

// The editor loads only when a file is edited.
const FileEditor = lazy(() => import("./FileEditor"));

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

/** A file or folder on this PC, by its real path. */
export interface HostPick {
  path: string;
  name: string;
  dir?: boolean;
}

export interface WriteRefusal {
  ok: false;
  /** "exists": the target is there already and `replace` was not given. */
  code?: string;
  error: string;
  fix?: string;
}

/** The count of a delete or a folder copy; the same call with its `confirm` does the work. */
export type Counted = { ok: true; text: string; confirm?: string } | WriteRefusal;

export interface FileChanges {
  files: { path: string; change: "added" | "changed" | "deleted" }[];
  /** Not every change is named. */
  truncated?: boolean;
}

/** Changes in the container, each the person's own click. Every call answers once its work ended. */
export interface InspectWriteApi {
  /** The app's file picker. Left out where no path of this PC exists (a browser on another PC). */
  pickFiles?(): Promise<HostPick[]>;
  /** The real paths of what was just dropped, by name. Left out like `pickFiles`. */
  droppedPaths?(names: string[]): Promise<HostPick[]>;
  /** Files are held over the list (true) or left it (false): the app's own drop must not take them. */
  holdDrop?(over: boolean): void;
  /** sandbox_transfer: `guestPath` is the file's full path in the container. */
  copyIn(rowId: string, hostPath: string, guestPath: string, replace: boolean): Promise<{ ok: true; bytes: number } | WriteRefusal>;
  /** sandbox_folder_copy "in": the folder lands in `guestDir`; no `confirm` = its size only. */
  copyFolder(rowId: string, hostPath: string, guestDir: string, confirm: string): Promise<Counted>;
  /** sandbox_file_delete; no `confirm` = its count only. */
  remove(rowId: string, path: string, confirm: string): Promise<Counted>;
  mkdir(rowId: string, path: string): Promise<{ ok: true } | WriteRefusal>;
  changes(rowId: string, signal: AbortSignal): Promise<FileChanges>;
  editor: FileEditorApi;
}

export interface InspectApi {
  /** Left out: the pane only reads. */
  write?: InspectWriteApi;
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

const isUnder = (path: string, dir: string) => dir === "/" || path === dir || path.startsWith(`${dir}/`);

/** May `path` be written, as its innermost mount says? Unknown mounts (null): no. */
export function writable(path: string, mounts: readonly InspectMount[] | null): boolean {
  if (!mounts) return false;
  const holds = mounts.filter((m) => isUnder(path, m.guest)).sort((a, b) => b.guest.length - a.guest.length)[0];
  return !holds || !(holds.read_only || holds.denied);
}

/** What the start of the container didn't have: the file itself, or something in the folder. */
function changeOf(path: string, dir: boolean, changes: FileChanges | null): string | undefined {
  const itself = changes?.files.find((f) => f.path === path && f.change !== "deleted");
  if (itself) return `${itself.change} since the start`;
  return dir && changes?.files.some((f) => isUnder(f.path, path)) ? "holds changes since the start" : undefined;
}

/** The one line for a copy in, a delete or a new folder: how it goes, or a question. */
type Strip =
  | { step: "idle" }
  | { step: "busy" | "done" | "error"; text: string }
  | { step: "ask"; text: string; yes: string; answer: (ok: boolean) => void };

/** The answer, or its refusal as an error. */
function granted<T extends { ok: true }>(r: T | WriteRefusal): T {
  if (r.ok) return r as T;
  const no = r as WriteRefusal;
  throw new Error([no.error, no.fix].filter(Boolean).join(" "));
}

interface MenuAt {
  x: number;
  y: number;
  entry: InspectEntry;
}

/** The right-click menu: arrows move, Escape or a click elsewhere closes it. */
function EntryMenu({ at, items, onClose }: { at: MenuAt; items: { label: string; run: () => void }[]; onClose: () => void }) {
  const box = useRef<HTMLDivElement>(null);
  const close = useRef(onClose);
  close.current = onClose;
  useEffect(() => {
    box.current?.querySelector("button")?.focus();
    const away = (e: Event) => {
      if (!box.current?.contains(e.target as Node)) close.current();
    };
    document.addEventListener("pointerdown", away);
    return () => document.removeEventListener("pointerdown", away);
  }, [at]);
  const onKey = (e: KeyboardEvent) => {
    const buttons = [...(box.current?.querySelectorAll("button") ?? [])];
    const i = buttons.indexOf(document.activeElement as HTMLButtonElement);
    if (e.key === "Escape") onClose();
    else if (e.key === "ArrowDown") buttons[(i + 1) % buttons.length]?.focus();
    else if (e.key === "ArrowUp") buttons[(i - 1 + buttons.length) % buttons.length]?.focus();
    else return;
    e.preventDefault();
    e.stopPropagation();
  };
  return (
    <div ref={box} role="menu" aria-label={at.entry.name} className={own.menu} style={{ left: at.x, top: at.y }} onKeyDown={onKey}>
      {items.map((item) => (
        <button
          key={item.label}
          type="button"
          role="menuitem"
          onClick={() => {
            onClose();
            item.run();
          }}
        >
          {item.label}
        </button>
      ))}
    </div>
  );
}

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
  const write = api.write;
  const [mounts, setMounts] = useState<InspectMount[] | null>(null);
  const [changes, setChanges] = useState<FileChanges | null>(null);
  const [changedOnly, setChangedOnly] = useState(false);
  const [strip, setStrip] = useState<Strip>({ step: "idle" });
  const [editing, setEditing] = useState<string | null>(null);
  const [naming, setNaming] = useState<string | null>(null);
  const [menu, setMenu] = useState<MenuAt | null>(null);
  const [over, setOver] = useState(false);
  const mountSlot = useSlot(version);
  const changeSlot = useSlot(version);
  /** The folder shown now: work that ends later lists it again, not the one it began in. */
  const shownDir = useRef("/");
  const working = useRef(false);
  const gone = useRef(false);
  useEffect(() => {
    gone.current = false;
    return () => {
      gone.current = true;
    };
  }, []);

  const list = useCallback(
    (path: string) =>
      void dirSlot(
        (sig) => api.listDir(row.id, path, sig),
        (r) => setListing(r.ok ? { state: "ready", value: r.value } : { state: "error", error: r.error }),
      ),
    [api, row.id, dirSlot],
  );

  const openDir = useCallback(
    (path: string) => {
      shownDir.current = path;
      setDir(path);
      setActive(0);
      setFile({ state: "idle" });
      setCopy({ step: "idle" });
      setNaming(null);
      setMenu(null);
      setListing({ state: "loading" });
      list(path);
    },
    [list],
  );

  const loadChanges = useCallback(() => {
    if (!write) return;
    // No change list (an engine without one): no dots, and the list works as before.
    void changeSlot(
      (sig) => write.changes(row.id, sig),
      (r) => setChanges(r.ok ? r.value : null),
    );
  }, [write, row.id, changeSlot]);

  useEffect(() => {
    if (!write) return;
    // Unread mounts hide nothing: the backend refuses a read-only one itself.
    void mountSlot(
      (sig) => api.summary(row.id, sig),
      (r) => setMounts(r.ok ? r.value.mounts : []),
    );
    loadChanges();
  }, [api, write, row.id, mountSlot, loadChanges]);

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

  const all = listing.state === "ready" && listing.value.kind === "dir" ? listing.value.entries : [];
  const marks = new Map(all.map((e) => [e.name, changeOf(joinPath(dir, e.name), e.kind === "dir", changes)]));
  const entries = changedOnly && changes ? all.filter((e) => marks.get(e.name)) : all;
  const canWriteHere = !!write && listing.state === "ready" && listing.value.kind === "dir" && writable(dir, mounts);

  const choose = (e: InspectEntry) => {
    const path = joinPath(dir, e.name);
    if (e.kind === "dir") openDir(path);
    // The open editor asks about its unsaved text before it takes the other file.
    else if (editing !== null) setEditing(path);
    else openFile(path);
  };

  /** One change at a time; the folder and the dots are read again after it, also when it failed. */
  const work = async (job: () => Promise<string | null>) => {
    if (working.current) return;
    working.current = true;
    let end: Strip;
    try {
      const text = await job();
      end = text ? { step: "done", text } : { step: "idle" };
    } catch (e) {
      end = { step: "error", text: errText(e) };
    }
    working.current = false;
    if (gone.current) return;
    setStrip(end);
    list(shownDir.current);
    loadChanges();
  };
  const say = (text: string) => setStrip({ step: "busy", text });
  const ask = (text: string, yes: string) => new Promise<boolean>((answer) => setStrip({ step: "ask", text, yes, answer }));

  /** Copies each pick into the folder shown when it began. */
  const bring = async (to: InspectWriteApi, into: string, picks: HostPick[]): Promise<string | null> => {
    const copied: string[] = [];
    for (const p of picks) {
      if (p.dir) {
        say(`Measuring ${p.name}…`);
        const size = granted(await to.copyFolder(row.id, p.path, into, ""));
        if (!(await ask(size.text, "Copy"))) continue;
        say(`Copying ${p.name}…`);
        granted(await to.copyFolder(row.id, p.path, into, size.confirm ?? ""));
      } else {
        const target = joinPath(into, p.name);
        say(`Copying ${p.name}…`);
        let done = await to.copyIn(row.id, p.path, target, false);
        if (!done.ok && done.code === "exists") {
          if (!(await ask(`${target} is already there. Replace it?`, "Replace"))) continue;
          say(`Copying ${p.name}…`);
          done = await to.copyIn(row.id, p.path, target, true);
        }
        granted(done);
      }
      copied.push(p.name);
    }
    return copied.length ? `Copied ${copied.length > 3 ? `${copied.length} items` : copied.join(", ")} to ${into}` : null;
  };

  const pick = () => {
    if (!write?.pickFiles) return;
    const [to, into, choosePaths] = [write, dir, write.pickFiles];
    void work(async () => bring(to, into, await choosePaths()));
  };

  const canDrop = canWriteHere && !!write?.droppedPaths;
  const onDragOver = (ev: DragEvent) => {
    if (!canDrop || !dragHasOsFiles(ev.dataTransfer)) return;
    ev.preventDefault();
    ev.stopPropagation();
    ev.dataTransfer.dropEffect = "copy";
    if (over) return;
    setOver(true);
    write?.holdDrop?.(true);
  };
  const onDragLeave = (ev: DragEvent) => {
    if (!over || ev.currentTarget.contains(ev.relatedTarget as Node | null)) return;
    setOver(false);
    write?.holdDrop?.(false);
  };
  const onDrop = (ev: DragEvent) => {
    if (!canDrop || !write?.droppedPaths || !dragHasOsFiles(ev.dataTransfer)) return;
    ev.preventDefault();
    ev.stopPropagation();
    setOver(false);
    // Read now: the browser empties the drop once this handler returns.
    const names = Array.from(ev.dataTransfer.files, (f) => f.name);
    const folders = new Set(
      Array.from(ev.dataTransfer.items ?? [], (i) => i.webkitGetAsEntry?.()).flatMap((e) => (e?.isDirectory ? [e.name] : [])),
    );
    const [to, into, pathsOf] = [write, dir, write.droppedPaths];
    void work(async () => {
      const picks = await pathsOf(names);
      if (!picks.length) throw new Error("Ducky could not tell where that lies on this PC. Use Copy here… instead.");
      return bring(to, into, picks.map((p) => ({ ...p, dir: p.dir ?? folders.has(p.name) })));
    });
  };

  const remove = (path: string) => {
    if (!write) return;
    void work(async () => {
      say(`Counting ${path}…`);
      const count = granted(await write.remove(row.id, path, ""));
      if (!(await ask(`${count.text}?`, "Delete"))) return null;
      say(`Deleting ${path}…`);
      const done = granted(await write.remove(row.id, path, count.confirm ?? ""));
      setFile({ state: "idle" });
      setEditing((at) => (at !== null && isUnder(at, path) ? null : at));
      return done.text;
    });
  };

  const makeFolder = () => {
    const name = (naming ?? "").trim();
    if (!write || !name) return;
    if (name.includes("/")) return setStrip({ step: "error", text: "A folder's name has no / in it." });
    const path = joinPath(dir, name);
    setNaming(null);
    void work(async () => {
      say(`Making ${path}…`);
      granted(await write.mkdir(row.id, path));
      return `Made ${path}`;
    });
  };

  const menuItems = (e: InspectEntry) => {
    const path = joinPath(dir, e.name);
    const items: { label: string; run: () => void }[] = [];
    if (e.kind !== "dir") {
      items.push({ label: "Edit", run: () => setEditing(path) });
      // Its preview stands where the editor is: closing that is the person's own step.
      if (editing === null) {
        items.push({
          label: "Download",
          run: () => {
            openFile(path);
            startCopy(path);
          },
        });
      }
    }
    if (writable(path, mounts)) items.push({ label: "Delete…", run: () => remove(path) });
    if (canWriteHere) items.push({ label: "New folder…", run: () => setNaming("") });
    return items;
  };

  const onMenu = (ev: MouseEvent<HTMLUListElement>) => {
    if (!write) return;
    // The menu key sends the list itself: the entry the arrows stand on.
    const at = (ev.target as HTMLElement).closest<HTMLElement>("[data-i]");
    const i = at ? Number(at.dataset.i) : active;
    const entry = entries[i];
    if (!entry) return;
    ev.preventDefault();
    setActive(i);
    setMenu(menuItems(entry).length ? { x: ev.clientX, y: ev.clientY, entry } : null);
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
  const startCopy = (path: string) => {
    if (!path) return;
    setCopy({ step: "busy" });
    void copySlot(
      (sig) => api.copyPreview(row.id, path, sig),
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
      {write && (
        <div className={styles.toolbar}>
          {canWriteHere && write.pickFiles && (
            <button type="button" className={styles.button} onClick={pick} disabled={strip.step === "busy" || strip.step === "ask"}>
              Copy here…
            </button>
          )}
          {canWriteHere && (
            <button type="button" className={styles.button} onClick={() => setNaming("")} disabled={strip.step === "busy" || strip.step === "ask"}>
              New folder…
            </button>
          )}
          {changes && (
            <label className={own.switch}>
              <input
                type="checkbox"
                role="switch"
                checked={changedOnly}
                onChange={(e) => {
                  setChangedOnly(e.target.checked);
                  setActive(0);
                }}
              />
              Changed only
            </label>
          )}
        </div>
      )}
      {changedOnly && changes?.truncated && <p className={styles.note}>Too many changes to name them all; some are missing here.</p>}
      {naming !== null && (
        <form
          className={styles.confirm}
          onSubmit={(e) => {
            e.preventDefault();
            makeFolder();
          }}
        >
          <input
            className={own.name}
            aria-label="New folder's name"
            autoFocus
            value={naming}
            onChange={(e) => setNaming(e.target.value)}
            onKeyDown={(e) => e.key === "Escape" && setNaming(null)}
          />
          <button type="submit" className={styles.button} disabled={!naming.trim()}>
            Create
          </button>
          <button type="button" className={styles.button} onClick={() => setNaming(null)}>
            Cancel
          </button>
        </form>
      )}
      {strip.step === "ask" && (
        <div className={styles.confirm} role="alert" data-testid="write-ask">
          <span>{strip.text}</span>
          <button type="button" className={styles.button} onClick={() => strip.answer(true)}>
            {strip.yes}
          </button>
          <button type="button" className={styles.button} onClick={() => strip.answer(false)}>
            Cancel
          </button>
        </div>
      )}
      {(strip.step === "busy" || strip.step === "done") && (
        <p className={strip.step === "done" ? styles.ok : styles.muted} role="status">
          {strip.text}
        </p>
      )}
      {strip.step === "error" && (
        <p className={styles.error} role="alert">
          {strip.text}
        </p>
      )}
      {listing.state === "loading" && <p className={styles.muted}>Reading…</p>}
      {listing.state === "error" && <Retry error={listing.error} onRetry={() => openDir(dir)} />}
      {listing.state === "ready" && listing.value.kind === "denied" && (
        <p className={styles.denied} data-testid="dir-denied">
          The walls block this folder: {listing.value.reason}
        </p>
      )}
      {listing.state === "ready" && listing.value.kind === "dir" && (
        <div
          className={over ? `${own.drop} ${own.dropOver}` : own.drop}
          data-testid="files-drop"
          onDragOver={onDragOver}
          onDragLeave={onDragLeave}
          onDrop={onDrop}
        >
          {entries.length ? (
            <ul
              ref={listRef}
              className={styles.files}
              role="listbox"
              aria-label="Files"
              tabIndex={0}
              aria-activedescendant={entries[active] ? `inspect-entry-${active}` : undefined}
              onKeyDown={onKey}
              onContextMenu={onMenu}
            >
              {entries.map((e, i) => (
                <li
                  key={e.name}
                  data-i={i}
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
                  {marks.get(e.name) && (
                    <span className={own.dot} role="img" aria-label={marks.get(e.name)} title={marks.get(e.name)}>
                      ●
                    </span>
                  )}
                  {e.kind !== "dir" && <span className={styles.size}>{sizeText(e.size)}</span>}
                </li>
              ))}
            </ul>
          ) : (
            <p className={styles.muted}>{all.length ? "Nothing here changed since the start." : "Empty folder."}</p>
          )}
          {listing.value.truncated && <p className={styles.note}>Only the first entries are listed.</p>}
          {over && <p className={styles.muted}>Drop to copy into {dir}</p>}
        </div>
      )}
      {menu && <EntryMenu at={menu} items={menuItems(menu.entry)} onClose={() => (setMenu(null), listRef.current?.focus())} />}
      {write && editing !== null && (
        <Suspense fallback={<p className={styles.muted}>Opening…</p>}>
          <FileEditor
            api={write.editor}
            rowId={row.id}
            path={editing}
            onStay={(_, path) => setEditing(path)}
            onClose={() => {
              setEditing(null);
              setFile({ state: "idle" });
              list(shownDir.current);
              loadChanges();
            }}
          />
        </Suspense>
      )}

      {file.state === "loading" && <p className={styles.muted}>Opening…</p>}
      {file.state === "error" && <Retry error={file.error} onRetry={() => filePath && openFile(filePath)} />}
      {file.state === "ready" && editing === null && (
        <section className={styles.viewer} aria-label="File">
          <div className={styles.toolbar}>
            <span className={styles.mono}>{file.value.path}</span>
            {write && file.value.kind === "text" && (
              <button type="button" className={styles.button} onClick={() => setEditing(filePath)}>
                Edit
              </button>
            )}
            {file.value.kind !== "denied" && (
              <button type="button" className={styles.button} onClick={() => startCopy(filePath)} disabled={copy.step === "busy"}>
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
        {/* By the row alone: a newer version of it must not drop unsaved text or a running copy. */}
        {tab === "files" && <FilesTab key={row.id} row={row} api={api} version={row.id} />}
      </div>
    </section>
  );
}

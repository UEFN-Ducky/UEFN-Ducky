// One volume's page: who uses it, the files in it and its backups, with Clone, Empty, Export
// and Import. Each action says which containers it stops before anything runs. Files can be
// changed only while nobody uses the volume.
import { useCallback, useEffect, useRef, useState } from "react";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./InspectPane.module.css";

export interface VolumeUser {
  container: string;
  /** `<stack>/<service>`, or the lone container's name. */
  service: string;
  image: string;
  ports: string[];
  /** Where the volume appears in the container. */
  path: string;
  writes: boolean;
  running: boolean;
}

export interface VolumeFacts {
  volume_id: string;
  name: string;
  project: string;
  /** null = not measured yet. */
  bytes: number | null;
  busy: boolean;
  /** The running services a clone, empty, export or import over it stops for its time. */
  stops: string[];
  users: VolumeUser[];
}

export interface VolumeEntry {
  name: string;
  kind: "dir" | "file" | "link";
  size?: number;
}

export type VolumeAt =
  | { kind: "dir"; path: string; entries: VolumeEntry[]; truncated: boolean }
  /** `seen` goes back with a save; null = only the start is shown, so it can't be edited. */
  | { kind: "text"; path: string; text: string; size: number; truncated: boolean; seen: string | null }
  | { kind: "binary"; path: string; size: number };

export interface VolumeCopy {
  id: string;
  created: number;
  size_mb: number;
  protected?: boolean;
  verified: boolean | null;
}

export interface VolumeToolResult {
  ok?: boolean;
  /** False: the person closed the file box, nothing ran. */
  picked?: boolean;
  name?: string;
  path?: string;
  files?: number;
  bytes?: number;
  backup?: string | null;
  not_started?: string[];
  note?: string;
}

export interface VolumeToolJob {
  id: string;
  state: "queued" | "running" | "done" | "failed" | "cancelled";
  error?: string | null;
  result?: VolumeToolResult;
}

type Started = Promise<SandboxAnswer<{ job: VolumeToolJob }>>;

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface VolumeFilesApi {
  /** `sandbox_volume_files(volume_id)`: who uses it; starts nothing. */
  facts(volumeId: string): Promise<SandboxAnswer<VolumeFacts>>;
  /** `sandbox_volume_files(volume_id, path)`. */
  look(volumeId: string, path: string): Promise<SandboxAnswer<VolumeFacts & { at: VolumeAt }>>;
  /** …with `action` `write`, the new `text` and the `seen` its read gave. */
  save(volumeId: string, path: string, text: string, seen: string): Promise<SandboxAnswer<object>>;
  /** …with `action` `delete`. */
  remove(volumeId: string, path: string): Promise<SandboxAnswer<object>>;
  /** …with `action` `copy_out`: Ducky's window asks where to. */
  download(volumeId: string, path: string): Started;
  clone(volumeId: string, name: string): Started;
  /** `identity` is the volume's name as the person typed it. */
  empty(volumeId: string, identity: string, backup: boolean): Started;
  exportFile(volumeId: string): Started;
  /** `name`: the volume's own puts the file over it, any other makes a new volume. */
  importFile(volumeId: string, name: string): Started;
  backups(volumeId: string): Promise<SandboxAnswer<{ items: VolumeCopy[] }>>;
  job(jobId: string): Promise<SandboxAnswer<{ job: VolumeToolJob }>>;
  cancel(jobId: string): Promise<SandboxAnswer<object>>;
}

interface Props {
  api: VolumeFilesApi;
  volumeId: string;
  onBack?: () => void;
  /** A clone, empty or import changed the volumes. */
  onChanged?: () => void;
  /** How often a running job is polled, ms. */
  pollMs?: number;
}

type Tab = "used" | "files" | "backups";
type Action = "clone" | "empty" | "export" | "import";
type Work = Action | "download";

const TABS: [Tab, string][] = [
  ["used", "Used by"],
  ["files", "Files"],
  ["backups", "Backups"],
];
const ACTIONS: [Action, string][] = [
  ["clone", "Clone"],
  ["empty", "Empty"],
  ["export", "Export"],
  ["import", "Import"],
];
const DOING: Record<Work, string> = {
  clone: "Cloning",
  empty: "Emptying",
  export: "Exporting",
  import: "Importing",
  download: "Downloading",
};

function sizeText(bytes: number): string {
  if (bytes >= 1024 ** 3) return `${(bytes / 1024 ** 3).toFixed(1)} GB`;
  if (bytes >= 1024 ** 2) return `${Math.round(bytes / 1024 ** 2)} MB`;
  return bytes >= 1024 ? `${Math.round(bytes / 1024)} KB` : `${bytes} B`;
}

const join = (dir: string, name: string) => (dir === "/" ? `/${name}` : `${dir}/${name}`);
const parent = (path: string) => path.slice(0, path.lastIndexOf("/")) || "/";
const words = (r: { error: string; fix?: string }) => (r.fix ? `${r.error} ${r.fix}` : r.error);
const thrown = (e: unknown) => ({ ok: false as const, code: "disconnected" as const, error: String((e as Error)?.message ?? e) });

/** What an action does to the containers, said before it runs. */
export function stopsText(stops: string[]): string {
  if (!stops.length) return "No running container uses it, so nothing is stopped.";
  return `Stops ${stops.join(", ")} for about the copy, then starts ${stops.length > 1 ? "them" : "it"} again.`;
}

/** What a finished job did, in one or two sentences. */
export function doneText(work: Work, r: VolumeToolResult | undefined): string {
  if (r?.picked === false) return "No file was picked. Nothing changed.";
  const amount = r?.files === undefined ? "" : ` (${r.files} files, ${sizeText(r.bytes ?? 0)})`;
  const said: Record<Work, string> = {
    clone: `Cloned to ${r?.name ?? "the new volume"}${amount}; the copy has the same hash.`,
    empty: `Emptied.${r?.backup ? " Its old data is in Backups." : ""}`,
    export: `Saved to ${r?.path ?? "the file"}${amount}, with its hash beside it.`,
    import: `Imported into ${r?.name ?? "the volume"}${amount}.${r?.backup ? " Its old data is in Backups." : ""}`,
    download: `Saved to ${r?.path ?? "the file"}.`,
  };
  const left = r?.not_started?.length ? ` Did not start again: ${r.not_started.join(", ")}.` : "";
  return said[work] + left + (r?.note ? ` ${r.note}` : "");
}

export default function VolumeFiles({ api, volumeId, onBack, onChanged, pollMs = 1000 }: Props) {
  const [facts, setFacts] = useState<VolumeFacts | null>(null);
  const [error, setError] = useState("");
  const [tab, setTab] = useState<Tab>("used");
  const [action, setAction] = useState<Action | null>(null);
  const [work, setWork] = useState<{ kind: Work; id: string } | null>(null);
  const [said, setSaid] = useState<{ ok: boolean; text: string } | null>(null);
  /** Rises when the volume's content changed, so Files and Backups read it again. */
  const [version, setVersion] = useState(0);
  const alive = useRef(true);
  useEffect(() => {
    alive.current = true;
    return () => void (alive.current = false);
  }, []);

  const load = useCallback(async () => {
    const r = await api.facts(volumeId).catch(thrown);
    if (!alive.current) return;
    if (!r.ok) return setError(words(r));
    setError("");
    setFacts(r);
  }, [api, volumeId]);

  useEffect(() => void load(), [load]);

  async function start(kind: Work, call: () => Started) {
    setSaid(null);
    setWork({ kind, id: "" });
    const first = await call().catch(thrown);
    if (!alive.current) return;
    if (!first.ok) {
      setWork(null);
      return setSaid({ ok: false, text: words(first) });
    }
    let job = first.job;
    setWork({ kind, id: job.id });
    while (job.state === "queued" || job.state === "running") {
      await new Promise((done) => setTimeout(done, pollMs));
      const r = await api.job(job.id).catch(thrown);
      if (!alive.current) return;
      if (!r.ok) {
        setWork(null);
        return setSaid({ ok: false, text: words(r) });
      }
      job = r.job;
    }
    setWork(null);
    if (job.state !== "done") return setSaid({ ok: false, text: job.error || "It did not finish." });
    setSaid({ ok: true, text: doneText(kind, job.result) });
    if (kind === "download" || job.result?.picked === false) return;
    setAction(null);
    if (kind === "export") return;
    setVersion((n) => n + 1);
    void load();
    onChanged?.();
  }

  async function cancel() {
    if (!work?.id) return;
    const r = await api.cancel(work.id).catch(thrown);
    if (alive.current && !r.ok) setSaid({ ok: false, text: words(r) });
  }

  if (!facts) {
    return (
      <div className={styles.pane}>
        {error ? <p role="alert" className={styles.error}>{error}</p> : <p className={styles.muted}>Reading the volume…</p>}
        <div className={styles.toolbar}>
          {error && <button type="button" className={styles.button} onClick={() => void load()}>Try again</button>}
          {onBack && <button type="button" className={styles.button} onClick={onBack}>All volumes</button>}
        </div>
      </div>
    );
  }

  const first = facts.users[0];
  const more = facts.users.length - 1;
  const use = first ? `used by ${first.service} at ${first.path}${more > 0 ? ` and ${more} more` : ""}` : "used by nobody";

  return (
    <section className={styles.pane} aria-label={`Volume ${facts.name}`}>
      <div className={styles.toolbar}>
        {onBack && <button type="button" className={styles.button} onClick={onBack}>All volumes</button>}
        <h3 className={styles.heading}>{facts.name}</h3>
        <span className={styles.muted}>{facts.bytes === null ? "size not measured yet" : sizeText(facts.bytes)} · {use}</span>
      </div>
      {error && <p role="alert" className={styles.error}>{error}</p>}

      <div className={styles.toolbar}>
        {ACTIONS.map(([key, label]) => (
          <button
            key={key}
            type="button"
            className={styles.button}
            aria-expanded={action === key}
            disabled={work !== null}
            onClick={() => {
              setSaid(null);
              setAction(action === key ? null : key);
              // Who is running may have changed since the page opened.
              void load();
            }}
          >
            {label}
          </button>
        ))}
      </div>
      {action && <ActionForm key={action} action={action} facts={facts} busy={work !== null} api={api} start={start} />}
      {work && (
        <div role="status" className={styles.toolbar}>
          <span>{DOING[work.kind]}…</span>
          <button type="button" className={styles.button} disabled={!work.id} onClick={() => void cancel()}>
            Cancel
          </button>
        </div>
      )}
      {said && <p role={said.ok ? "status" : "alert"} className={said.ok ? styles.ok : styles.error}>{said.text}</p>}

      <div role="tablist" aria-label="Volume" className={styles.tabs}>
        {TABS.map(([key, label]) => (
          <button key={key} type="button" role="tab" aria-selected={tab === key} className={tab === key ? styles.tabActive : styles.tab} onClick={() => setTab(key)}>
            {label}
          </button>
        ))}
      </div>
      {tab === "used" && <UsedBy users={facts.users} />}
      {tab === "files" && (
        <Files
          key={version}
          api={api}
          facts={facts}
          working={work !== null}
          onFacts={setFacts}
          download={(path) => void start("download", () => api.download(volumeId, path))}
        />
      )}
      {tab === "backups" && <Backups key={version} api={api} volumeId={volumeId} />}
    </section>
  );
}

interface FormProps {
  action: Action;
  facts: VolumeFacts;
  busy: boolean;
  api: VolumeFilesApi;
  start: (kind: Work, call: () => Started) => Promise<void>;
}

function ActionForm({ action, facts, busy, api, start }: FormProps) {
  const [name, setName] = useState(action === "clone" ? `${facts.name}-copy` : action === "import" ? `${facts.name}-import` : "");
  const [backup, setBackup] = useState(true);
  const id = facts.volume_id;
  const size = facts.bytes === null ? "" : ` (${sizeText(facts.bytes)})`;
  const typed = name.trim();
  const over = action === "import" && typed === facts.name;

  if (action === "export") {
    return (
      <div className={styles.block}>
        <p>Save {facts.name}{size} as a .tar or .tar.gz file you pick. {stopsText(facts.stops)}</p>
        <div className={styles.confirm}>
          <button type="button" className={styles.button} disabled={busy} onClick={() => void start("export", () => api.exportFile(id))}>
            Pick a file and export
          </button>
        </div>
      </div>
    );
  }
  if (action === "empty") {
    return (
      <div className={styles.block}>
        <p>Deletes every file in {facts.name}{size}. The volume and everything attached to it stay. {stopsText(facts.stops)}</p>
        <label>
          <input type="checkbox" checked={backup} onChange={(e) => setBackup(e.target.checked)} /> Back it up first
        </label>
        {!backup && <p className={styles.error}>Without a backup its data can't come back.</p>}
        <div className={styles.confirm}>
          <label>
            Type {facts.name} to confirm <input value={name} onChange={(e) => setName(e.target.value)} />
          </label>
          <button type="button" className={styles.button} disabled={busy || typed !== facts.name} onClick={() => void start("empty", () => api.empty(id, typed, backup))}>
            {backup ? "Back up and empty" : "Empty without a backup"}
          </button>
        </div>
      </div>
    );
  }
  if (action === "clone") {
    return (
      <div className={styles.block}>
        <p>Clone {facts.name}{size} into a new volume of {facts.project}. {stopsText(facts.stops)}</p>
        <div className={styles.confirm}>
          <label>
            New volume <input value={name} onChange={(e) => setName(e.target.value)} />
          </label>
          <button type="button" className={styles.button} disabled={busy || !typed || typed === facts.name} onClick={() => void start("clone", () => api.clone(id, typed))}>
            Clone
          </button>
        </div>
      </div>
    );
  }
  return (
    <div className={styles.block}>
      <p>
        Import a .tar or .tar.gz file into a volume of {facts.project}. Every entry is checked first.{" "}
        {over ? `This replaces the data in ${facts.name}; it is backed up first. ${stopsText(facts.stops)}` : `A new volume is made. Type ${facts.name} to replace its data instead.`}
      </p>
      <div className={styles.confirm}>
        <label>
          Into volume <input value={name} onChange={(e) => setName(e.target.value)} />
        </label>
        <button type="button" className={styles.button} disabled={busy || !typed} onClick={() => void start("import", () => api.importFile(id, typed))}>
          {over ? "Pick a file and replace" : "Pick a file and import"}
        </button>
      </div>
    </div>
  );
}

function UsedBy({ users }: { users: VolumeUser[] }) {
  if (!users.length) return <p className={styles.muted}>No container uses this volume.</p>;
  return (
    <table className={styles.table}>
      <thead>
        <tr>
          <th>Container</th>
          <th>Image</th>
          <th>Port</th>
          <th>Path</th>
        </tr>
      </thead>
      <tbody>
        {users.map((u) => (
          <tr key={u.container}>
            <td>
              <span title={u.container}>{u.service}</span>{" "}
              <span className={styles.muted}>{u.running ? "running" : "stopped"}{u.writes ? "" : ", read only"}</span>
            </td>
            <td className={styles.mono}>{u.image}</td>
            <td>{u.ports.join(", ") || "None"}</td>
            <td className={styles.mono}>{u.path}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

interface FilesProps {
  api: VolumeFilesApi;
  facts: VolumeFacts;
  working: boolean;
  onFacts: (facts: VolumeFacts) => void;
  download: (path: string) => void;
}

function Files({ api, facts, working, onFacts, download }: FilesProps) {
  const id = facts.volume_id;
  const [path, setPath] = useState("/");
  const [at, setAt] = useState<VolumeAt | null>(null);
  const [error, setError] = useState("");
  const [draft, setDraft] = useState<string | null>(null);
  const [deleting, setDeleting] = useState(false);
  const [busy, setBusy] = useState(false);
  /** Only the newest look is shown. */
  const turn = useRef(0);

  const open = useCallback(
    async (next: string) => {
      const mine = ++turn.current;
      setPath(next);
      setAt(null);
      setError("");
      setDraft(null);
      setDeleting(false);
      const r = await api.look(id, next).catch(thrown);
      if (mine !== turn.current) return;
      if (!r.ok) return setError(words(r));
      setAt(r.at);
      onFacts(r);
    },
    [api, id, onFacts],
  );

  useEffect(() => {
    void open("/");
    return () => void turn.current++;
  }, [open]);

  async function change(call: () => Promise<SandboxAnswer<object>>, then: string) {
    const mine = turn.current;
    setBusy(true);
    setError("");
    const r = await call().catch(thrown);
    setBusy(false);
    if (mine !== turn.current) return;
    if (!r.ok) return setError(words(r));
    void open(then);
  }

  const parts = path.split("/").filter(Boolean);
  const locked = facts.busy || working || busy;

  return (
    <div className={styles.block}>
      {facts.busy && (
        <p className={styles.note}>Read only: {facts.stops.join(", ")} {facts.stops.length > 1 ? "use" : "uses"} this volume. Stop {facts.stops.length > 1 ? "them" : "it"} to edit or delete files.</p>
      )}
      <nav aria-label="Path" className={styles.crumbs}>
        <button type="button" className={styles.crumb} onClick={() => void open("/")}>{facts.name}</button>
        {parts.map((part, i) => (
          <span key={i}>
            <span className={styles.sep}>/</span>
            <button type="button" className={styles.crumb} onClick={() => void open(`/${parts.slice(0, i + 1).join("/")}`)}>{part}</button>
          </span>
        ))}
      </nav>
      {error && (
        <div className={styles.toolbar}>
          <p role="alert" className={styles.error}>{error}</p>
          <button type="button" className={styles.button} onClick={() => void open(path)}>Open again</button>
        </div>
      )}
      {!at && !error && <p className={styles.muted}>Reading…</p>}
      {at?.kind === "dir" && (
        <>
          {at.entries.length === 0 && <p className={styles.muted}>Empty folder.</p>}
          <ul aria-label="Files" className={styles.files}>
            {at.entries.map((e) => (
              <li key={e.name} className={styles.entry}>
                <span className={styles.kind} aria-hidden="true">{e.kind === "dir" ? "▸" : e.kind === "link" ? "↪" : "·"}</span>
                <button type="button" className={styles.crumb} onClick={() => void open(join(path, e.name))}>{e.name}</button>
                {e.size !== undefined && <span className={styles.size}>{sizeText(e.size)}</span>}
              </li>
            ))}
          </ul>
          {at.truncated && <p className={styles.note}>Only the first {at.entries.length} entries are listed.</p>}
        </>
      )}
      {at && path !== "/" && (
        <div className={styles.toolbar}>
          {at.kind !== "dir" && (
            <button type="button" className={styles.button} disabled={working || busy} onClick={() => download(path)}>Download</button>
          )}
          {at.kind === "text" && at.seen !== null && draft === null && (
            <button type="button" className={styles.button} disabled={locked} onClick={() => setDraft(at.text)}>Edit</button>
          )}
          {!deleting && (
            <button type="button" className={styles.button} disabled={locked} onClick={() => setDeleting(true)}>
              {at.kind === "dir" ? "Delete folder" : "Delete"}
            </button>
          )}
          {deleting && (
            <span className={styles.confirm}>
              Delete {path}{at.kind === "dir" ? " and everything in it" : ""}?
              <button type="button" className={styles.button} disabled={locked} onClick={() => void change(() => api.remove(id, path), parent(path))}>Yes, delete</button>
              <button type="button" className={styles.button} onClick={() => setDeleting(false)}>Keep</button>
            </span>
          )}
        </div>
      )}
      {at?.kind === "text" && draft === null && (
        <>
          {at.truncated && <p className={styles.note}>Showing the first 64 KB of {sizeText(at.size)}. Download it to see the rest.</p>}
          <pre className={styles.pre}>{at.text}</pre>
        </>
      )}
      {at?.kind === "text" && draft !== null && (
        <>
          <textarea aria-label={`Edit ${path}`} className={styles.pre} style={{ color: "inherit" }} rows={14} value={draft} onChange={(e) => setDraft(e.target.value)} />
          <div className={styles.toolbar}>
            <button type="button" className={styles.button} disabled={locked || draft === at.text} onClick={() => void change(() => api.save(id, path, draft, at.seen ?? ""), path)}>Save</button>
            <button type="button" className={styles.button} onClick={() => setDraft(null)}>Discard</button>
          </div>
        </>
      )}
      {at?.kind === "binary" && <p className={styles.note}>Not a text file ({sizeText(at.size)}). Download it to open it.</p>}
    </div>
  );
}

function Backups({ api, volumeId }: { api: VolumeFilesApi; volumeId: string }) {
  const [items, setItems] = useState<VolumeCopy[] | null>(null);
  const [error, setError] = useState("");
  useEffect(() => {
    let on = true;
    void api.backups(volumeId).catch(thrown).then((r) => {
      if (!on) return;
      if (r.ok) setItems(r.items);
      else setError(words(r));
    });
    return () => void (on = false);
  }, [api, volumeId]);

  if (error) return <p role="alert" className={styles.error}>{error}</p>;
  if (!items) return <p className={styles.muted}>Checking the backups…</p>;
  if (!items.length) return <p className={styles.muted}>No backups of this volume yet.</p>;
  return (
    <table className={styles.table}>
      <thead>
        <tr>
          <th>Made</th>
          <th>Size</th>
          <th>Check</th>
        </tr>
      </thead>
      <tbody>
        {items.map((b) => (
          <tr key={b.id}>
            <td>{new Date(b.created * 1000).toLocaleString()}{b.protected ? " (protected)" : ""}</td>
            <td>{b.size_mb < 1 ? "Under 1 MB" : sizeText(b.size_mb * 1024 ** 2)}</td>
            <td>{b.verified === true ? "Verified" : b.verified === false ? "Check failed" : "Not verified"}</td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

// Export and import of a project: its saved data, its own images and its compose file as one
// .duckyproject file. Export shows the parts with their sizes before a place is picked;
// import shows what is inside, asks for the new name and lists what must be typed again,
// since no secret is ever in the file. Nothing starts by itself on either side.
import { useCallback, useEffect, useRef, useState } from "react";
import { errorText, formatSize } from "./EngineBar";
import styles from "./CheckDialog.module.css";

export interface MovePart {
  kind: "volume" | "image" | "compose";
  name: string;
  /** null = not measured yet. */
  bytes: number | null;
}

export interface MoveNeed {
  kind: "variable" | "secret" | "registry";
  name: string;
}

/** What an export will hold, or what a file holds. */
export interface MoveContents {
  name: string;
  parts: MovePart[];
  /** Pulled again on the other PC, each by digest. */
  public_images: string[];
  needs: MoveNeed[];
  /** One sentence for each thing that is not in the file. */
  left_out: string[];
}

export interface MoveProject {
  /** `<chat>/<project>` */
  id: string;
  name: string;
  chat: string;
  chat_title?: string;
}

export interface MoveJob {
  id: string;
  action: "export" | "import";
  state: "running" | "done" | "failed" | "cancelled";
  step: string;
  done: number;
  total: number;
  error: string;
  /** Export: `path`. Import: `compose`, `needs`, `left_out`, `note`. */
  result: { path?: string; name?: string; compose?: string | null; needs?: MoveNeed[]; left_out?: string[]; note?: string } | null;
}

export type MoveAction = "list" | "preview" | "export" | "inspect" | "import" | "status" | "cancel";

export interface MoveReply {
  ok: boolean;
  error?: string;
  fix?: string;
  projects?: MoveProject[];
  chats?: { id: string; title?: string }[];
  project?: MoveContents;
  /** inspect: a name that is free in the asked chat. */
  suggested?: string;
  job?: MoveJob | null;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface MoveDialogApi {
  /** sandbox_project_move(action, project, target) */
  move(action: MoveAction, project: string, target: string): Promise<MoveReply>;
  /** This PC's own 'Save as' window, `name` filled in; null = closed without a choice. */
  pickSave(name: string): Promise<string | null>;
  /** This PC's own 'Open' window for .duckyproject files; null = closed without a choice. */
  pickOpen(): Promise<string | null>;
}

export interface MoveDialogProps {
  api: MoveDialogApi;
  /** `<chat>/<project>` to start with. */
  project?: string;
  onClose?(): void;
  pollMs?: number;
}

const KIND: Record<MovePart["kind"], string> = { volume: "Saved data", image: "Image", compose: "Compose file" };

const sizeText = (bytes: number | null) => (bytes == null ? "not measured" : bytes < 1024 * 1024 ? "under 1 MB" : formatSize(bytes / (1024 * 1024)));

/** The rule the backend holds a project's name to. */
export const nameOk = (name: string) => /^[a-z0-9][a-z0-9-]{0,30}$/.test(name);

/** 'Needs again: npm' */
export function needsText(needs: readonly MoveNeed[]): string {
  return `Needs again: ${needs.map((n) => (n.kind === "registry" ? `${n.name} login` : n.name)).join(", ")}`;
}

function Contents({ of }: { of: MoveContents }) {
  const known = of.parts.reduce((sum, p) => sum + (p.bytes ?? 0), 0);
  return (
    <>
      <ul className={styles.lines} aria-label="What is in the file">
        {of.parts.map((p) => (
          <li key={`${p.kind}:${p.name}`}>
            <span aria-hidden="true">·</span>
            <b>{KIND[p.kind]}</b>
            <span className={styles.said}>
              {p.name} · {sizeText(p.bytes)}
            </span>
          </li>
        ))}
      </ul>
      <p className={styles.note}>
        Together {sizeText(known)}
        {of.parts.some((p) => p.bytes == null) ? " and what isn't measured yet" : ""}.
        {of.public_images.length > 0 && ` ${of.public_images.length === 1 ? "1 public image is" : `${of.public_images.length} public images are`} downloaded again on the other PC.`}
      </p>
      <Rest needs={of.needs} leftOut={of.left_out} />
    </>
  );
}

function Rest({ needs, leftOut }: { needs: readonly MoveNeed[]; leftOut: readonly string[] }) {
  return (
    <>
      {needs.length > 0 && (
        <p className={styles.note} data-testid="needs">
          <b>{needsText(needs)}</b>. Passwords, keys and logins are never in the file.
        </p>
      )}
      {leftOut.length > 0 && (
        <ul className={styles.note} aria-label="Not in the file">
          {leftOut.map((line) => (
            <li key={line}>{line}</li>
          ))}
        </ul>
      )}
    </>
  );
}

function Ended({ job }: { job: MoveJob }) {
  const r = job.result ?? {};
  if (job.state === "cancelled") return <p role="status">Cancelled; nothing was kept.</p>;
  if (job.state === "failed") {
    return (
      <p className={styles.message} role="alert">
        {job.error || "It stopped without a reason."}
      </p>
    );
  }
  if (job.action === "export") return <p role="status">Exported to {r.path}.</p>;
  const variables = (r.needs ?? []).some((n) => n.kind === "variable");
  return (
    <div role="status">
      <p>
        {r.name} is here; nothing was started.
        {r.compose && ` Its compose file is ${r.compose} in the chat's sandbox: start it from there.`}
      </p>
      <Rest needs={r.needs ?? []} leftOut={r.left_out ?? []} />
      {variables && r.compose && <p className={styles.note}>Write the values as NAME=value lines in a file named .env beside the compose file.</p>}
      {r.note && <p className={styles.message}>{r.note}</p>}
    </div>
  );
}

export function MoveDialog({ api, project = "", onClose, pollMs = 1000 }: MoveDialogProps) {
  const [mode, setMode] = useState<"export" | "import">("export");
  const [projects, setProjects] = useState<MoveProject[] | null>(null);
  const [chats, setChats] = useState<{ id: string; title?: string }[]>([]);
  const [chosen, setChosen] = useState(project);
  const [preview, setPreview] = useState<MoveContents | null>(null);
  const [file, setFile] = useState("");
  const [inside, setInside] = useState<MoveContents | null>(null);
  const [chat, setChat] = useState("");
  const [name, setName] = useState("");
  const [job, setJob] = useState<MoveJob | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const alive = useRef(true);
  /** The newest look (preview or file): an older answer that comes late is dropped. */
  const look = useRef(0);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  /** One call; a refusal or a throw becomes the error line and answers null. */
  const ask = useCallback(
    async (action: MoveAction, id = "", target = ""): Promise<MoveReply | null> => {
      try {
        const r = await api.move(action, id, target);
        if (!alive.current) return null;
        if (r.ok) return r;
        setError(errorText(r));
      } catch (e) {
        if (alive.current) setError(errorText(e));
      }
      return null;
    },
    [api],
  );

  useEffect(() => {
    void ask("list").then((r) => {
      if (!r) return;
      setProjects(r.projects ?? []);
      setChats(r.chats ?? []);
      setChat((c) => c || r.chats?.[0]?.id || "");
      if (r.job) {
        setMode(r.job.action);
        setJob(r.job);
      }
    });
  }, [ask]);

  useEffect(() => {
    setPreview(null);
    if (!chosen) return;
    const mine = ++look.current;
    setError("");
    void ask("preview", chosen).then((r) => {
      if (r?.project && look.current === mine) setPreview(r.project);
    });
  }, [ask, chosen]);

  const running = job?.state === "running";
  useEffect(() => {
    if (!job || job.state !== "running") return;
    const timer = setTimeout(() => {
      void ask("status", job.id).then((r) => {
        // A failed look ends the follow and says why; the move itself goes on.
        setJob((now) => (now?.id === job.id ? (r?.job ?? null) : now));
      });
    }, pollMs);
    return () => clearTimeout(timer);
  }, [ask, job, pollMs]);

  const begin = async (action: "export" | "import", id: string, target: string) => {
    const r = await ask(action, id, target);
    if (r?.job) setJob(r.job);
  };

  /** `work` with the buttons off, so a second click can't open a second window. */
  const once = async (work: () => Promise<void>) => {
    setBusy(true);
    setError("");
    setJob(null);
    try {
      await work();
    } catch (e) {
      if (alive.current) setError(errorText(e));
    } finally {
      if (alive.current) setBusy(false);
    }
  };

  const exportIt = () =>
    once(async () => {
      if (!preview) return;
      const target = await api.pickSave(`${preview.name}.duckyproject`);
      if (target) await begin("export", chosen, target);
    });

  /** Reads the file for one chat: what is inside, and a name that is free there. */
  const inspect = async (target: string, into: string) => {
    const mine = ++look.current;
    const r = await ask("inspect", into, target);
    if (!r?.project || look.current !== mine) return;
    setInside(r.project);
    setName(r.suggested ?? r.project.name);
  };

  const pick = () =>
    once(async () => {
      const target = await api.pickOpen();
      if (!target) return;
      setFile(target);
      setInside(null);
      await inspect(target, chat);
    });

  const intoChat = (id: string) => {
    setChat(id);
    void once(() => inspect(file, id));
  };

  const importIt = () => once(() => begin("import", `${chat}/${name}`, file));

  const off = busy || running;
  const taken = projects?.some((p) => p.id === `${chat}/${name}`) ?? false;
  const percent = job && job.total > 0 ? Math.min(100, Math.floor((job.done / job.total) * 100)) : null;

  return (
    <div className={styles.shade} onMouseDown={(e) => void (e.target === e.currentTarget && onClose?.())}>
      <div
        role="dialog"
        aria-modal="true"
        aria-label="Move a project"
        className={styles.dialog}
        onKeyDown={(e) => {
          if (e.key === "Escape") onClose?.();
        }}
      >
        <h2 className={styles.title}>Move a project</h2>
        <div className={styles.controls}>
          <span className={styles.modes}>
            {(["export", "import"] as const).map((m) => (
              <button
                key={m}
                type="button"
                autoFocus={m === "export"}
                aria-pressed={mode === m}
                className={mode === m ? styles.on : styles.mode}
                disabled={off}
                onClick={() => {
                  setMode(m);
                  setJob(null);
                  setError("");
                }}
              >
                {m === "export" ? "Export" : "Import"}
              </button>
            ))}
          </span>
          {mode === "export" ? (
            <label className={styles.option}>
              Project
              <select value={chosen} disabled={off} onChange={(e) => setChosen(e.target.value)}>
                <option value="">Choose…</option>
                {(projects ?? []).map((p) => (
                  <option key={p.id} value={p.id}>
                    {p.name} · {p.chat_title || p.chat}
                  </option>
                ))}
              </select>
            </label>
          ) : (
            <button type="button" disabled={off} onClick={() => void pick()}>
              Choose a file…
            </button>
          )}
        </div>

        {mode === "export" && projects?.length === 0 && <p className={styles.note}>No project has saved data or runs yet.</p>}
        {mode === "export" && preview && <Contents of={preview} />}

        {mode === "import" && !file && <p className={styles.note}>Pick a .duckyproject file. You see what is inside before anything is brought in.</p>}
        {mode === "import" && file && <p className={styles.note}>{file}</p>}
        {mode === "import" && inside && (
          <>
            <Contents of={inside} />
            <div className={styles.controls}>
              <label className={styles.option}>
                Chat
                <select value={chat} disabled={off} onChange={(e) => intoChat(e.target.value)}>
                  {chats.map((c) => (
                    <option key={c.id} value={c.id}>
                      {c.title || c.id}
                    </option>
                  ))}
                </select>
              </label>
              <label className={styles.option}>
                New name
                <input value={name} disabled={off} onChange={(e) => setName(e.target.value.trim())} />
              </label>
            </div>
            {chats.length === 0 && <p className={styles.message}>No chat has a sandbox yet. Open one in a chat first; the project goes in there.</p>}
            {!nameOk(name) && <p className={styles.message}>Use 1-31 lowercase letters, digits or -, starting with a letter or digit.</p>}
            {name !== inside.name && !job && <p className={styles.note}>In the file it is named {inside.name}.</p>}
            {taken && !job && <p className={styles.message}>That chat already has a project named {name}; choose another name.</p>}
          </>
        )}

        {job && running && (
          <div role="status" className={styles.line}>
            <progress aria-label={job.action === "export" ? "Exporting" : "Importing"} max={100} value={percent ?? undefined} />
            <span>
              {job.step || "Starting"}
              {percent != null && ` · ${percent}%`}
            </span>
            <button type="button" onClick={() => void ask("cancel", job.id)}>
              Cancel
            </button>
          </div>
        )}
        {job && !running && <Ended job={job} />}
        {error && (
          <p className={styles.message} role="alert">
            {error}
          </p>
        )}

        <div className={styles.foot}>
          {onClose && (
            <button type="button" className={styles.ghost} onClick={onClose}>
              Close
            </button>
          )}
          {mode === "export" ? (
            <button type="button" disabled={off || !preview} onClick={() => void exportIt()}>
              Export to a file…
            </button>
          ) : (
            <button type="button" disabled={off || !inside || !chat || !nameOk(name) || taken} onClick={() => void importIt()}>
              Import project
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

export default MoveDialog;

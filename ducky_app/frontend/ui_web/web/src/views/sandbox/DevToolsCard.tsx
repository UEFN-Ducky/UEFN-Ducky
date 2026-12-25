// The person's own tools: a sandbox's folder in their editor, the editor inside a Linux
// sandbox over SSH, and `docker` or test libraries on Ducky's engine (off until turned on).
import { useCallback, useEffect, useRef, useState } from "react";
import type { SandboxAnswer } from "../../types/panel";
import { copyText } from "../../utils/copyText";
import styles from "./VolumesPage.module.css";

export interface EngineDoor {
  on: boolean;
  /** Opened again at every start of Ducky. */
  keep: boolean;
  address: string;
  /** `NAME=value` lines a tool needs. */
  env: string[];
  example: string;
}

export interface EditorDoor {
  /** The editors found on this PC. */
  editors: { id: string; name: string }[];
  /** The sandbox's work folder. */
  path: string;
  /** Null: this sandbox is no Linux box, so an editor can't work inside it. */
  ssh: { host: string; added: boolean; block: string; file: string; note?: string } | null;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts (`toolsApi`). */
export interface DevToolsCardApi {
  /** `sandbox_engine_door`: `status`, `on`, `keep`, `off`. */
  engineDoor(action: string): Promise<SandboxAnswer<EngineDoor>>;
  /** `sandbox_ssh_door`: `status`, `open:<editor>`, `folder`, `add`, `remove`. */
  sshDoor(action: string, chatId?: string): Promise<SandboxAnswer<EditorDoor>>;
}

export interface DevToolsCardProps {
  api: DevToolsCardApi;
  /** The sandbox's chat; without one only the engine part shows. */
  chatId?: string;
  /** A container's row: its files stay in Ducky's own editor. */
  container?: boolean;
  copy?: (text: string) => Promise<unknown>;
}

const NOTE_SEEN = "ducky.sandbox.editorNoteSeen";

function noteSeen(): boolean {
  try {
    return localStorage.getItem(NOTE_SEEN) === "1";
  } catch {
    return false;
  }
}

function rememberNote() {
  try {
    localStorage.setItem(NOTE_SEEN, "1");
  } catch {
    // No storage: the note shows again.
  }
}

const said = (e: unknown) => String((e as Error)?.message ?? e);

export default function DevToolsCard({ api, chatId = "", container = false, copy = copyText }: DevToolsCardProps) {
  const [editor, setEditor] = useState<EditorDoor | null>(null);
  const [engine, setEngine] = useState<EngineDoor | null>(null);
  const [asking, setAsking] = useState<"" | "engine" | "ssh">("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  /** The card itself couldn't be read: its error offers Retry. */
  const [unread, setUnread] = useState(false);
  const [again, setAgain] = useState(0);
  const [copied, setCopied] = useState("");
  const [note, setNote] = useState(() => !noteSeen());
  // The newest look wins: an answer for the sandbox shown before is dropped.
  const latest = useRef(0);
  const inSandbox = !!chatId && !container;

  useEffect(() => {
    const mine = ++latest.current;
    setEditor(null);
    setAsking("");
    setError("");
    setUnread(false);
    setCopied("");
    const failed = (why: string) => {
      setError(why);
      setUnread(true);
    };
    const show = async <T,>(call: Promise<SandboxAnswer<T>>, set: (value: T) => void) => {
      try {
        const answer = await call;
        if (mine !== latest.current) return;
        if (answer.ok) set(answer);
        // A part this Ducky or this PC doesn't have is left out, not an error.
        else if (answer.code !== "unsupported") failed(answer.error);
      } catch (e) {
        if (mine === latest.current) failed(said(e));
      }
    };
    void show(api.engineDoor("status"), setEngine);
    if (inSandbox) void show(api.sshDoor("status", chatId), setEditor);
    return () => void latest.current++;
  }, [api, chatId, inSandbox, again]);

  const run = useCallback(async <T,>(call: () => Promise<SandboxAnswer<T>>, done: (value: T) => void) => {
    const mine = latest.current;
    setBusy(true);
    setAsking("");
    setError("");
    try {
      const answer = await call();
      if (mine !== latest.current) return;
      if (answer.ok) done(answer);
      else setError(answer.fix ? `${answer.error} ${answer.fix}` : answer.error);
    } catch (e) {
      if (mine === latest.current) setError(said(e));
    } finally {
      setBusy(false);
    }
  }, []);

  function open(action: string) {
    void run(() => api.sshDoor(action, chatId), () => {
      if (action === "folder") return;
      rememberNote();
      setNote(false);
    });
  }

  async function copyIt(text: string, what: string) {
    try {
      setCopied((await copy(text)) === false ? "" : what);
    } catch (e) {
      setError(said(e));
    }
  }

  const ssh = editor?.ssh ?? null;

  return (
    <article className={styles.card} aria-label="Your own tools">
      <header className={styles.head}>
        <span className={styles.name}>Your own tools</span>
        {engine && (
          <span className={styles.badge} data-testid="engine-state">
            Engine {engine.on ? (engine.keep ? "open, kept on" : "open") : "closed"}
          </span>
        )}
      </header>

      {container && <p className={styles.muted}>A container&apos;s files open in Ducky&apos;s own editor, under Files.</p>}

      {inSandbox && editor && (
        <section aria-label="Editor">
          <div className={styles.actions}>
            {editor.editors.map((e) => (
              <button key={e.id} type="button" disabled={busy} onClick={() => open(`open:${e.id}`)}>
                Open in {e.name}
              </button>
            ))}
            <button type="button" disabled={busy} onClick={() => open("folder")}>
              Show in the file manager
            </button>
            <button type="button" onClick={() => void copyIt(editor.path, "path")}>
              {copied === "path" ? "Copied" : "Copy the path"}
            </button>
          </div>
          {note && editor.editors.length > 0 && (
            <p className={styles.muted} data-testid="editor-note">
              Your editor runs on this PC, outside the sandbox. An opened folder can bring tasks of its own: trust it in the editor only if you
              trust what is in it.
            </p>
          )}
        </section>
      )}

      {inSandbox && ssh && (
        <section aria-label="Editor inside the sandbox">
          <p className={styles.muted}>
            {ssh.added ? (
              <>
                In VS Code or Cursor choose &apos;Connect to Host&apos; and pick <code>{ssh.host}</code>. Terminals and extensions then run inside
                the sandbox.
              </>
            ) : (
              "VS Code and Cursor can also work inside this sandbox, with their terminals and extensions in it."
            )}{" "}
            {ssh.note}
          </p>
          <div className={styles.actions}>
            {ssh.added ? (
              <>
                <button type="button" onClick={() => void copyIt(ssh.host, "host")}>
                  {copied === "host" ? "Copied" : "Copy the name"}
                </button>
                <button type="button" disabled={busy} onClick={() => void run(() => api.sshDoor("remove", chatId), setEditor)}>
                  Remove from SSH settings
                </button>
              </>
            ) : (
              <button type="button" disabled={busy} onClick={() => setAsking("ssh")}>
                Set up SSH…
              </button>
            )}
          </div>
          {asking === "ssh" && (
            <div role="alertdialog" aria-label="Add this to your SSH settings?" className={styles.danger}>
              <p>These lines are added to {ssh.file}. Nothing else in it changes, and Remove takes them out again.</p>
              <pre data-testid="ssh-block">{ssh.block}</pre>
              <div className={styles.actions}>
                <button type="button" onClick={() => void run(() => api.sshDoor("add", chatId), setEditor)}>
                  Add
                </button>
                <button type="button" autoFocus onClick={() => setAsking("")}>
                  Cancel
                </button>
              </div>
            </div>
          )}
        </section>
      )}

      {engine && (
        <section aria-label="Ducky's engine">
          <p className={styles.muted}>
            <code>docker</code> commands, editors and test libraries on this PC can use Ducky&apos;s engine.{" "}
            {engine.on && "What they make shows as rows of 'from-your-tools'."}
          </p>
          <div className={styles.actions}>
            <label>
              <input
                type="checkbox"
                role="switch"
                checked={engine.on}
                disabled={busy || asking === "engine"}
                onChange={() => (engine.on ? void run(() => api.engineDoor("off"), setEngine) : setAsking("engine"))}
              />{" "}
              Let my own tools use the engine
            </label>
            {engine.on && (
              <label>
                <input
                  type="checkbox"
                  checked={engine.keep}
                  disabled={busy}
                  onChange={() => void run(() => api.engineDoor(engine.keep ? "on" : "keep"), setEngine)}
                />{" "}
                Also after a restart
              </label>
            )}
          </div>
          {asking === "engine" && (
            <div role="alertdialog" aria-label="Let your own tools use the engine?" className={styles.danger}>
              <p>
                Every program you run on this PC can then make containers in Ducky&apos;s Linux VM. Ducky checks each request: no privileged
                containers, no host network, only sandbox folders. Programs inside a sandbox can&apos;t reach it.
              </p>
              <div className={styles.actions}>
                <button type="button" onClick={() => void run(() => api.engineDoor("on"), setEngine)}>
                  Turn on
                </button>
                <button type="button" autoFocus onClick={() => setAsking("")}>
                  Cancel
                </button>
              </div>
            </div>
          )}
          {engine.on && (
            <>
              <pre data-testid="engine-env">{engine.env.join("\n")}</pre>
              <div className={styles.actions}>
                <button type="button" onClick={() => void copyIt(engine.env.join("\n"), "env")}>
                  {copied === "env" ? "Copied" : "Copy the settings"}
                </button>
                <button type="button" onClick={() => void copyIt(engine.example, "example")}>
                  {copied === "example" ? "Copied" : "Copy an example"}
                </button>
              </div>
            </>
          )}
        </section>
      )}
      {error && (
        <p role="alert">
          {error}
          {unread && (
            <>
              {" "}
              <button type="button" onClick={() => setAgain((n) => n + 1)}>
                Retry
              </button>
            </>
          )}
        </p>
      )}
    </article>
  );
}

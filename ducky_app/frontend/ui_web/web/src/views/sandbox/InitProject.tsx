// Starter container files for a project that has none: pick the project, answer three
// questions, read the three files, then write the ones that are missing.
import { useEffect, useRef, useState } from "react";
import { errorText } from "./EngineBar";
import styles from "./ComposeProject.module.css";

export interface InitProjectFound {
  /** From the sandbox's folder, like `work/app`. */
  folder: string;
  label: string;
  /** "" when the project doesn't say how it starts. */
  start: string;
  port: number;
  database: string;
  /** Container files it has already; they stay. */
  existing: string[];
}

export interface InitProjectChoices {
  folder: string;
  /** "" = the project's own, for the chosen port. */
  start: string;
  port: number;
  database: string;
  /** The preview's, so that what was read is what is written. */
  token?: string;
}

export interface InitProjectPreview {
  files: { name: string; text: string; exists: boolean }[];
  notes: string[];
  token: string;
}

/** The calls this component makes (`sandbox_init_project`); its adapter stands in sandboxApi.ts.
 *  A refusal rejects with its sentence. */
export interface InitProjectApi {
  look(): Promise<{ projects: InitProjectFound[]; databases: string[] }>;
  preview(choices: InitProjectChoices): Promise<InitProjectPreview>;
  write(choices: InitProjectChoices): Promise<{ written: string[]; kept: string[] }>;
}

const DATABASE_NAMES: Record<string, string> = { none: "None", postgres: "PostgreSQL", mysql: "MySQL", redis: "Redis", mongodb: "MongoDB" };

export default function InitProject({ api }: { api: InitProjectApi }) {
  const [projects, setProjects] = useState<InitProjectFound[] | null>(null);
  const [databases, setDatabases] = useState<string[]>([]);
  const [folder, setFolder] = useState("");
  const [start, setStart] = useState("");
  const [port, setPort] = useState("");
  const [database, setDatabase] = useState("none");
  const [preview, setPreview] = useState<InitProjectPreview | null>(null);
  const [done, setDone] = useState<{ written: string[]; kept: string[] } | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  // Counts every change of the answers: a preview that comes back late is dropped.
  const asked = useRef(0);

  const project = projects?.find((p) => p.folder === folder);

  /** The answers changed: the files shown no longer belong to them. */
  const changed = () => {
    asked.current += 1;
    setPreview(null);
    setDone(null);
    setError("");
  };
  const choose = (p: InitProjectFound) => {
    changed();
    setFolder(p.folder);
    setStart(p.start);
    setPort(String(p.port));
    setDatabase(p.database);
  };

  useEffect(() => {
    let gone = false;
    api.look().then(
      (found) => {
        if (gone) return;
        setProjects(found.projects);
        setDatabases(found.databases);
        if (found.projects[0]) choose(found.projects[0]);
      },
      (e) => {
        if (gone) return;
        setProjects([]);
        setError(errorText(e));
      },
    );
    return () => {
      gone = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps -- `choose` only sets state
  }, [api]);

  const choices = (): InitProjectChoices => ({
    folder,
    // Untouched: the backend writes the project's own command for the chosen port.
    start: start.trim() === project?.start ? "" : start.trim(),
    port: Number(port),
    database,
  });

  const show = async () => {
    changed();
    const mine = asked.current;
    setBusy(true);
    try {
      const got = await api.preview(choices());
      if (asked.current === mine) setPreview(got);
    } catch (e) {
      if (asked.current === mine) setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const write = async () => {
    if (!preview) return;
    setBusy(true);
    setError("");
    try {
      setDone(await api.write({ ...choices(), token: preview.token }));
    } catch (e) {
      setError(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const portOk = /^\d+$/.test(port) && Number(port) >= 1024 && Number(port) <= 65535;
  const missing = preview?.files.filter((f) => !f.exists).length ?? 0;

  return (
    <section aria-label="Starter files" className={styles.section}>
      <h3>Starter files</h3>
      <p className={styles.note}>Writes a Dockerfile, an ignore file and a Compose file for a project that has none.</p>

      {projects === null && <p className={styles.note}>Looking for projects…</p>}
      {projects?.length === 0 && !error && (
        <p className={styles.note}>No project found in this sandbox. Ducky knows Node, Python, Go, Rust, Java, .NET, PHP and a site with an index.html.</p>
      )}

      {project && (
        <>
          <label className={styles.row}>
            Project{" "}
            <select value={folder} disabled={busy} onChange={(e) => choose(projects!.find((p) => p.folder === e.target.value)!)}>
              {projects!.map((p) => (
                <option key={p.folder} value={p.folder}>
                  {p.folder} ({p.label})
                </option>
              ))}
            </select>
          </label>
          {project.existing.length > 0 && (
            <div className={styles.controls}>
              {project.existing.map((name) => (
                <span key={name} className="sandbox-tab__chip">
                  {name} stays
                </span>
              ))}
            </div>
          )}
          <label className={styles.row}>
            Start command{" "}
            <input
              value={start}
              disabled={busy}
              spellCheck={false}
              placeholder="node server.js"
              onChange={(e) => {
                changed();
                setStart(e.target.value);
              }}
            />
          </label>
          <label className={styles.row}>
            Port{" "}
            <input
              value={port}
              disabled={busy}
              inputMode="numeric"
              aria-invalid={!portOk}
              onChange={(e) => {
                changed();
                setPort(e.target.value.trim());
              }}
            />
          </label>
          {!portOk && <p className={styles.warn}>The port is a number from 1024 to 65535.</p>}
          <label className={styles.row}>
            Database{" "}
            <select
              value={database}
              disabled={busy}
              onChange={(e) => {
                changed();
                setDatabase(e.target.value);
              }}
            >
              {databases.map((d) => (
                <option key={d} value={d}>
                  {DATABASE_NAMES[d] ?? d}
                </option>
              ))}
            </select>
          </label>
          <div className={styles.controls}>
            <button type="button" disabled={busy || !portOk || !start.trim()} onClick={() => void show()}>
              Show the files
            </button>
          </div>
        </>
      )}

      {preview && (
        <>
          {preview.files.map((f) => (
            <details key={f.name} open={!f.exists}>
              <summary>
                <code>{f.name}</code>{" "}
                <span className={f.exists ? "sandbox-tab__chip" : "sandbox-tab__chip is-running"}>{f.exists ? "yours stays" : "new"}</span>
              </summary>
              <pre>{f.text}</pre>
            </details>
          ))}
          {preview.notes.map((note) => (
            <p key={note} className={styles.note}>
              {note}
            </p>
          ))}
          {!done && (
            <div className={styles.controls}>
              <button type="button" disabled={busy || missing === 0} onClick={() => void write()}>
                {missing === 0 ? "Nothing to write" : `Write ${missing} ${missing === 1 ? "file" : "files"}`}
              </button>
            </div>
          )}
        </>
      )}

      {done && (
        <p role="status">
          {done.written.length ? `Written in ${folder}: ${done.written.join(", ")}.` : "Nothing was written."}
          {done.kept.length ? ` Left as they were: ${done.kept.join(", ")}.` : ""}
        </p>
      )}
      {error && (
        <p role="alert" className={styles.error}>
          {error}
        </p>
      )}
    </section>
  );
}

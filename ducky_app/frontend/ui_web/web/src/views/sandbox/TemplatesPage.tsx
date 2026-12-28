// Templates: a sandbox saved with its tools, to start new ones from, and four recipes that set
// themselves up. A recipe is a `ducky-sandbox.yaml` (sandbox/kit.rs), not a shipped image.
import { useCallback, useEffect, useState } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./VolumesPage.module.css";

export interface SandboxTemplate {
  id: string;
  name: string;
  note: string;
  runtimes: string[];
  size_bytes: number;
  /** It holds a Linux box, not only folders. */
  box: boolean;
  imported: boolean;
  /** Why a part is missing; "" = whole. */
  problem: string;
  /** Why it can't be used on this PC; "" = it can. */
  runs_here: string;
  used_by: { chat: string; title: string }[];
}

export interface TemplateCheck {
  size_bytes: number;
  /** Look like keys and are left out by themselves. */
  keys_left_out: string[];
  /** Look like keys inside the Linux box: they go in only with a yes. */
  keys_in_box: string[];
  /** The project's own files. */
  checkouts_left_out: string[];
  not_in_it: string;
}

export interface TemplateSave {
  name: string;
  note: string;
  folders: string[];
  accept: string[];
  replace: boolean;
}

export interface Recipe {
  id: string;
  name: string;
  tools: string;
  about: string;
  /** The text of its ducky-sandbox.yaml. */
  kit: string;
  files?: Record<string, string>;
}

type Done = SandboxAnswer<object>;

/** The calls this component makes; its adapter stands in sandboxApi.ts, bound to the chat and its
 * project. `save`, `use`, `exportTo`, `importFrom` and `recipe` answer a tab job: the adapter
 * follows it (`followTabJob`, up to an hour) and answers how it ended. */
export interface TemplatesPageApi {
  /** `sandbox_templates("list", {project})`. */
  list(): Promise<SandboxAnswer<{ templates: SandboxTemplate[]; default: string | null }>>;
  /** `("check", {folders}, chat)`: what a save would take. */
  check(folders: string[]): Promise<SandboxAnswer<TemplateCheck>>;
  /** `("save", {...ask, project}, chat)`. */
  save(ask: TemplateSave): Promise<Done>;
  /** `("use", {name, again, project}, chat)`. */
  use(name: string, again: boolean): Promise<Done>;
  /** `("default", {project, name})`; "" = none. */
  setDefault(name: string): Promise<Done>;
  /** `("export", {name, file})`. */
  exportTo(name: string, file: string): Promise<Done>;
  /** `("import", {file})`. */
  importFrom(file: string): Promise<Done>;
  /** `("delete", {name})`. */
  remove(name: string): Promise<Done>;
  /** `sandbox_kit("recipe", {kit, files, project}, chat)`. */
  recipe(recipe: Recipe): Promise<Done>;
  /** The PC's own file dialogs; null = cancelled. */
  pickSave(suggested: string): Promise<string | null>;
  pickOpen(): Promise<string | null>;
}

export const RECIPES: Recipe[] = [
  {
    id: "web-app",
    name: "Web app",
    tools: "Node 24, Vite and React",
    about: "A page that reloads while the agent works on it.",
    kit: `version: 1
runtimes: { node: "24" }
ports: [5173]
allow_setup: [registry.npmjs.org]
note: Vite and React are installed. Write index.html and src/, then start it with npx vite.
setup:
  - npm init -y
  - npm install vite react react-dom @vitejs/plugin-react
`,
  },
  {
    id: "python-data",
    name: "Python data",
    tools: "Python, pandas and Matplotlib",
    about: "Read a table, work on it, draw a chart.",
    kit: `version: 1
runtimes: [python]
allow_setup: [pypi.org, files.pythonhosted.org]
note: The packages are in work/.packages. Set PYTHONPATH to that folder before you run a script.
setup:
  - python -m pip install --target .packages pandas matplotlib
`,
  },
  {
    id: "api-db",
    name: "API with a database",
    tools: "Node 24 and Postgres 17",
    about: "A server and a database that keeps its data.",
    kit: `version: 1
runtimes: { node: "24" }
stack: compose.yaml
allow_setup: [registry.npmjs.org]
env: [DATABASE_URL]
note: Fastify and pg are installed. Start the database with sandbox_stack_up from compose.yaml. It has no password, since only this sandbox reaches it.
setup:
  - npm init -y
  - npm install fastify pg
`,
    files: {
      "compose.yaml": `services:
  db:
    image: docker.io/library/postgres:17
    environment:
      POSTGRES_HOST_AUTH_METHOD: trust
    volumes:
      - data:/var/lib/postgresql/data
volumes:
  data:
`,
    },
  },
  {
    id: "browser-tests",
    name: "Browser tests",
    tools: "Node 24, Playwright and Chromium",
    about: "Open pages and press buttons, without a window on your screen.",
    kit: `version: 1
runtimes: { node: "24" }
allow_setup: [registry.npmjs.org, cdn.playwright.dev, playwright.download.prss.microsoft.com]
note: Playwright and its Chromium are installed. Run the tests with npx playwright test.
setup:
  - npm init -y
  - npm install --save-dev @playwright/test
  - npx playwright install chromium
`,
  },
];

const FOLDERS: [string, string][] = [
  ["home", "Tools and settings (home)"],
  ["work", "Work folder, without projects"],
  ["downloads", "Downloads"],
  ["appdata", "Program data"],
];

const TOOL_NAMES: Record<string, string> = { node: "Node", python: "Python", rust: "Rust", go: "Go", dotnet: ".NET" };

export function size(bytes: number): string {
  const mb = bytes / (1024 * 1024);
  if (mb >= 1024) return `${(mb / 1024).toFixed(1)} GB`;
  return mb >= 1 || bytes === 0 ? `${Math.round(mb)} MB` : "under 1 MB";
}

/** 'Node, Python · Linux box · 1.1 GB'. */
export function templateLine(t: SandboxTemplate): string {
  const tools = t.runtimes.map((r) => TOOL_NAMES[r] ?? r).join(", ");
  return [tools, t.box && "Linux box", size(t.size_bytes)].filter(Boolean).join(" · ");
}

const said = (e: unknown) => (e instanceof Error ? e.message : String(e));

interface Props {
  api: TemplatesPageApi;
  /** The page was opened from a chat: it has a sandbox to save, or to start. */
  hasChat?: boolean;
  /** A project is open: it can have a default template. */
  hasProject?: boolean;
}

export default function TemplatesPage({ api, hasChat = true, hasProject = true }: Props) {
  const { confirm } = useConfirmModal();
  const [templates, setTemplates] = useState<SandboxTemplate[] | null>(null);
  const [standard, setStandard] = useState("");
  /** What runs now, in words; "" = nothing. */
  const [busy, setBusy] = useState("");
  const [note, setNote] = useState("");
  const [error, setError] = useState("");

  const load = useCallback(async () => {
    try {
      const r = await api.list();
      if (r.ok) {
        setTemplates(r.templates);
        setStandard(r.default ?? "");
      } else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
    } catch (e) {
      setError(said(e));
    }
  }, [api]);

  useEffect(() => {
    setTemplates(null);
    setError("");
    void load();
  }, [load]);

  /** One click's call. Answers what came back, so a caller can ask once more. */
  async function act(doing: string, done: string, call: () => Promise<Done>, quiet: string[] = []): Promise<Done | null> {
    setBusy(doing);
    setNote("");
    setError("");
    try {
      const r = await call();
      if (r.ok) {
        setNote(done);
        await load();
      } else if (!quiet.includes(r.code ?? "")) setError(r.fix ? `${r.error} ${r.fix}` : r.error);
      return r;
    } catch (e) {
      setError(said(e));
      return null;
    } finally {
      setBusy("");
    }
  }

  async function use(t: SandboxTemplate) {
    const start = (again: boolean) => act(`Starting from ${t.name}…`, `This sandbox started from ${t.name}.`, () => api.use(t.name, again), again ? [] : ["confirm"]);
    const r = await start(false);
    if (!r || r.ok || r.code !== "confirm") return;
    const yes = await confirm({
      title: `Start this sandbox again from ${t.name}?`,
      message: "It gets a new Linux box. What was installed inside the old one is lost; the files in its work folder stay.",
      confirmLabel: "Start again",
      danger: true,
    });
    if (yes === true) await start(true);
  }

  async function remove(t: SandboxTemplate) {
    const yes = await confirm({ title: `Delete ${t.name}?`, message: `${size(t.size_bytes)} are freed. This can't be undone.`, confirmLabel: "Delete template", danger: true });
    if (yes === true) await act(`Deleting ${t.name}…`, `${t.name} is deleted.`, () => api.remove(t.name));
  }

  async function exportIt(t: SandboxTemplate) {
    const file = await api.pickSave(`${t.name}.ducky-template`);
    if (file) await act(`Exporting ${t.name}…`, `${t.name} is saved as ${file}.`, () => api.exportTo(t.name, file));
  }

  async function importOne() {
    const file = await api.pickOpen();
    if (!file) return;
    const yes = await confirm({
      title: "Import this template?",
      message: "It holds programs somebody else chose. They run inside a sandbox only, and nothing starts now.",
      confirmLabel: "Import",
    });
    if (yes === true) await act("Importing…", "The template is imported.", () => api.importFrom(file));
  }

  async function startRecipe(r: Recipe) {
    const yes = await confirm({
      title: `Set up ${r.name}?`,
      message: `This chat's sandbox gets ${r.tools}. It downloads them from the internet and runs the set-up inside the sandbox.`,
      confirmLabel: "Set up",
    });
    if (yes === true) await act(`Setting up ${r.name}…`, `${r.name} is ready in this chat's sandbox.`, () => api.recipe(r));
  }

  return (
    <div className={styles.page}>
      <section aria-label="Templates">
        <h3>Templates</h3>
        <p className={styles.muted}>A sandbox saved with its tools. A new chat starts from it without installing them again.</p>
        {!templates && !error && <p className={styles.muted}>Loading templates…</p>}
        {templates?.length === 0 && <p className={styles.muted}>No template is saved yet. Save this sandbox, or start with a recipe below.</p>}
        {templates?.map((t) => (
          <article key={t.id} className={styles.card} aria-label={`Template ${t.name}`}>
            <header className={styles.head}>
              <span className={styles.name}>{t.name}</span>
              {t.imported && <span className={styles.badge}>Imported</span>}
              {standard.toLowerCase() === t.name.toLowerCase() && <span className={styles.badge}>Default for this project</span>}
            </header>
            <div className={styles.muted}>{templateLine(t)}</div>
            {t.note && <div>{t.note}</div>}
            <div className={styles.muted}>{t.used_by.length > 0 ? `Used by ${t.used_by.map((c) => c.title || "a chat without a name").join(", ")}` : "Not used by a chat"}</div>
            {t.problem && <p className={styles.warn}>{t.problem}</p>}
            {t.runs_here && <p className={styles.warn}>{t.runs_here}</p>}
            <div className={styles.actions}>
              {hasChat && (
                <button type="button" disabled={!!busy || !!t.runs_here} aria-label={`Use ${t.name}`} onClick={() => void use(t)}>Use in this chat</button>
              )}
              {hasProject && (
                <button
                  type="button"
                  disabled={!!busy || !!t.runs_here}
                  aria-label={standard === t.name ? `Stop using ${t.name} as default` : `Make ${t.name} the default`}
                  onClick={() => void act("Saving…", standard === t.name ? "New chats of this project start empty again." : `New chats of this project start from ${t.name}.`, () => api.setDefault(standard === t.name ? "" : t.name))}
                >
                  {standard === t.name ? "Not the default" : "Make default"}
                </button>
              )}
              <button type="button" disabled={!!busy} aria-label={`Export ${t.name}`} onClick={() => void exportIt(t)}>Export</button>
              <button
                type="button"
                disabled={!!busy || t.used_by.length > 0}
                title={t.used_by.length > 0 ? "Its chats need it. Clear their sandboxes first." : undefined}
                aria-label={`Delete ${t.name}`}
                onClick={() => void remove(t)}
              >
                Delete
              </button>
            </div>
          </article>
        ))}
        <div className={styles.actions}>
          <button type="button" disabled={!!busy} onClick={() => void importOne()}>Import a template</button>
        </div>
      </section>

      {hasChat && <SaveForm api={api} taken={templates ?? []} busy={!!busy} save={(ask) => act(`Saving ${ask.name}…`, `${ask.name} is saved.`, () => api.save(ask))} />}

      <section aria-label="Recipes">
        <h3>Recipes</h3>
        <p className={styles.muted}>Four ways to begin. Each one sets itself up in this chat&apos;s sandbox; save it as a template afterwards.</p>
        {RECIPES.map((r) => (
          <article key={r.id} className={styles.card} aria-label={`Recipe ${r.name}`}>
            <header className={styles.head}>
              <span className={styles.name}>{r.name}</span>
              <span className={styles.muted}>{r.tools}</span>
            </header>
            <div>{r.about}</div>
            <div className={styles.actions}>
              <button type="button" disabled={!!busy || !hasChat} title={hasChat ? undefined : "Open the Sandbox tab from a chat."} aria-label={`Set up ${r.name}`} onClick={() => void startRecipe(r)}>
                Set up in this chat
              </button>
            </div>
          </article>
        ))}
      </section>

      {busy && <p role="status" className={styles.muted}>{busy}</p>}
      {!busy && note && <p role="status" className={styles.muted}>{note}</p>}
      {error && <p role="alert" className={styles.warn}>{error}</p>}
    </div>
  );
}

interface SaveProps {
  api: TemplatesPageApi;
  taken: SandboxTemplate[];
  busy: boolean;
  save: (ask: TemplateSave) => Promise<Done | null>;
}

/** Look first, then save: what stays out and what looks like a key stands there before the click. */
function SaveForm({ api, taken, busy, save }: SaveProps) {
  const [name, setName] = useState("");
  const [note, setNote] = useState("");
  const [folders, setFolders] = useState<string[]>(["home"]);
  const [seen, setSeen] = useState<TemplateCheck | null>(null);
  const [accept, setAccept] = useState<string[]>([]);
  const [looking, setLooking] = useState(false);
  const [error, setError] = useState("");

  async function look() {
    setLooking(true);
    setError("");
    setAccept([]);
    try {
      const r = await api.check(folders);
      if (r.ok) setSeen(r);
      else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
    } catch (e) {
      setError(said(e));
    } finally {
      setLooking(false);
    }
  }

  const toggle = (list: string[], one: string) => (list.includes(one) ? list.filter((x) => x !== one) : [...list, one]);
  const replace = taken.some((t) => t.name.toLowerCase() === name.trim().toLowerCase());
  const open = seen?.keys_in_box.filter((k) => !accept.includes(k)) ?? [];

  return (
    <section aria-label="Save this sandbox">
      <h3>Save this sandbox</h3>
      <p className={styles.muted}>This also works when the sandbox no longer starts, to get its files back.</p>
      <div className={styles.card}>
        <div className={styles.actions}>
          {FOLDERS.map(([id, label]) => (
            <label key={id}>
              <input
                type="checkbox"
                checked={folders.includes(id)}
                disabled={busy || looking}
                onChange={() => {
                  // Another choice is another look.
                  setFolders(toggle(folders, id));
                  setSeen(null);
                }}
              />{" "}
              {label}
            </label>
          ))}
          <button type="button" disabled={busy || looking} onClick={() => void look()}>{looking ? "Looking…" : "Look what it would hold"}</button>
        </div>
        {seen && (
          <form
            onSubmit={(e) => {
              e.preventDefault();
              void save({ name: name.trim(), note: note.trim(), folders, accept, replace }).then((r) => {
                if (r?.ok) {
                  setSeen(null);
                  setName("");
                  setNote("");
                } else if (r && r.code === "confirm") void look();
              });
            }}
          >
            <p>{size(seen.size_bytes)} of files. {seen.not_in_it}</p>
            {seen.keys_left_out.length > 0 && <p className={styles.warn}>Left out, they look like keys: {seen.keys_left_out.join(", ")}</p>}
            {seen.checkouts_left_out.length > 0 && <p className={styles.muted}>Left out, they are projects: {seen.checkouts_left_out.join(", ")}</p>}
            {seen.keys_in_box.length > 0 && (
              <fieldset>
                <legend className={styles.warn}>These look like keys and would be in the template</legend>
                {seen.keys_in_box.map((k) => (
                  <div key={k}>
                    <label>
                      <input type="checkbox" checked={accept.includes(k)} onChange={() => setAccept(toggle(accept, k))} /> Save it anyway: {k}
                    </label>
                  </div>
                ))}
              </fieldset>
            )}
            <div className={styles.actions}>
              <label>
                Name <input value={name} maxLength={40} placeholder="web-tools" onChange={(e) => setName(e.target.value)} />
              </label>
              <label>
                Note <input value={note} maxLength={300} onChange={(e) => setNote(e.target.value)} />
              </label>
              <button type="submit" disabled={busy || !name.trim() || open.length > 0}>{replace ? "Replace template" : "Save template"}</button>
            </div>
            {replace && <p className={styles.muted}>Chats that started from the old one keep it.</p>}
          </form>
        )}
        {error && <p role="alert" className={styles.warn}>{error}</p>}
      </div>
    </section>
  );
}

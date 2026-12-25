// Where one project's sandbox connects to: each address with its rule, Allow and Block on the
// line itself, the saved keys with the addresses they may go to (never a value), and the one
// extra folder it may read.
import { useCallback, useEffect, useState, type FormEvent } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./VolumesPage.module.css";

export interface SandboxConnection {
  address: string;
  port: number;
  verdict: "allowed" | "blocked";
  /** "blocked by you", "allowed by *.npmjs.org", "key OPENAI_API_KEY". */
  rule: string;
  count: number;
  /** Unix seconds. */
  first: number;
  last: number;
}

/** `unseen`: what this PC can't tell, one sentence each. */
export type ConnectionsAnswer = SandboxAnswer<{ items: SandboxConnection[]; next_cursor: string; total: number; unseen: string[] }>;
export type WouldAnswer = SandboxAnswer<{ address: string; allowed: boolean; why: string }>;

export interface SandboxKey {
  id: string;
  name: string;
  hosts: string[];
  header: string;
  read_only: boolean;
  hidden: boolean;
  /** The sandbox file that asked; "" = made here. */
  from: string;
  allowed: boolean;
  /** The mark of what is shown: an Allow counts only for exactly this. */
  seen: string;
}

export interface NewSandboxKey {
  name: string;
  value: string;
  hosts: string[];
  header: string;
  read_only: boolean;
}

/** `gate` off: hidden keys come later, and sandboxes start without the ones saved here. */
export type KeysAnswer = SandboxAnswer<{ keys: SandboxKey[]; gate: boolean; masking: string }>;

export interface ExtraFolder {
  path: string;
  /** Where programs find it: `/extra/assets`. */
  guest: string;
  links_out: number;
  /** Why it is not opened right now. */
  problem: string | null;
}

export type ExtraFolderAnswer = SandboxAnswer<{ folder: ExtraFolder | null; limit: string; note?: string }>;

/** The calls this component makes; its adapter stands in sandboxApi.ts. It is bound to the
 * row's chat. */
export interface ConnectionsCardApi {
  /** `sandbox_connections(chat_id, cursor)` */
  list(cursor?: string): Promise<ConnectionsAnswer>;
  /** `sandbox_connections(chat_id, check=address)`: answered from the rules, nothing connects. */
  would(address: string): Promise<WouldAnswer>;
  /** `sandbox_net_rules`: puts the name on the project's allow or block list. */
  setRule(address: string, rule: "allow" | "block"): Promise<SandboxAnswer<object>>;
  /** `sandbox_keys(action, args, chat_id)` */
  keys(): Promise<KeysAnswer>;
  saveKey(key: NewSandboxKey): Promise<KeysAnswer>;
  allowKey(id: string, seen: string, value: string): Promise<KeysAnswer>;
  removeKey(id: string): Promise<KeysAnswer>;
  /** `sandbox_extra_folders(action, folder, chat_id)` */
  folder(): Promise<ExtraFolderAnswer>;
  /** The PC's own folder dialog; null = cancelled. */
  pickFolder(): Promise<string | null>;
  allowFolder(path: string): Promise<ExtraFolderAnswer>;
  takeBackFolder(): Promise<ExtraFolderAnswer>;
}

type Filter = "all" | "blocked" | "new";
const FILTERS: Array<[Filter, string]> = [["all", "All"], ["blocked", "Blocked"], ["new", "New"]];
const NEW_FOR_S = 24 * 3600;

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));
const why = (r: { error: string; fix?: string }) => (r.fix ? `${r.error} ${r.fix}` : r.error);

/** 'registry.npmjs.org:443 allowed, 212 times' or 'telemetry.example.com:443 blocked by you, once'. */
export function connectionText(c: SandboxConnection): string {
  const verdict = c.rule.startsWith(c.verdict) ? c.rule : c.rule ? `${c.verdict} (${c.rule})` : c.verdict;
  const host = c.address.includes(":") ? `[${c.address}]` : c.address;
  return `${host}:${c.port} ${verdict}, ${c.count === 1 ? "once" : `${c.count.toLocaleString("en-US")} times`}`;
}

export function filterConnections(items: readonly SandboxConnection[], filter: Filter, nowS: number): SandboxConnection[] {
  if (filter === "blocked") return items.filter((c) => c.verdict === "blocked");
  if (filter === "new") return items.filter((c) => nowS - c.first < NEW_FOR_S);
  return [...items];
}

/** A rule holds a name: an address of numbers can't be on the lists. */
const isName = (address: string) => !address.includes(":") && !/^[\d.]+$/.test(address);

export function keyText(k: SandboxKey): string {
  if (!k.hidden) return `${k.name}: a plain variable, programs can read it`;
  return `${k.name}: only to ${k.hosts.join(", ")}, in the header ${k.header}${k.read_only ? ", for reading only" : ""}`;
}

export default function ConnectionsCard({ api }: { api: ConnectionsCardApi }) {
  const [hidden, setHidden] = useState(false);
  const [items, setItems] = useState<SandboxConnection[] | null>(null);
  const [next, setNext] = useState("");
  const [unseen, setUnseen] = useState<string[]>([]);
  const [filter, setFilter] = useState<Filter>("all");
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const [error, setError] = useState("");

  const take = useCallback((r: ConnectionsAnswer, more: boolean) => {
    if (r.ok) {
      setItems((old) => (more && old ? [...old, ...r.items] : r.items));
      setNext(r.next_cursor);
      setUnseen(r.unseen);
      setError("");
    } else if (r.code === "unsupported") setHidden(true);
    else setError(why(r));
  }, []);

  useEffect(() => {
    let alive = true;
    setItems(null);
    setHidden(false);
    setNote("");
    setError("");
    api.list().then((r) => alive && take(r, false), (e: unknown) => alive && setError(message(e)));
    return () => void (alive = false);
  }, [api, take]);

  async function run(work: () => Promise<void>) {
    setBusy(true);
    setError("");
    try {
      await work();
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  const rule = (c: SandboxConnection, to: "allow" | "block") =>
    run(async () => {
      const r = await api.setRule(c.address, to);
      if (!r.ok) return setError(why(r));
      setNote(to === "allow" ? `${c.address} is allowed from now on.` : `${c.address} is blocked by you from now on.`);
      take(await api.list(), false);
    });

  if (hidden) return null;
  const shown = filterConnections(items ?? [], filter, Date.now() / 1000);
  return (
    <section className={styles.card} aria-label="Connections">
      <header className={styles.head}>
        <span className={styles.name}>Connections</span>
        {FILTERS.map(([id, label]) => (
          <button key={id} type="button" className="settings-btn" aria-pressed={filter === id} onClick={() => setFilter(id)}>{label}</button>
        ))}
        <button type="button" className="settings-btn" disabled={busy} onClick={() => void run(async () => take(await api.list(), false))}>Refresh</button>
      </header>
      {!items && !error && <p className={styles.muted}>Loading connections…</p>}
      {items && !shown.length && <p className={styles.muted}>{items.length ? "None in this filter." : "No connection seen yet."}</p>}
      {shown.length > 0 && (
        <ul className={styles.binds} aria-label="Addresses">
          {shown.map((c) => (
            <li key={`${c.address}:${c.port}:${c.verdict}`} className={styles.actions}>
              <span title={`Last: ${new Date(c.last * 1000).toLocaleString()}`}>{connectionText(c)}</span>
              {!isName(c.address) ? null : c.verdict === "blocked" ? (
                <button type="button" className="settings-btn" disabled={busy} aria-label={`Allow ${c.address}`} onClick={() => void rule(c, "allow")}>Allow</button>
              ) : (
                <button type="button" className="settings-btn" disabled={busy} aria-label={`Block ${c.address}`} onClick={() => void rule(c, "block")}>Block</button>
              )}
            </li>
          ))}
        </ul>
      )}
      {next && (
        <div className={styles.actions}>
          <button type="button" className="settings-btn" disabled={busy} onClick={() => void run(async () => take(await api.list(next), true))}>Show more</button>
        </div>
      )}
      {items && unseen.map((line) => <p key={line} className={styles.muted}>{line}</p>)}
      {note && <p role="status" className={styles.muted}>{note}</p>}
      {error && <p role="alert" className={styles.warn}>{error}</p>}
      <Would api={api} />
      <Keys api={api} />
      <Folder api={api} />
    </section>
  );
}

function Would({ api }: { api: ConnectionsCardApi }) {
  const [address, setAddress] = useState("");
  const [said, setSaid] = useState("");
  async function ask(e: FormEvent) {
    e.preventDefault();
    try {
      const r = await api.would(address.trim());
      if (!r.ok) setSaid(why(r));
      else setSaid(r.allowed ? `${r.address} would be allowed.` : `${r.address} would be blocked. ${r.why}`.trim());
    } catch (err) {
      setSaid(message(err));
    }
  }
  return (
    <form className={styles.actions} onSubmit={(e) => void ask(e)}>
      <label>
        Would this be allowed?{" "}
        <input value={address} placeholder="registry.npmjs.org" onChange={(e) => { setAddress(e.target.value); setSaid(""); }} />
      </label>
      <button type="submit" className="settings-btn" disabled={!address.trim()}>Check</button>
      {said && <span role="status">{said}</span>}
    </form>
  );
}

const NO_KEY: NewSandboxKey = { name: "", value: "", hosts: [], header: "", read_only: false };

function Keys({ api }: { api: ConnectionsCardApi }) {
  const { confirm } = useConfirmModal();
  const [got, setGot] = useState<{ keys: SandboxKey[]; gate: boolean; masking: string } | null>(null);
  const [draft, setDraft] = useState<NewSandboxKey | null>(null);
  const [hosts, setHosts] = useState("");
  const [values, setValues] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const take = useCallback((r: KeysAnswer) => {
    if (r.ok) {
      setGot(r);
      setError("");
    } else if (r.code === "unsupported") setGot(null);
    else setError(why(r));
    return r.ok;
  }, []);

  useEffect(() => {
    let alive = true;
    setGot(null);
    setDraft(null);
    setValues({});
    setError("");
    api.keys().then((r) => void (alive && take(r)), (e: unknown) => alive && setError(message(e)));
    return () => void (alive = false);
  }, [api, take]);

  async function send(call: () => Promise<KeysAnswer>, done?: () => void) {
    setBusy(true);
    try {
      if (take(await call())) done?.();
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  async function allow(k: SandboxKey) {
    const yes = await confirm({
      title: `Let this sandbox use ${k.name}?`,
      message: `${k.from || "This project"} asks for it. The key goes only to ${k.hosts.join(", ")}, in the header ${k.header}${k.read_only ? ", for reading only" : ""}. Programs never see it. If the file changes, you are asked again.`,
      confirmLabel: "Allow",
      danger: true,
    });
    if (yes === true) await send(() => api.allowKey(k.id, k.seen, values[k.id] ?? ""), () => setValues({}));
  }

  if (!got) return error ? <p role="alert" className={styles.warn}>{error}</p> : null;
  return (
    <section aria-label="Keys">
      <div className={styles.head}>
        <span className={styles.name}>Keys</span>
        {!got.gate && <span className={styles.badge}>comes later</span>}
        {!draft && <button type="button" className="settings-btn" disabled={!got.gate} onClick={() => { setDraft(NO_KEY); setHosts(""); }}>Add a key</button>}
      </div>
      {!got.gate && got.keys.some((k) => k.hidden) && <p className={styles.warn}>Hidden keys come later: sandboxes start without them.</p>}
      <ul className={styles.binds}>
        {got.keys.map((k) => (
          <li key={k.id} className={styles.actions}>
            <span>{keyText(k)}</span>
            {k.allowed ? <span className={styles.badge}>allowed</span> : (
              <>
                <span className={styles.badge}>waits for you</span>
                <input type="password" autoComplete="off" aria-label={`Value of ${k.name}`} placeholder="Key, if not saved yet" value={values[k.id] ?? ""}
                  onChange={(e) => setValues((v) => ({ ...v, [k.id]: e.target.value }))} />
                <button type="button" className="settings-btn" disabled={busy} aria-label={`Allow ${k.name}`} onClick={() => void allow(k)}>Allow…</button>
              </>
            )}
            <button type="button" className="settings-btn" disabled={busy} aria-label={`Remove ${k.name}`} onClick={() => void send(() => api.removeKey(k.id))}>Remove</button>
          </li>
        ))}
      </ul>
      {draft && (
        <form className={styles.actions} aria-label="New key"
          onSubmit={(e) => {
            e.preventDefault();
            void send(() => api.saveKey({ ...draft, hosts: hosts.split(/[\s,]+/).filter(Boolean) }), () => setDraft(null));
          }}>
          <label>Variable <input value={draft.name} placeholder="OPENAI_API_KEY" onChange={(e) => setDraft({ ...draft, name: e.target.value })} /></label>
          <label>Key <input type="password" autoComplete="off" value={draft.value} onChange={(e) => setDraft({ ...draft, value: e.target.value })} /></label>
          <label>Only to <input value={hosts} placeholder="api.openai.com" onChange={(e) => setHosts(e.target.value)} /></label>
          <label>Header <input value={draft.header} placeholder="Authorization" onChange={(e) => setDraft({ ...draft, header: e.target.value })} /></label>
          <label><input type="checkbox" checked={draft.read_only} onChange={(e) => setDraft({ ...draft, read_only: e.target.checked })} /> For reading only</label>
          <button type="submit" className="settings-btn" disabled={busy || !draft.name.trim() || !draft.value || !hosts.trim()}>Save</button>
          <button type="button" className="settings-btn" onClick={() => setDraft(null)}>Cancel</button>
        </form>
      )}
      {(got.keys.length > 0 || draft) && <p className={styles.muted}>{got.masking}</p>}
      {error && <p role="alert" className={styles.warn}>{error}</p>}
    </section>
  );
}

function Folder({ api }: { api: ConnectionsCardApi }) {
  const [got, setGot] = useState<{ folder: ExtraFolder | null; limit: string; note?: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const take = useCallback((r: ExtraFolderAnswer) => {
    if (r.ok) {
      setGot(r);
      setError("");
    } else if (r.code === "unsupported") setGot(null);
    else setError(why(r));
  }, []);

  useEffect(() => {
    let alive = true;
    setGot(null);
    setError("");
    api.folder().then((r) => alive && take(r), (e: unknown) => alive && setError(message(e)));
    return () => void (alive = false);
  }, [api, take]);

  async function change(call: () => Promise<ExtraFolderAnswer | null>) {
    setBusy(true);
    try {
      const r = await call();
      if (r) take(r);
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }
  const pick = () => change(async () => {
    const path = await api.pickFolder();
    return path ? api.allowFolder(path) : null;
  });

  if (!got) return error ? <p role="alert" className={styles.warn}>{error}</p> : null;
  const { folder } = got;
  return (
    <section aria-label="Extra folder">
      <div className={styles.head}>
        <span className={styles.name}>Extra folder</span>
        {folder && <span className={styles.badge}>{folder.problem ? "extra folder: not opened" : "extra folder: read only"}</span>}
      </div>
      <div className={styles.actions}>
        <span>{folder ? `${folder.path} as ${folder.guest}, read only` : "Off. This project's sandbox reads only its own folder."}</span>
        <button type="button" className="settings-btn" disabled={busy} onClick={() => void pick()}>{folder ? "Pick another…" : "Pick a folder…"}</button>
        {folder && <button type="button" className="settings-btn" disabled={busy} onClick={() => void change(() => api.takeBackFolder())}>Take back</button>}
      </div>
      {folder?.problem && <p className={styles.warn}>{folder.problem}</p>}
      {folder && folder.links_out > 0 && <p className={styles.muted}>{folder.links_out === 1 ? "1 link leads" : `${folder.links_out} links lead`} out of this folder; programs can't follow {folder.links_out === 1 ? "it" : "them"}.</p>}
      {folder && <p className={styles.muted}>{got.limit}</p>}
      {got.note && <p role="status" className={styles.muted}>{got.note}</p>}
      {error && <p role="alert" className={styles.warn}>{error}</p>}
    </section>
  );
}

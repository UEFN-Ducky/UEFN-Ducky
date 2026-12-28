// Proxy, company certificates and registry mirrors: three cards of the sandbox settings.
// A password is typed once and never comes back: a reply only says that one is saved.
import { useCallback, useEffect, useState, type ReactNode } from "react";
import { useConfirmModal } from "../../contexts/ConfirmModalContext";
import type { SandboxAnswer } from "../../types/panel";
import styles from "./StoragePage.module.css";

export type ProxyPlace = "downloads" | "vm";
/** `same` (the VM only): what the first place uses. */
export type ProxyMode = "auto" | "typed" | "none" | "same";

export interface ProxyPlaceState {
  mode: ProxyMode;
  url: string;
  user: string;
  /** A password is saved for it. */
  signed_in: boolean;
  /** What counts now: "System proxy proxy.firm:8080, skips *.firm.local". */
  now: string;
  note?: string;
}

export interface ProxyState {
  downloads: ProxyPlaceState;
  vm: ProxyPlaceState;
  skip: string[];
  /** Builds and containers get the proxy as variables. */
  containers: boolean;
}

export interface ProxyValues {
  place?: ProxyPlace;
  mode?: ProxyMode;
  url?: string;
  user?: string;
  /** Left out = the saved one stays; "" = forget it. */
  password?: string;
  skip?: string[];
  containers?: boolean;
}

export interface SandboxCert {
  id: string;
  name: string;
  /** The last day, 2031-05-01. */
  until: string;
  expired: boolean;
  from_file: boolean;
  on: boolean;
}

export interface CertsState {
  certs: SandboxCert[];
  note?: string;
}

export interface SandboxMirror {
  registry: string;
  address: string;
  http: boolean;
  /** The original registry is asked when the mirror fails. */
  fallback: boolean;
  user: string;
  signed_in: boolean;
}

export interface MirrorsState {
  mirrors: SandboxMirror[];
  note?: string;
}

export interface MirrorValues {
  registry: string;
  address?: string;
  fallback?: boolean;
  user?: string;
  password?: string;
  /** The person said yes to plain http. */
  yes?: boolean;
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface ProxyCardApi {
  /** `sandbox_proxy`. */
  proxy(action: "get" | "save", values?: ProxyValues): Promise<SandboxAnswer<ProxyState>>;
  /** `sandbox_proxy` with `test`. */
  testProxy(place: ProxyPlace): Promise<SandboxAnswer<{ seconds: number; via: string }>>;
  /** `sandbox_certs`; for `add`, `id` is the picked file's path. */
  certs(action: "list" | "add" | "on" | "off" | "remove", id?: string): Promise<SandboxAnswer<CertsState>>;
  /** `sandbox_mirrors`. */
  mirrors(action: "list" | "save" | "remove", values?: MirrorValues): Promise<SandboxAnswer<MirrorsState>>;
  /** `sandbox_mirrors` with `limit`; `left` null = Docker Hub sets no limit here. */
  hubLimit(): Promise<SandboxAnswer<{ limit: number | null; left: number | null; hours?: number }>>;
  /** The system's file picker; null = nothing picked. */
  pickFile(): Promise<string | null>;
}

const MODE_LABELS: Record<ProxyMode, string> = {
  same: "Same as above",
  auto: "Found by itself",
  typed: "Typed",
  none: "No proxy",
};

type Refused = Extract<SandboxAnswer<object>, { ok: false }>;
const words = (no: Refused) => (no.fix ? `${no.error} ${no.fix}` : no.error);

/** One call at a time, its error in its own words. */
function useCall() {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const run = useCallback(async <T extends object>(call: () => Promise<SandboxAnswer<T>>): Promise<SandboxAnswer<T> | null> => {
    setBusy(true);
    setError("");
    try {
      const reply = await call();
      if (!reply.ok && !reply.ask) setError(words(reply));
      return reply;
    } catch (e) {
      setError((e as Error).message);
      return null;
    } finally {
      setBusy(false);
    }
  }, []);
  return { busy, error, run };
}

function Card({ title, right, error, children }: { title: string; right?: ReactNode; error?: string; children: ReactNode }) {
  return (
    <section className={styles.card} aria-label={title}>
      <div className={styles.cardHead}>
        <h3>{title}</h3>
        {right ? <span className={styles.right}>{right}</span> : null}
      </div>
      {children}
      {error ? <p className={styles.warn} role="alert">{error}</p> : null}
    </section>
  );
}

/** One place's proxy: how it is found, its address and sign-in, Save and Test. */
function PlaceForm({ api, place, state, onState }: { api: ProxyCardApi; place: ProxyPlace; state: ProxyPlaceState; onState(next: ProxyState): void }) {
  const { busy, error, run } = useCall();
  const [mode, setMode] = useState(state.mode);
  const [url, setUrl] = useState(state.url);
  const [user, setUser] = useState(state.user);
  const [password, setPassword] = useState("");
  const [result, setResult] = useState("");
  const name = place === "vm" ? "Linux VM" : "Downloads";
  const modes: ProxyMode[] = place === "vm" ? ["same", "auto", "typed", "none"] : ["auto", "typed", "none"];

  const save = async () => {
    setResult("");
    const typed = mode === "typed" ? { url, user, ...(password ? { password } : {}) } : {};
    const reply = await run(() => api.proxy("save", { place, mode, ...typed }));
    if (!reply?.ok) return;
    setPassword("");
    setUrl(reply[place].url);
    setUser(reply[place].user);
    onState(reply);
  };
  const test = async () => {
    setResult("");
    const reply = await run(() => api.testProxy(place));
    if (reply?.ok) setResult(`ok, ${reply.seconds} s`);
  };

  return (
    <div className={styles.result}>
      <p className={styles.muted} data-testid={`now-${place}`}>{state.now}</p>
      <div className={styles.apply} style={{ justifyContent: "flex-start" }}>
        <label>
          Proxy
          <select value={mode} aria-label={`${name}: proxy`} onChange={(e) => setMode(e.target.value as ProxyMode)}>
            {modes.map((m) => <option key={m} value={m}>{MODE_LABELS[m]}</option>)}
          </select>
        </label>
        {mode === "typed" ? (
          <>
            <input value={url} aria-label={`${name}: proxy address`} placeholder="proxy.firm:8080 or socks5://…" onChange={(e) => setUrl(e.target.value)} />
            <input value={user} aria-label={`${name}: user name`} placeholder="User name (if it asks)" autoComplete="off" onChange={(e) => setUser(e.target.value)} />
            <input type="password" value={password} aria-label={`${name}: password`} placeholder={state.signed_in ? "Saved. Type to change it" : "Password"}
              autoComplete="new-password" onChange={(e) => setPassword(e.target.value)} />
          </>
        ) : null}
        <button type="button" className="settings-btn" disabled={busy} onClick={() => void save()}>Save</button>
        <button type="button" className="settings-btn" disabled={busy} onClick={() => void test()}>Test</button>
        {result ? <span className={`${styles.badge} ${styles.safe}`} role="status">{`Test: ${result}`}</span> : null}
      </div>
      {state.note ? <p className={styles.muted}>{state.note}</p> : null}
      {error ? <p className={styles.warn} role="alert">{error}</p> : null}
    </div>
  );
}

function ProxySection({ api }: { api: ProxyCardApi }) {
  const { busy, error, run } = useCall();
  const [state, setState] = useState<ProxyState | null>(null);
  const [skip, setSkip] = useState("");
  const take = useCallback((next: ProxyState) => {
    setState(next);
    setSkip(next.skip.join(", "));
  }, []);
  useEffect(() => {
    let live = true;
    void run(() => api.proxy("get")).then((reply) => {
      if (live && reply?.ok) take(reply);
    });
    return () => {
      live = false;
    };
  }, [api, run, take]);

  const change = async (values: ProxyValues) => {
    const reply = await run(() => api.proxy("save", values));
    if (reply?.ok) take(reply);
  };

  return (
    <Card title="Proxy" right="Read again for each download" error={error}>
      {state ? (
        <>
          <PlaceForm api={api} place="downloads" state={state.downloads} onState={take} />
          <div className={styles.apply} style={{ justifyContent: "flex-start" }}>
            <label>
              Addresses to skip
              <input value={skip} aria-label="Addresses to skip" placeholder="*.firm.local, 10.0.0.0/8" onChange={(e) => setSkip(e.target.value)} />
            </label>
            <button type="button" className="settings-btn" disabled={busy}
              onClick={() => void change({ skip: skip.split(/[\s,;]+/).filter(Boolean) })}>Save the list</button>
          </div>
          <p className={styles.muted}>A skipped address goes without the proxy. The network rules still decide whether it may be reached.</p>
          <details>
            <summary>Another proxy for the Linux VM ({MODE_LABELS[state.vm.mode].toLowerCase()})</summary>
            <PlaceForm api={api} place="vm" state={state.vm} onState={take} />
          </details>
          <label>
            <input type="checkbox" checked={state.containers} disabled={busy} onChange={(e) => void change({ containers: e.target.checked })} />{" "}
            Tell builds and containers about the proxy
          </label>
          <p className={styles.muted}>
            Most programs follow it; one that ignores it goes straight out. Containers can read the proxy's user name and password.
          </p>
        </>
      ) : error ? null : <p role="status" className={styles.muted}>Loading…</p>}
    </Card>
  );
}

function CertsSection({ api }: { api: ProxyCardApi }) {
  const { busy, error, run } = useCall();
  const [state, setState] = useState<CertsState | null>(null);
  const call = useCallback(async (action: Parameters<ProxyCardApi["certs"]>[0], id?: string) => {
    const reply = await run(() => api.certs(action, id));
    if (reply?.ok) setState(reply);
  }, [api, run]);
  useEffect(() => void call("list"), [call]);

  const add = async () => {
    const path = await api.pickFile();
    if (path) await call("add", path);
  };

  return (
    <Card title="Certificates" right={<button type="button" className="settings-btn" disabled={busy} onClick={() => void add()}>Add from a file…</button>} error={error}>
      <p className={styles.muted}>For a company proxy that opens HTTPS. One that is switched on is trusted by pulls, builds and sandboxes.</p>
      {state?.certs.length ? (
        <ul className={styles.list}>
          {state.certs.map((cert) => (
            <li key={cert.id}>
              <label>
                <input type="checkbox" checked={cert.on} disabled={busy} aria-label={`Use ${cert.name}`} onChange={(e) => void call(e.target.checked ? "on" : "off", cert.id)} />
                {cert.name}
              </label>
              <span className={`${styles.badge} ${cert.expired ? styles.risk : ""}`}>{cert.expired ? `ended ${cert.until}` : `until ${cert.until}`}</span>
              <span className={styles.muted}>{cert.from_file ? "From a file" : "From this PC"}</span>
              {cert.from_file ? (
                <button type="button" className="settings-btn" disabled={busy} aria-label={`Remove ${cert.name}`} onClick={() => void call("remove", cert.id)}>Remove</button>
              ) : null}
            </li>
          ))}
        </ul>
      ) : state ? <p className={styles.muted}>This PC trusts no extra certificates.</p> : null}
      {state?.note ? <p className={styles.muted}>{state.note}</p> : null}
    </Card>
  );
}

const EMPTY_MIRROR = { registry: "docker.io", address: "", user: "", password: "", fallback: true };

function MirrorsSection({ api }: { api: ProxyCardApi }) {
  const { confirm } = useConfirmModal();
  const { busy, error, run } = useCall();
  const [state, setState] = useState<MirrorsState | null>(null);
  const [draft, setDraft] = useState(EMPTY_MIRROR);
  const [limit, setLimit] = useState("");
  const edit = (part: Partial<typeof EMPTY_MIRROR>) => setDraft((d) => ({ ...d, ...part }));
  useEffect(() => {
    let live = true;
    void run(() => api.mirrors("list")).then((reply) => {
      if (live && reply?.ok) setState(reply);
    });
    return () => {
      live = false;
    };
  }, [api, run]);

  /** Plain http comes back as a question: only a yes sends it again. */
  const save = async (values: MirrorValues): Promise<boolean> => {
    let reply = await run(() => api.mirrors("save", values));
    if (reply && !reply.ok && reply.ask) {
      if ((await confirm({ title: "Plain http mirror", message: reply.ask, confirmLabel: "Use it anyway", danger: true })) !== true) return false;
      reply = await run(() => api.mirrors("save", { ...values, yes: true }));
    }
    if (!reply?.ok) return false;
    setState(reply);
    return true;
  };
  const add = async () => {
    const { password, ...rest } = draft;
    if (await save({ ...rest, ...(password ? { password } : {}) })) setDraft(EMPTY_MIRROR);
  };
  // Its http was agreed to when it was added.
  const setFallback = (m: SandboxMirror, fallback: boolean) =>
    save({ registry: m.registry, address: m.http ? `http://${m.address}` : m.address, user: m.user, fallback, ...(m.http ? { yes: true } : {}) });
  const remove = async (registry: string) => {
    const reply = await run(() => api.mirrors("remove", { registry }));
    if (reply?.ok) setState(reply);
  };
  const askLimit = async () => {
    setLimit("");
    const reply = await run(() => api.hubLimit());
    if (reply?.ok) setLimit(reply.left == null ? "No limit here now" : `${reply.left} of ${reply.limit} pulls left (per ${reply.hours ?? 6} h)`);
  };

  return (
    <Card title="Registry mirrors" error={error}
      right={<>{limit ? <span role="status">{limit} </span> : null}<button type="button" className="settings-btn" disabled={busy} onClick={() => void askLimit()}>Docker Hub's limit</button></>}>
      <p className={styles.muted}>A mirror is asked first, for pulls, builds and cluster images.</p>
      {state?.mirrors.length ? (
        <ul className={styles.list}>
          {state.mirrors.map((m) => (
            <li key={m.registry}>
              <code>{m.registry}</code> → <code>{m.address}</code>
              {m.http ? <span className={`${styles.badge} ${styles.risk}`}>plain http</span> : null}
              {m.signed_in ? <span className={styles.badge}>signed in as {m.user}</span> : null}
              <label>
                <input type="checkbox" checked={m.fallback} disabled={busy} aria-label={`${m.registry}: use the original when it fails`} onChange={(e) => void setFallback(m, e.target.checked)} />
                Use the original when it fails
              </label>
              <button type="button" className="settings-btn" disabled={busy} aria-label={`Remove the mirror of ${m.registry}`} onClick={() => void remove(m.registry)}>Remove</button>
            </li>
          ))}
        </ul>
      ) : null}
      <div className={styles.apply} style={{ justifyContent: "flex-start" }}>
        <input value={draft.registry} aria-label="Registry" placeholder="docker.io" onChange={(e) => edit({ registry: e.target.value })} />
        <input value={draft.address} aria-label="Mirror address" placeholder="mirror.firm/dockerhub" onChange={(e) => edit({ address: e.target.value })} />
        <input value={draft.user} aria-label="Mirror user name" placeholder="User name (if it asks)" autoComplete="off" onChange={(e) => edit({ user: e.target.value })} />
        <input type="password" value={draft.password} aria-label="Mirror password" placeholder="Password" autoComplete="new-password" onChange={(e) => edit({ password: e.target.value })} />
        <label>
          <input type="checkbox" checked={draft.fallback} onChange={(e) => edit({ fallback: e.target.checked })} />
          Use the original when it fails
        </label>
        <button type="button" className="settings-btn" disabled={busy || !draft.address.trim()} onClick={() => void add()}>Add mirror</button>
      </div>
      {state?.note ? <p className={styles.muted}>{state.note}</p> : null}
    </Card>
  );
}

export default function ProxyCard({ api }: { api: ProxyCardApi }) {
  return (
    <div className={styles.page}>
      <ProxySection api={api} />
      <CertsSection api={api} />
      <MirrorsSection api={api} />
    </div>
  );
}

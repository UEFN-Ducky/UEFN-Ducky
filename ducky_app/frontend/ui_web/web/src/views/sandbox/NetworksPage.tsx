// Networks page: trace each service from its project or shared network to its
// localhost port. Previews (share, leave, publish) are computed from the listed
// rows only; nothing is joined, left or reserved until the person confirms.
// With an `api` it also sets what each project may reach, and makes shared networks by hand.
import { useCallback, useEffect, useId, useMemo, useRef, useState, type FormEvent, type KeyboardEvent, type ReactElement, type ReactNode } from "react";
import type { SandboxAnswer, SandboxNetRule } from "../../types/panel";
import { rovingIndex, type SandboxPageProps, type SandboxRow } from "./pageContract";
import styles from "./NetworksPage.module.css";
import { plainName } from "./plainName";

/** What the last health probe saw: `failed` = bound but no answer; `no_binding` = nothing listens on the host port. */
export type ProbeResult = "ok" | "failed" | "no_binding";
export type ServiceState = "reachable" | "pending" | "last_known" | "unknown";

export interface NetService {
  id: string;
  project: string;
  name: string;
  aliases: string[];
  containerPort: number | null;
  /** Mapped 127.0.0.1 port; null = project only. */
  hostPort: number | null;
  /** Container (or stack) currently running it. */
  owner: string | null;
  state: ServiceState;
  probe?: ProbeResult;
  lastSeen?: string;
  /** Service ids this one talks to. */
  dependsOn: string[];
}

export interface Participant {
  project: string;
  joined: boolean;
}

/** One row per network: a project's own network, or one shared explicitly between projects. */
export interface NetworkRow extends SandboxRow {
  name: string;
  kind: "project" | "shared";
  participants: Participant[];
  services: NetService[];
  /** Chats whose sandboxes have a container on it. */
  sandboxes?: string[];
}

/** Commands this page sends. Join/leave rowIds are `[networkId, project]`; publish is `[serviceId, port]`; logs is `[serviceId]`. */
export const NETWORK_COMMANDS = {
  join: "network_join",
  leave: "network_leave",
  publish: "service_publish",
  logs: "service_logs",
} as const;

/** `networkApi` of sandboxApi.ts: `sandbox_net_rules(action, rules, chat_id)` and `sandbox_network_edit(action, network, options)`. */
export interface NetworksApi {
  rules<T = unknown>(action: string, rules?: unknown, chatId?: string): Promise<T>;
  edit<T = unknown>(action: string, network: string, options?: Record<string, unknown> | null): Promise<T>;
}

export type RuleMode = SandboxNetRule["mode"];

/** One project's rule as `list` sends it. */
export interface ProjectRule extends SandboxNetRule {
  title?: string;
  /** Containers running now. */
  running?: number;
  /** Those that still have the network from before the rule. */
  again?: string[];
  blocked?: { name: string; count: number; last: string }[];
}

interface ReadyList {
  id: string;
  label: string;
  names: string[];
}

type RulesAnswer = SandboxAnswer<{ projects: ProjectRule[]; ready: ReadyList[]; limits?: string; native?: string }>;
type RuleChange = SandboxAnswer<{ note?: string; warning?: string }>;

export interface SharedNetwork {
  name: string;
  by_hand: boolean;
  note?: string | null;
  internal: boolean;
  ipv6: boolean;
  /** Chats that may join; null = any (an agent's own network). */
  projects?: string[] | null;
  subnet?: string | null;
  on: { chat_id: string; title: string; containers: { container: string; service: string }[] }[];
}

type SharedAnswer = SandboxAnswer<{
  networks: SharedNetwork[];
  range: string;
  offer?: string | null;
  clashes: { network: string; subnet: string; with?: string | null; when: string }[];
  vm_asleep?: boolean;
}>;

const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e));
const projectName = (p: { title?: string; chat_id: string }) => p.title?.trim() || p.chat_id;

export function allServices(rows: readonly NetworkRow[]): NetService[] {
  const byId = new Map<string, NetService>();
  for (const n of rows) for (const s of n.services) if (!byId.has(s.id)) byId.set(s.id, s);
  return [...byId.values()];
}

/** "api (shop, port 3000, also db-1)": a member with the port it listens on and the other names it answers to. */
export function memberText(s: NetService): string {
  const extra = [plainName(s.project), s.containerPort != null ? `port ${s.containerPort}` : "", s.aliases.length ? `also ${s.aliases.join(", ")}` : ""];
  return `${s.name} (${extra.filter(Boolean).join(", ")})`;
}

export function serviceUrl(s: NetService): string | null {
  return s.hostPort != null && s.probe !== "no_binding" ? `http://127.0.0.1:${s.hostPort}` : null;
}

export function statusLabel(s: NetService): string {
  if (s.state === "pending") return "Pending";
  if (s.state === "unknown") return "Unknown";
  if (s.hostPort != null && s.probe === "no_binding") return `Host port ${s.hostPort} not bound`;
  if (s.probe === "failed") return "Probe failed";
  if (s.state === "last_known") return s.lastSeen ? `Last known ${s.lastSeen}` : "Last known";
  return "Reachable";
}

/** Shared networks with at least two joined projects; a service there is not project only. */
function linkedProjects(rows: readonly NetworkRow[], project: string): string[] {
  const out = new Set<string>();
  for (const n of rows) {
    if (n.kind !== "shared") continue;
    const joined = n.participants.filter((p) => p.joined).map((p) => p.project);
    if (joined.length > 1 && joined.includes(project)) joined.forEach((p) => p !== project && out.add(p));
  }
  return [...out];
}

export function exposure(s: NetService, rows: readonly NetworkRow[]): string {
  if (s.hostPort != null) return "Published";
  return linkedProjects(rows, s.project).length ? "Shared network" : "Project only";
}

/** Names `project` would bring into `net` that another joined project already uses there. */
export function aliasCollisions(net: NetworkRow, project: string, rows: readonly NetworkRow[]): string[] {
  const taken = new Set<string>();
  for (const s of net.services) if (s.project !== project) [s.name, ...s.aliases].forEach((a) => taken.add(a));
  const mine = allServices(rows).filter((s) => s.project === project);
  return [...new Set(mine.flatMap((s) => [s.name, ...s.aliases]))].filter((a) => taken.has(a)).sort();
}

/** First free loopback port for a service; ports under 1024 move up by 8000. Pure: nothing is reserved. */
export function previewPort(s: NetService, rows: readonly NetworkRow[]): { port: number; wanted: number; takenBy: NetService | null } {
  const used = new Map<number, NetService>();
  for (const o of allServices(rows)) if (o.hostPort != null && o.id !== s.id) used.set(o.hostPort, o);
  const cp = s.containerPort ?? 8000;
  const wanted = cp < 1024 ? cp + 8000 : cp;
  let port = wanted;
  while (used.has(port)) port++;
  return { port, wanted, takenBy: used.get(wanted) ?? null };
}

/** Edges for the dependency diagram: one per known dependsOn target. */
export function dependencyEdges(services: readonly NetService[]): Array<[NetService, NetService]> {
  const byId = new Map(services.map((s) => [s.id, s]));
  return services.flatMap((s) => s.dependsOn.flatMap((d) => (byId.has(d) ? [[s, byId.get(d)!] as [NetService, NetService]] : [])));
}

const label = (s: NetService, dupes: ReadonlySet<string>) => (dupes.has(s.name) ? `${s.name} · ${plainName(s.project)}` : s.name);

type Preview =
  | { kind: "join" | "leave"; net: NetworkRow; project: string }
  | { kind: "publish"; service: NetService };

export default function NetworksPage(p: SandboxPageProps & { api?: NetworksApi }) {
  const rows = p.rows as readonly NetworkRow[];
  const services = useMemo(() => allServices(rows), [rows]);
  const dupes = useMemo(() => {
    const seen = new Set<string>();
    const d = new Set<string>();
    for (const s of services) (seen.has(s.name) ? d : seen).add(s.name);
    return d;
  }, [services]);
  const projects = useMemo(() => [...new Set(services.map((s) => s.project))].sort(), [services]);
  const order = useMemo(() => projects.flatMap((pr) => services.filter((s) => s.project === pr)), [projects, services]);
  const [focusId, setFocusId] = useState<string | null>(null);
  const [preview, setPreview] = useState<Preview | null>(null);
  const restore = useRef<(() => void) | null>(null);
  const btns = useRef(new Map<string, HTMLButtonElement>());

  const focused = services.find((s) => s.id === focusId) ?? null;
  const focusService = (id: string) => {
    setFocusId(id);
    btns.current.get(id)?.focus();
  };
  const onKey = (e: KeyboardEvent, id: string) => {
    const next = rovingIndex(e.key, order.findIndex((s) => s.id === id), order.length);
    if (next == null) return;
    e.preventDefault();
    focusService(order[next].id);
  };
  const open = (pv: Preview) => {
    restore.current = p.captureFocus();
    setPreview(pv);
  };
  const close = () => {
    setPreview(null);
    restore.current?.();
  };
  const confirm = async (commandId: string, ids: string[]) => {
    close();
    await p.runCommand(commandId, ids);
  };

  if (p.load === "loading") return <p role="status">Loading networks…</p>;
  if (p.load !== "ready") return <p role="alert">{p.load === "offline" ? "Sandbox service is offline." : p.error ?? "Could not load networks."}</p>;
  const byHand = p.api ? <NetworkControls api={p.api} rows={rows} services={services} captureFocus={p.captureFocus} /> : null;
  if (!rows.length) {
    return (
      <>
        <p>No networks yet.</p>
        {byHand && <div className={`${styles.page} ${p.narrow ? styles.narrow : ""}`}>{byHand}</div>}
      </>
    );
  }

  const tabStop = focusId && order.some((s) => s.id === focusId) ? focusId : order[0]?.id;
  const shared = rows.filter((n) => n.kind === "shared");

  return (
    <div className={`${styles.page} ${p.narrow ? styles.narrow : ""}`}>
      {byHand}
      <section aria-label="Services by project" className={styles.list}>
        {projects.map((pr) => {
          const mine = order.filter((s) => s.project === pr);
          return (
            <div key={pr} className={styles.project}>
              <h3>
                <button type="button" className={styles.projectBtn} onClick={() => mine[0] && focusService(mine[0].id)} tabIndex={-1}>
                  {plainName(pr)}
                </button>
              </h3>
              <ul role="listbox" aria-label={`${plainName(pr)} services`}>
                {mine.map((s) => (
                  <li key={s.id} role="option" aria-selected={s.id === focusId}>
                    <button
                      type="button"
                      ref={(el) => {
                        if (el) btns.current.set(s.id, el);
                        else btns.current.delete(s.id);
                      }}
                      tabIndex={s.id === tabStop ? 0 : -1}
                      className={styles.service}
                      data-state={s.state}
                      onClick={() => setFocusId(s.id)}
                      onKeyDown={(e) => onKey(e, s.id)}
                    >
                      <span>{label(s, dupes)}</span>
                      <span className={styles.badge}>{exposure(s, rows)}</span>
                      <span className={styles.status}>{statusLabel(s)}</span>
                    </button>
                  </li>
                ))}
              </ul>
            </div>
          );
        })}
      </section>

      {focused && (
        <section aria-label={`Service ${label(focused, dupes)}`} className={styles.detail}>
          <h3>{label(focused, dupes)}</h3>
          <dl>
            <dt>Project</dt>
            <dd>{plainName(focused.project)}</dd>
            <dt>Running owner</dt>
            <dd>{focused.owner ?? "Not running"}</dd>
            <dt>Status</dt>
            <dd>{statusLabel(focused)}</dd>
            <dt>Aliases</dt>
            <dd>{focused.aliases.length ? focused.aliases.join(", ") : "None"}</dd>
            <dt>Container port</dt>
            <dd>{focused.containerPort ?? "None"}</dd>
            <dt>Local port</dt>
            <dd>{focused.hostPort != null ? `127.0.0.1:${focused.hostPort}` : "Project only"}</dd>
          </dl>
          {serviceUrl(focused) && (
            <a href={serviceUrl(focused)!} target="_blank" rel="noreferrer">
              Open {serviceUrl(focused)}
            </a>
          )}
          <div className={styles.actions}>
            <button type="button" onClick={() => p.runCommand(NETWORK_COMMANDS.logs, [focused.id])}>
              Logs
            </button>
            {p.commands.some((c) => c.id === NETWORK_COMMANDS.publish) && focused.hostPort == null && focused.containerPort != null && (
              <button type="button" onClick={() => open({ kind: "publish", service: focused })}>
                Publish on localhost…
              </button>
            )}
          </div>
        </section>
      )}

      <section aria-label="Dependencies" className={styles.diagram}>
        <h3>Dependencies</h3>
        <ul>
          {dependencyEdges(services).map(([a, b]) => (
            <li key={`${a.id}>${b.id}`} data-cross={a.project !== b.project || undefined}>
              <button type="button" tabIndex={-1} onClick={() => focusService(a.id)}>
                {label(a, dupes)}
              </button>
              <span aria-hidden="true"> → </span>
              <span className={styles.srOnly}> depends on </span>
              <button type="button" tabIndex={-1} onClick={() => focusService(b.id)}>
                {label(b, dupes)}
              </button>
            </li>
          ))}
        </ul>
      </section>

      <section aria-label="Who is on each network" className={styles.shared}>
        <h3>Members</h3>
        <ul>
          {rows.map((n) => (
            <li key={n.id} data-testid={`members-${n.id}`}>
              <strong>{n.name}</strong>
              {n.sandboxes?.length ? <span> · sandboxes: {n.sandboxes.join(", ")}</span> : null}
              <span> · containers: {n.services.length ? n.services.map(memberText).join(", ") : "none"}</span>
            </li>
          ))}
        </ul>
      </section>

      {shared.length > 0 && (
        <section aria-label="Shared networks" className={styles.shared}>
          <h3>Shared networks</h3>
          {shared.map((n) => {
            const waiting = n.participants.filter((x) => !x.joined).map((x) => plainName(x.project));
            const busy = p.rowState.pending.get(n.id);
            return (
              <div key={n.id} className={styles.net}>
                <strong>{n.name}</strong>{" "}
                <span>{waiting.length ? `Waiting for ${waiting.join(", ")} to join` : "Connected"}</span>
                {busy && <span role="status"> {busy === NETWORK_COMMANDS.leave ? "Leaving…" : "Joining…"}</span>}
                <ul>
                  {n.participants.map((x) => (
                    <li key={x.project}>
                      {plainName(x.project)}: {x.joined ? "joined" : "invited"}{" "}
                      <button type="button" disabled={!!busy} onClick={() => open({ kind: x.joined ? "leave" : "join", net: n, project: x.project })}>
                        {`${x.joined ? "Leave" : "Join"} as ${plainName(x.project)}…`}
                      </button>
                    </li>
                  ))}
                </ul>
              </div>
            );
          })}
        </section>
      )}

      {preview && <PreviewDialog preview={preview} rows={rows} dupes={dupes} onCancel={close} onConfirm={confirm} />}
    </div>
  );
}

// ── What each project may reach, networks made by hand, and their address range ──

function NetworkControls({ api, rows, services, captureFocus }: { api: NetworksApi; rows: readonly NetworkRow[]; services: readonly NetService[]; captureFocus(): () => void }) {
  const [rules, setRules] = useState<Extract<RulesAnswer, { ok: true }> | null>(null);
  const [shared, setShared] = useState<Extract<SharedAnswer, { ok: true }> | null>(null);
  const [error, setError] = useState("");
  const [note, setNote] = useState("");
  const [busy, setBusy] = useState(false);
  const live = useRef(true);
  useEffect(() => {
    live.current = true;
    return () => void (live.current = false);
  }, []);

  const load = useCallback(async () => {
    try {
      const [r, s] = await Promise.all([api.rules<RulesAnswer>("list", null, ""), api.edit<SharedAnswer>("list", "", null)]);
      if (!live.current) return;
      // A Ducky without one of them shows nothing for it.
      setRules(r.ok ? r : null);
      setShared(s.ok ? s : null);
      const failed = [r, s].find((a) => !a.ok && a.code !== "unsupported");
      if (failed && !failed.ok) setError(failed.error);
    } catch (e) {
      if (live.current) setError(errorText(e));
    }
  }, [api]);
  // The rows change when something started, stopped or joined.
  useEffect(() => void load(), [load, rows]);

  /** One change, then both lists again; true when it was made. */
  const change = async (call: Promise<RuleChange>): Promise<boolean> => {
    setBusy(true);
    setError("");
    setNote("");
    let ok = false;
    try {
      const r = await call;
      ok = r.ok;
      if (r.ok) setNote([r.warning, r.note].filter(Boolean).join(" "));
      else setError(r.fix ? `${r.error} ${r.fix}` : r.error);
    } catch (e) {
      setError(errorText(e));
    }
    await load();
    if (live.current) setBusy(false);
    return ok;
  };

  return (
    <>
      {error && <p role="alert" className={styles.wide}>{error}</p>}
      {note && <p role="status" className={styles.wide}>{note}</p>}
      {rules && rules.projects.length > 0 && (
        <section aria-label="What each project may reach" className={styles.shared}>
          <h3>What each project may reach</h3>
          {rules.projects.map((r) => (
            <RuleCard key={r.chat_id} rule={r} ready={rules.ready} limits={rules.limits} busy={busy} captureFocus={captureFocus}
              save={(next) => change(api.rules<RuleChange>("set", next, r.chat_id))}
              allow={(name) => change(api.rules<RuleChange>("allow", { name }, r.chat_id))} />
          ))}
          {rules.native && <p className={styles.hint}>{rules.native}</p>}
        </section>
      )}
      {shared && (
        <SharedByHand shared={shared} projects={rules?.projects ?? []} services={services} busy={busy} captureFocus={captureFocus}
          edit={(action, network, options) => change(api.edit<RuleChange>(action, network, options))} />
      )}
      {shared && <RangeCard shared={shared} busy={busy} save={(subnet) => change(api.edit<RuleChange>("range", "", { subnet }))} />}
    </>
  );
}

const MODES: { mode: RuleMode; label: string; says: string }[] = [
  { mode: "open", label: "Open", says: "Everything on the internet, but the blocked names." },
  { mode: "listed", label: "Only these", says: "Only the names below. Every other one is blocked." },
  { mode: "none", label: "None", says: "No internet. Its containers still reach each other." },
];

function RuleCard({ rule, ready, limits, busy, save, allow, captureFocus }: {
  rule: ProjectRule;
  ready: readonly ReadyList[];
  limits?: string;
  busy: boolean;
  save(next: { mode: RuleMode; allow: string[]; block: string[] }): Promise<boolean>;
  allow(name: string): Promise<boolean>;
  captureFocus(): () => void;
}) {
  const [asking, setAsking] = useState(false);
  const restore = useRef<(() => void) | null>(null);
  const group = useId();
  const name = projectName(rule);
  const running = rule.running ?? 0;
  const set = (part: Partial<Pick<ProjectRule, "mode" | "allow" | "block">>) =>
    save({ mode: part.mode ?? rule.mode, allow: part.allow ?? rule.allow, block: part.block ?? rule.block });
  const pick = (mode: RuleMode) => {
    if (mode === rule.mode) return;
    if (mode === "none" && running > 0) {
      restore.current = captureFocus();
      setAsking(true);
    } else void set({ mode });
  };
  const close = () => {
    setAsking(false);
    restore.current?.();
  };
  const says = MODES.find((m) => m.mode === rule.mode)?.says;
  return (
    <article aria-label={`Network rule of ${name}`} className={styles.net}>
      <strong>{name}</strong>{" "}
      {(rule.mode !== "open" || rule.block.length > 0) && <span className={styles.badge}>{rule.words}</span>}
      <div role="radiogroup" aria-label={`${name} may reach`} className={styles.actions}>
        {MODES.map((m) => (
          <label key={m.mode}>
            <input type="radio" name={group} checked={rule.mode === m.mode} disabled={busy} onChange={() => pick(m.mode)} /> {m.label}
          </label>
        ))}
      </div>
      <p className={styles.hint}>{says}</p>
      {rule.mode === "listed" && (
        <>
          <NameList label="Allowed" names={rule.allow} busy={busy} empty="No name yet, so nothing is reached."
            remove={(n) => void set({ allow: rule.allow.filter((x) => x !== n) })} add={(n) => set({ allow: [...rule.allow, n] })} />
          <div className={styles.actions} aria-label="Ready lists" role="group">
            {ready.filter((l) => l.names.some((n) => !rule.allow.includes(n))).map((l) => (
              <button key={l.id} type="button" disabled={busy} title={l.names.join(", ")} onClick={() => void set({ allow: [...new Set([...rule.allow, ...l.names])] })}>
                + {l.label}
              </button>
            ))}
          </div>
        </>
      )}
      {rule.mode !== "none" && (
        <NameList label="Blocked" names={rule.block} busy={busy} remove={(n) => void set({ block: rule.block.filter((x) => x !== n) })} add={(n) => set({ block: [...rule.block, n] })} />
      )}
      {!!rule.blocked?.length && rule.mode !== "none" && (
        <>
          <h4>Blocked lately</h4>
          <ul aria-label={`Blocked lately in ${name}`}>
            {rule.blocked.map((b) => (
              <li key={b.name}>
                {b.name} {b.count === 1 ? "once" : `${b.count} times`}{" "}
                <button type="button" disabled={busy} aria-label={`Allow ${b.name}`} onClick={() => void allow(b.name)}>
                  Allow
                </button>
              </li>
            ))}
          </ul>
        </>
      )}
      {!!rule.again?.length && <p role="status">Make again to use this rule: {rule.again.join(", ")}</p>}
      {rule.gate && limits && <p className={styles.hint}>{limits}</p>}
      {asking && (
        <Ask title={`No internet for ${name}?`} confirm="Cut it off" onCancel={close}
          onConfirm={() => {
            close();
            void set({ mode: "none" });
          }}>
          <p>
            {running === 1 ? "1 container of this project runs" : `${running} containers of this project run`} now. Downloads, installs and calls to other sites
            stop working. One made while the project was open keeps its network until you make it again.
          </p>
        </Ask>
      )}
    </article>
  );
}

/** Names as chips, each with its remove button, and a field for one more. */
function NameList({ label, names, busy, empty, remove, add }: { label: string; names: readonly string[]; busy: boolean; empty?: string; remove(name: string): void; add(name: string): Promise<boolean> }) {
  const [typed, setTyped] = useState("");
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    // Refused (an address, a path): what was typed stays, beside the reason.
    if (!busy && typed.trim() && (await add(typed.trim()))) setTyped("");
  };
  return (
    <form className={styles.actions} onSubmit={(e) => void submit(e)} aria-label={`${label} names`}>
      <span>{label}:</span>
      {names.map((n) => (
        <span key={n} className={styles.badge}>
          {n}{" "}
          <button type="button" className={styles.chipBtn} disabled={busy} aria-label={`Remove ${n}`} onClick={() => remove(n)}>
            ×
          </button>
        </span>
      ))}
      {!names.length && empty && <span className={styles.hint}>{empty}</span>}
      <input type="text" value={typed} aria-label={`Add to ${label.toLowerCase()}`} placeholder="github.com or *.npmjs.org" onChange={(e) => setTyped(e.target.value)} />
      <button type="submit" disabled={busy || !typed.trim()}>
        Add
      </button>
    </form>
  );
}

function Ask({ title, confirm, disabled, onCancel, onConfirm, children }: { title: string; confirm: string; disabled?: boolean; onCancel(): void; onConfirm(): void; children: ReactNode }) {
  return (
    <div role="dialog" aria-modal="true" aria-label={title} className={styles.dialog} onKeyDown={(e) => e.key === "Escape" && onCancel()}>
      <h3>{title}</h3>
      {children}
      <div className={styles.actions}>
        <button type="button" autoFocus onClick={onCancel}>
          Cancel
        </button>
        <button type="button" disabled={disabled} onClick={onConfirm}>
          {confirm}
        </button>
      </div>
    </div>
  );
}

/** `^[a-z0-9][a-z0-9-]{0,30}$`, as the backend checks it. */
const NET_NAME = /^[a-z0-9][a-z0-9-]{0,30}$/;

function SharedByHand({ shared, projects, services, busy, edit, captureFocus }: {
  shared: Extract<SharedAnswer, { ok: true }>;
  projects: readonly ProjectRule[];
  services: readonly NetService[];
  busy: boolean;
  edit(action: string, network: string, options?: Record<string, unknown>): Promise<boolean>;
  captureFocus(): () => void;
}) {
  const [dialog, setDialog] = useState<"new" | SharedNetwork | null>(null);
  const restore = useRef<(() => void) | null>(null);
  const open = (what: "new" | SharedNetwork) => {
    restore.current = captureFocus();
    setDialog(what);
  };
  const close = () => {
    setDialog(null);
    restore.current?.();
  };
  const running = services.filter((s) => s.owner);
  const titles = new Map(projects.map((p) => [p.chat_id, projectName(p)]));
  return (
    <section aria-label="Your shared networks" className={styles.shared}>
      <h3>Your shared networks</h3>
      <p className={styles.hint}>Containers on one network reach each other by name, also from different projects.</p>
      {shared.networks.map((n) => {
        const here = new Set(n.on.flatMap((c) => c.containers.map((m) => m.container)));
        const more = running.filter((s) => !here.has(s.owner!));
        return (
          <article key={n.name} aria-label={`Shared network ${n.name}`} className={styles.net}>
            <strong>{n.name}</strong> <span className={styles.badge}>{n.internal ? "no internet" : "internet"}</span>
            {n.ipv6 && <span className={styles.badge}>IPv6</span>}
            {!n.by_hand && <span className={styles.badge}>made by a chat</span>}
            {n.subnet && <span> · {n.subnet}</span>}
            {n.note && <p>{n.note}</p>}
            {n.by_hand && <p className={styles.hint}>May join: {n.projects?.length ? n.projects.map((c) => titles.get(c) ?? c).join(", ") : "no project yet"}</p>}
            <ul>
              {n.on.flatMap((c) =>
                c.containers.map((m) => (
                  <li key={m.container}>
                    {m.service} ({titles.get(c.chat_id) ?? plainName(c.title || c.chat_id)}){" "}
                    <button type="button" disabled={busy} aria-label={`Disconnect ${m.container} from ${n.name}`} onClick={() => void edit("disconnect", n.name, { container: m.container })}>
                      Disconnect
                    </button>
                  </li>
                )),
              )}
            </ul>
            <div className={styles.actions}>
              {more.length > 0 && (
                <select aria-label={`Connect a container to ${n.name}`} value="" disabled={busy} onChange={(e) => e.target.value && void edit("connect", n.name, { container: e.target.value })}>
                  <option value="">Connect a container…</option>
                  {more.map((s) => (
                    <option key={s.id} value={s.owner!}>{`${s.name} (${plainName(s.project)})`}</option>
                  ))}
                </select>
              )}
              {n.by_hand && (
                <>
                  <button type="button" disabled={busy} onClick={() => open(n)}>
                    Who may join…
                  </button>
                  <button type="button" disabled={busy || n.on.length > 0} title={n.on.length ? "Every project has to leave it first." : undefined} aria-label={`Delete ${n.name}`} onClick={() => void edit("delete", n.name)}>
                    Delete
                  </button>
                </>
              )}
            </div>
          </article>
        );
      })}
      <div className={styles.actions}>
        <button type="button" disabled={busy} onClick={() => open("new")}>
          New shared network…
        </button>
      </div>
      {dialog && (
        <NetworkDialog network={dialog === "new" ? null : dialog} projects={projects} busy={busy} onCancel={close}
          onSave={async (name, options) => {
            if (await edit(dialog === "new" ? "create" : "projects", name, options)) close();
          }} />
      )}
    </section>
  );
}

/** A new network, or who may join one that is there. */
function NetworkDialog({ network, projects, busy, onCancel, onSave }: {
  network: SharedNetwork | null;
  projects: readonly ProjectRule[];
  busy: boolean;
  onCancel(): void;
  onSave(name: string, options: Record<string, unknown>): void | Promise<void>;
}) {
  const [name, setName] = useState("");
  const [note, setNote] = useState("");
  const [internal, setInternal] = useState(false);
  const [ipv6, setIpv6] = useState(false);
  const [range, setRange] = useState({ subnet: "", gateway: "", ip_range: "" });
  const [picked, setPicked] = useState<ReadonlySet<string>>(new Set(network?.projects ?? []));
  const good = NET_NAME.test(name);
  const flip = (chat: string) =>
    setPicked((had) => {
      const next = new Set(had);
      if (!next.delete(chat)) next.add(chat);
      return next;
    });
  const save = () => {
    const chosen = { projects: [...picked] };
    if (network) return void onSave(network.name, chosen);
    const typed = Object.fromEntries(Object.entries(range).filter(([, v]) => v.trim()).map(([k, v]) => [k, v.trim()]));
    void onSave(name, { ...chosen, note: note.trim(), internal, ipv6, ...typed });
  };
  const field = (key: keyof typeof range, label: string, hint: string) => (
    <label>
      {label} <input type="text" value={range[key]} placeholder={hint} onChange={(e) => setRange({ ...range, [key]: e.target.value })} />
    </label>
  );
  return (
    <Ask title={network ? `Who may join ${network.name}` : "New shared network"} confirm={network ? "Save" : "Make it"} disabled={busy || (!network && !good)} onCancel={onCancel} onConfirm={save}>
      {!network && (
        <>
          <label>
            Name <input type="text" value={name} maxLength={31} placeholder="backstage" aria-invalid={!!name && !good} onChange={(e) => setName(e.target.value)} />
          </label>
          {name && !good && <p role="alert">1 to 31 lowercase letters, digits or '-', starting with a letter or digit.</p>}
          <label>
            Note <input type="text" value={note} maxLength={200} onChange={(e) => setNote(e.target.value)} />
          </label>
          <label>
            <input type="checkbox" checked={internal} onChange={(e) => setInternal(e.target.checked)} /> No internet on this network
          </label>
        </>
      )}
      <fieldset>
        <legend>Projects that may join</legend>
        {projects.map((p) => (
          <label key={p.chat_id}>
            <input type="checkbox" checked={picked.has(p.chat_id)} onChange={() => flip(p.chat_id)} /> {projectName(p)}
          </label>
        ))}
        {!projects.length && <span>No project has containers yet.</span>}
      </fieldset>
      {!network && (
        <details>
          <summary>Addresses</summary>
          {field("subnet", "Range", "automatic")}
          {field("gateway", "Gateway", "automatic")}
          {field("ip_range", "Containers get", "the whole range")}
          <label>
            <input type="checkbox" checked={ipv6} onChange={(e) => setIpv6(e.target.checked)} /> IPv6 as well
          </label>
        </details>
      )}
    </Ask>
  );
}

/** The range new networks come from, and what clashes with this PC's network or VPN now. */
function RangeCard({ shared, busy, save }: { shared: Extract<SharedAnswer, { ok: true }>; busy: boolean; save(subnet: string): Promise<boolean> }) {
  const [typed, setTyped] = useState("");
  const { clashes, offer, range } = shared;
  const submit = async (e: FormEvent) => {
    e.preventDefault();
    if (!busy && typed.trim() && (await save(typed.trim()))) setTyped("");
  };
  return (
    <section aria-label="Address range" className={styles.shared}>
      <h3>Address range</h3>
      <p className={styles.hint}>New networks get their addresses from {range || "a range Ducky's engine picks"}. Change it when it clashes with your company network or VPN.</p>
      {shared.vm_asleep && <p className={styles.hint}>The Linux VM sleeps, so its networks aren't checked now.</p>}
      {clashes.length > 0 && (
        <ul aria-label="Networks to make again">
          {clashes.map((c) => (
            <li key={`${c.network} ${c.subnet}`}>
              {c.with ? `${c.network} (${c.subnet}) clashes with ${c.with} of your network or VPN.` : `${c.network} (${c.subnet}) is outside the chosen range.`} {c.when}
            </li>
          ))}
        </ul>
      )}
      <form className={styles.actions} onSubmit={(e) => void submit(e)}>
        {offer && offer !== range && clashes.some((c) => c.with) && (
          <button type="button" disabled={busy} onClick={() => void save(offer)}>
            Use {offer}
          </button>
        )}
        <input type="text" value={typed} aria-label="Range for new networks" placeholder="10.213.0.0/16" onChange={(e) => setTyped(e.target.value)} />
        <button type="submit" disabled={busy || !typed.trim()}>
          Save range
        </button>
        {range && (
          <button type="button" disabled={busy} onClick={() => void save("")}>
            Automatic again
          </button>
        )}
      </form>
    </section>
  );
}

function PreviewDialog({
  preview,
  rows,
  dupes,
  onCancel,
  onConfirm,
}: {
  preview: Preview;
  rows: readonly NetworkRow[];
  dupes: ReadonlySet<string>;
  onCancel(): void;
  onConfirm(commandId: string, ids: string[]): void;
}) {
  let title: string;
  let body: ReactElement;
  let action: { label: string; command: string; ids: string[]; blocked?: boolean };
  if (preview.kind === "publish") {
    const s = preview.service;
    const pp = previewPort(s, rows);
    title = `Publish ${label(s, dupes)} on localhost`;
    body = (
      <>
        <p>
          Container port {s.containerPort} → 127.0.0.1:{pp.port}. The service is recreated to apply it; nothing is reserved until you confirm.
        </p>
        {pp.takenBy && (
          <p role="alert">
            Port {pp.wanted} is used by {label(pp.takenBy, dupes)} ({plainName(pp.takenBy.project)}); {pp.port} is the next free one.
          </p>
        )}
      </>
    );
    action = { label: `Recreate on ${pp.port}`, command: NETWORK_COMMANDS.publish, ids: [s.id, String(pp.port)] };
  } else if (preview.kind === "join") {
    const { net, project } = preview;
    const clashes = aliasCollisions(net, project, rows);
    const others = net.participants.filter((x) => x.project !== project);
    title = `Join ${net.name} as ${plainName(project)}`;
    body = (
      <>
        <p>
          {plainName(project)}'s services become reachable by name from {others.map((x) => plainName(x.project)).join(", ") || "no one yet"}. Each project joins for
          itself; the link is live only once all have joined.
        </p>
        {others.some((x) => !x.joined) && <p>Still waiting for {others.filter((x) => !x.joined).map((x) => plainName(x.project)).join(", ")}.</p>}
        {clashes.length > 0 && <p role="alert">Name collision: {clashes.join(", ")} already used on {net.name}. Rename an alias first.</p>}
      </>
    );
    action = { label: "Join", command: NETWORK_COMMANDS.join, ids: [net.id, project], blocked: clashes.length > 0 };
  } else {
    const { net, project } = preview;
    const ids = new Set(net.services.filter((s) => s.project === project).map((s) => s.id));
    const broken = net.services.filter((s) => s.project !== project && s.dependsOn.some((d) => ids.has(d)));
    title = `Leave ${net.name} as ${plainName(project)}`;
    body = (
      <>
        <p>{plainName(project)}'s services stop being reachable from the other projects on this network.</p>
        {broken.length > 0 && <p role="alert">These lose a dependency: {broken.map((s) => `${label(s, dupes)} (${plainName(s.project)})`).join(", ")}.</p>}
      </>
    );
    action = { label: "Leave", command: NETWORK_COMMANDS.leave, ids: [net.id, project] };
  }
  return (
    <div role="dialog" aria-modal="true" aria-label={title} className={styles.dialog} onKeyDown={(e) => e.key === "Escape" && onCancel()}>
      <h3>{title}</h3>
      {body}
      <div className={styles.actions}>
        <button type="button" autoFocus onClick={onCancel}>
          Cancel
        </button>
        <button type="button" disabled={action.blocked} onClick={() => onConfirm(action.command, action.ids)}>
          {action.label}
        </button>
      </div>
    </div>
  );
}

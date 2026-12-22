// Networks page: trace each service from its project or shared network to its
// localhost port. Previews (share, leave, publish) are computed from the listed
// rows only; nothing is joined, left or reserved until the person confirms.
import { useMemo, useRef, useState, type KeyboardEvent, type ReactElement } from "react";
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

export default function NetworksPage(p: SandboxPageProps) {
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
  if (!rows.length) return <p>No networks yet.</p>;

  const tabStop = focusId && order.some((s) => s.id === focusId) ? focusId : order[0]?.id;
  const shared = rows.filter((n) => n.kind === "shared");

  return (
    <div className={`${styles.page} ${p.narrow ? styles.narrow : ""}`}>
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

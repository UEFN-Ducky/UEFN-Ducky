import { useCallback, useEffect, useState } from "react";
import { setVisibleInterval } from "../utils/visibleInterval";
import { confirmFromHost, useConfirmModal } from "../contexts/ConfirmModalContext";
import { getApi } from "../hooks/usePanelApi";
import { Icons } from "../icons/Icons";
import type { SandboxProgram, SandboxStatus } from "../types/panel";

// Refresh while the section is open only; a closed section costs nothing.
const POLL_MS = 5000;

/** How the chat's sandbox is walled (S8.4): native walls, Ducky's Linux VM, turned off in
 * settings, or `false` with the reason in `walls_why`. */
export type SandboxWalls = "native" | "vm" | "off" | false;
export interface SandboxWallsInfo {
  walls?: SandboxWalls;
  walls_backend?: string;
  walls_why?: string;
  /** S3.13: the person allowed this Windows sandbox to serve on local ports (weaker walls). */
  local_servers?: boolean;
}
/** The person's own fixes for a 'Not walled' sandbox (S8.5, S5.4) and S3.13's local-servers
 * switch; never agent tools. */
interface WallsFixApi {
  walls_enable_wsl?(): Promise<{ ok: boolean; restart_needed?: boolean; error?: string }>;
  walls_allow_apparmor?(): Promise<{ ok: boolean; error?: string }>;
  walls_allow_local?(conv_id: string, on: boolean): Promise<{
    ok: boolean; local_servers?: boolean; restart?: string[]; error?: string;
  }>;
}

/** Windows native walls keep local ports closed; only they get the 'Allow local servers' switch. */
export const canAllowLocal = (w: SandboxWallsInfo) => w.walls === "native" && w.walls_backend === "processcontainer";
const LOCAL_OPEN = "Walls: local ports open";
const LOCAL_ASK = "Programs in this sandbox will be able to reach every local port on this PC. Allow?";

/** The person's 'Allow local servers' switch for one Windows sandbox (S3.13). Turning it on asks
 * first. A failure goes to `onError` (the caller's alert line) or its own, and the switch stays
 * as it was. */
export function LocalServersSwitch({ convId, on, onDone, onError }: {
  convId: string; on: boolean; onDone: () => void; onError?: (error: string) => void;
}) {
  const [checked, setChecked] = useState(on);
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const [error, setError] = useState("");
  useEffect(() => setChecked(on), [on]);
  const fail = (text: string) => (onError ? onError(text) : setError(text));
  const flip = async (next: boolean) => {
    if (next && !(await confirmFromHost({
      title: "Allow local servers?", message: LOCAL_ASK, confirmLabel: "Allow", danger: true,
    }).catch(() => false))) return;
    setBusy(true);
    setNote("");
    setError("");
    try {
      const got = await (getApi() as WallsFixApi | null | undefined)?.walls_allow_local?.(convId, next);
      if (!got) fail("This Ducky can't switch local servers yet.");
      else if (!got.ok) fail(got.error || "That didn't work.");
      else {
        setChecked(got.local_servers ?? next);
        if (got.restart?.length) setNote(`Restart ${got.restart.join(", ")} to use it`);
      }
    } catch (e) {
      fail(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
      onDone();
    }
  };
  return (
    <span className="sandbox-local-servers">
      <label className="sandbox-local-servers-switch">
        <input type="checkbox" role="switch" checked={checked} disabled={busy}
          onChange={(e) => void flip(e.target.checked)} />
        Allow local servers
      </label>
      {note ? <span className="sandbox-walls-note" role="status">{note}</span> : null}
      {error ? <span className="sandbox-walls-note is-error" role="alert">{error}</span> : null}
    </span>
  );
}

const BADGE: Record<"native" | "vm" | "off" | "none", string> = {
  native: "Walled",
  vm: "Walled · Linux VM",
  off: "Walls off",
  none: "Not walled",
};

/** Which fix button a 'Not walled' reason gets: the WSL one (S8.5) or the AppArmor one (S5.4). */
export function wallsFix(why: string | undefined): "wsl" | "apparmor" | null {
  const text = why ?? "";
  if (/apparmor/i.test(text)) return "apparmor";
  if (/\bWSL\b/.test(text) && !/wsl --update/i.test(text)) return "wsl";
  return null;
}

/** The person's fix for an unwalled sandbox: 'Turn on WSL' or 'Allow Ducky's sandbox rule'.
 * Shared with the Apps menu; `onDone` re-reads the status after any answer. */
export function WallsFixButton({ fix, onDone }: { fix: "wsl" | "apparmor"; onDone: () => void }) {
  const [busy, setBusy] = useState(false);
  const [note, setNote] = useState("");
  const run = async () => {
    const api = getApi() as WallsFixApi | null | undefined;
    setBusy(true);
    setNote("");
    try {
      const got = fix === "wsl" ? await api?.walls_enable_wsl?.() : await api?.walls_allow_apparmor?.();
      if (got && !got.ok) setNote(got.error || "That didn't work.");
      else if (got && "restart_needed" in got && got.restart_needed) setNote("Restart Windows to finish.");
    } catch (e) {
      setNote(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
      onDone();
    }
  };
  return (
    <>
      <button type="button" className="settings-btn sandbox-walls-fix" disabled={busy} onClick={() => void run()}>
        {fix === "wsl" ? "Turn on WSL" : "Allow Ducky's sandbox rule"}
      </button>
      {note ? <div className="sandbox-walls-note" role="status">{note}</div> : null}
    </>
  );
}

/** One badge for the sandbox's walls, the reason under 'Not walled' and its fix button. */
function WallsBadge({ convId, status, onFixed }: { convId: string; status: SandboxWallsInfo; onFixed: () => void }) {
  if (status.walls === undefined) return null;
  const local = canAllowLocal(status) && status.local_servers === true;
  const kind = local ? "local" : status.walls === false ? "none" : status.walls;
  const label = kind === "local" ? LOCAL_OPEN : BADGE[kind];
  const tip = kind === "local"
    ? status.walls_why || "Programs in this sandbox can reach every local port on this PC."
    : status.walls_backend ? `${label} (${status.walls_backend})` : label;
  const fix = kind === "none" ? wallsFix(status.walls_why) : null;
  return (
    <div className={`sandbox-walls sandbox-walls--${kind}${kind === "local" ? " is-warning" : ""}`}>
      <span className="sandbox-walls-badge" aria-label={label} title={tip}>
        <Icons.Shield /> {label}
      </span>
      {kind === "none" && status.walls_why ? <div className="sandbox-walls-why">{status.walls_why}</div> : null}
      {fix ? <WallsFixButton fix={fix} onDone={onFixed} /> : null}
      {canAllowLocal(status) ? <LocalServersSwitch convId={convId} on={local} onDone={onFixed} /> : null}
    </div>
  );
}

/** Ports to open for a program: S3.7's `open_ports` (reachable from outside the walls; an
 * empty list = no way in) when the backend sends them, else the ports it listens on. */
function programPorts(p: SandboxProgram & { open_ports?: number[] }): number[] {
  if (p.open_ports) return p.open_ports.slice(0, 3);
  return [...new Set([...Object.values(p.ports ?? {}), ...(p.listening ?? [])])].slice(0, 3);
}

/** The chat's sandbox: size, running programs (with Stop and their ports), the pictures an
 * agent took as evidence, Open folder and Delete. Hidden until the chat has a sandbox. */
export function SandboxSection({ convId }: { convId: string }) {
  const { confirm } = useConfirmModal();
  const [status, setStatus] = useState<(SandboxStatus & SandboxWallsInfo) | null>(null);
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState("");

  const refresh = useCallback(async () => {
    const api = getApi();
    if (!api?.sandbox_status || !convId) return;
    try {
      setStatus(await api.sandbox_status(convId));
    } catch {
      setStatus(null);
    }
  }, [convId]);

  useEffect(() => {
    void refresh();
  }, [refresh]);

  useEffect(() => {
    if (!open) return;
    return setVisibleInterval(() => void refresh(), POLL_MS);
  }, [open, refresh]);

  if (!status?.ok || !status.exists) return null;

  const programs = status.programs ?? [];
  const stop = async (pid: number) => {
    setBusy(`stop-${pid}`);
    await getApi()?.sandbox_stop_program?.(convId, pid);
    setBusy("");
    void refresh();
  };
  const remove = async () => {
    const ok = await confirm({
      title: "Delete this chat's sandbox?",
      message: "Stops its programs, removes its worktrees and deletes everything in it. Your projects don't change.",
      confirmLabel: "Delete sandbox",
      danger: true,
    });
    if (!ok) return;
    setBusy("delete");
    await getApi()?.sandbox_delete?.(convId);
    setBusy("");
    void refresh();
  };
  // front: the person's own click brings the Browser tab up (an agent's open stays behind their tab).
  const openPort = (port: number) =>
    void getApi()?.plugin_call?.("browser", "open_page", { url: `localhost:${port}`, front: true });

  return (
    <section className="context-usage-panel-accordion-section sandbox-section">
      <button type="button" onClick={() => setOpen((v) => !v)} className="context-usage-panel-accordion-toggle">
        <span className={`context-usage-panel-accordion-chevron${open ? " context-usage-panel-accordion-chevron--expanded" : ""}`}>
          <Icons.ChevronDown />
        </span>
        <span className="context-usage-panel-accordion-title">Sandbox</span>
        <span className="context-usage-panel-accordion-summary">
          {programs.length ? `${programs.length} running · ` : ""}
          {status.size_mb ?? 0} MB
        </span>
      </button>
      <WallsBadge convId={convId} status={status} onFixed={() => void refresh()} />
      {open ? (
        <div className="context-usage-panel-accordion-body sandbox-section-body">
          {status.size_warning ? (
            <div className="sandbox-section-warning">Over 5 GB: delete it when you are done.</div>
          ) : null}
          {programs.length ? (
            <ul className="sandbox-section-list">
              {programs.map((p) => (
                <li key={p.pid} className="sandbox-section-row">
                  <span className="sandbox-section-name" title={(p.command ?? []).join(" ")}>{p.name}</span>
                  <span className="sandbox-section-meta">
                    {p.memory_mb != null ? `${p.memory_mb} MB` : ""}
                    {p.cpu_percent ? ` · ${p.cpu_percent}% CPU` : ""}
                  </span>
                  {programPorts(p).map((port) => (
                    <button key={port} type="button" className="sandbox-section-chip" onClick={() => openPort(port)}
                      title={`Open localhost:${port} in the Browser tab`}>
                      :{port}
                    </button>
                  ))}
                  <button type="button" className="sandbox-section-chip" disabled={busy === `stop-${p.pid}`}
                    onClick={() => void stop(p.pid)}>
                    Stop
                  </button>
                </li>
              ))}
            </ul>
          ) : (
            <div className="sandbox-section-empty">Nothing running.</div>
          )}
          {status.pictures?.length ? (
            <div className="sandbox-section-pictures">
              {status.pictures.map((pic) => (
                <img key={pic.path} src={pic.media_url} alt="Sandbox evidence" loading="lazy" />
              ))}
            </div>
          ) : null}
          <div className="sandbox-section-actions">
            <button type="button" className="settings-btn" onClick={() => void getApi()?.sandbox_open_folder?.(convId)}>
              <Icons.Folder /> Open folder
            </button>
            {programs.length > 1 ? (
              <button type="button" className="settings-btn" onClick={() => void stop(0)}>Stop all</button>
            ) : null}
            <button type="button" className="settings-btn is-danger" disabled={busy === "delete"} onClick={() => void remove()}>
              <Icons.Trash /> Delete
            </button>
          </div>
        </div>
      ) : null}
    </section>
  );
}

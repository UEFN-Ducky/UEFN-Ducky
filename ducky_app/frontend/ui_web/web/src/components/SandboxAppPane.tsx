import { type JSX, useCallback, useEffect, useRef, useState } from "react";
import { getApi } from "../hooks/usePanelApi";
import { Icons } from "../icons/Icons";
import { openSandboxAppWindow, parseSandboxAppTabId } from "../navigation/openSandboxAppTab";
import { requestOpenSandboxTab } from "../navigation/openSandboxTab";
import type { SandboxApp } from "../types/panel";
import { stopKey, useStopping } from "../utils/sandboxStopping";
import { setVisibleInterval } from "../utils/visibleInterval";
import { setZen, useZen } from "../utils/zen";

const POLL_MS = 5000;
/** The app may run its scripts and keep its own data. It may not move Ducky's window to another
 *  page, open windows, or stop everything with a dialog: those are left out. */
const FRAME_SANDBOX = "allow-scripts allow-same-origin allow-forms allow-pointer-lock";

type Row = SandboxApp & { kind?: string; open_ports?: number[] };

/** One sandbox app, filling its tab. */
export function SandboxAppPane({ tabId, title, visible, ownWindow }: {
  tabId: string;
  title: string;
  visible: boolean;
  /** It is in a window of its own already. */
  ownWindow: boolean;
}) {
  const app = parseSandboxAppTabId(tabId);
  const { conv_id = "", kind = "", name = "" } = app ?? {};
  /** undefined: not asked yet; null: its sandbox is gone. */
  const [row, setRow] = useState<Row | null | undefined>(undefined);
  const [round, setRound] = useState(0);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState("");
  const [alone, setAlone] = useState(false);
  const frameRef = useRef<HTMLIFrameElement>(null);
  const zen = useZen();

  const refresh = useCallback(async () => {
    const got = await Promise.resolve(getApi()?.sandbox_apps?.()).catch(() => null);
    if (!got?.ok) return; // no answer says nothing about the app: keep what is on screen
    setRow((got.apps as Row[] | undefined)?.find((a) => a.conv_id === conv_id && a.name === name && (a.kind || "app") === kind) ?? null);
  }, [conv_id, kind, name]);

  useEffect(() => {
    if (!visible) return;
    void refresh();
    return setVisibleInterval(() => void refresh(), POLL_MS);
  }, [visible, refresh]);

  useEffect(() => {
    if (!zen || !visible) setAlone(false);
  }, [zen, visible]);

  const stopping = useStopping().has(stopKey(conv_id, name)) && !!row?.running;
  const port = row?.running && !stopping ? (row.open_ports ?? row.ports ?? [])[0] : undefined;
  // Its keys go to the app at once, as in a program of its own.
  useEffect(() => {
    if (visible && port) frameRef.current?.focus();
  }, [visible, port, round]);

  const start = async () => {
    setBusy(true);
    setProblem("");
    const got = await Promise.resolve(getApi()?.sandbox_relaunch?.(conv_id, name)).catch((e: Error) => ({ ok: false, error: e.message }));
    if (got && !got.ok) setProblem(got.error || "It didn't start.");
    setBusy(false);
    void refresh();
  };
  const enterZen = () => {
    setAlone(true);
    setZen(true);
    frameRef.current?.focus();
  };

  if (!port) {
    const text = row === undefined ? "Looking for the app…"
      : row === null ? "This app's sandbox is gone."
      : stopping ? `${title} is stopping…`
      : row.running ? "It runs, but its port can't be reached from this PC."
      : `${title} is stopped.`;
    return (
      <div className="sandbox-app-pane is-empty">
        <p>{text}</p>
        {problem ? <p role="alert">{problem}</p> : null}
        {row ? (
          <div className="sandbox-app-pane-actions">
            {!row.running && kind === "app" ? (
              <button type="button" className="sandbox-tab__btn" disabled={busy} onClick={() => void start()}><Icons.Play /> Run</button>
            ) : null}
            {ownWindow ? null : (
              <button type="button" className="sandbox-tab__btn" onClick={() => requestOpenSandboxTab({ conv_id, name })}>
                <Icons.Grid /> Show in Sandbox
              </button>
            )}
          </div>
        ) : null}
      </div>
    );
  }

  const button = (label: string, icon: JSX.Element, onClick: () => void) => (
    <button type="button" className="icon-btn no-drag" title={label} aria-label={label} onClick={onClick}>{icon}</button>
  );
  return (
    <div className={`sandbox-app-pane${alone ? " is-alone" : ""}`}>
      <div className="sandbox-app-pane-bar">
        <span className="sandbox-app-pane-name">{title}</span>
        {button("Load again", <Icons.Refresh />, () => setRound((n) => n + 1))}
        {button("Open in your browser (some apps only show there)", <Icons.Globe />,
          () => void getApi()?.open_external_url?.(`http://localhost:${port}`))}
        {ownWindow ? null : button("Open in its own window", <Icons.WindowRestore />,
          () => openSandboxAppWindow({ conv_id, kind, name }, title))}
        {button("Zen mode: only this app, on the whole screen. Leave at the top edge.", <Icons.FullScreen />, enterZen)}
      </div>
      <iframe
        key={`${port}:${round}`}
        ref={frameRef}
        className="sandbox-app-pane-frame"
        title={title}
        src={`http://localhost:${port}/`}
        sandbox={FRAME_SANDBOX}
        allow="fullscreen; autoplay; clipboard-write"
        referrerPolicy="no-referrer"
      />
    </div>
  );
}

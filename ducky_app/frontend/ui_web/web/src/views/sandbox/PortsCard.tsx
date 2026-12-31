// The ports of one container: which ones open on this PC, how each was opened, and
// the person's own switches (open here, open to the home network for an hour).
import { useCallback, useEffect, useState } from "react";
import { copyTextOrThrow } from "../../utils/copyText";
import { setVisibleInterval } from "../../utils/visibleInterval";
import { qrPath } from "./portQr";
import styles from "./PortsCard.module.css";

export type PortAction = "list" | "open" | "close" | "lan_open" | "lan_close";

/** A port the home network reaches now. */
export interface PortLan {
  url: string;
  closes_at_ms: number;
}

export interface PortRow {
  /** The port inside the container. */
  port: number;
  /** The port on 127.0.0.1; null = not open on this PC. */
  pc_port: number | null;
  /** `create`: set when the container was made; `tab`: opened here; `agent`: opened by an agent. */
  how: "create" | "tab" | "agent" | null;
  /** Why it opened on another port of this PC than before. */
  note?: string | null;
  /** null = the container couldn't be asked. */
  listening: boolean | null;
  /** The service's link by name. */
  name: string | null;
  /** An agent asked for the home network. */
  asked: boolean;
  lan: PortLan | null;
}

export type PortsReply = { ok: true; service: string; running: boolean; ports: PortRow[] } | { ok: false; error: string; fix?: string };

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface PortsCardApi {
  rowId: string;
  /** `sandbox_open_port(action, rowId, port)`; every action answers the whole list. */
  call(action: PortAction, port?: number): Promise<PortsReply>;
}

const HOW = { create: "Set when it was made", tab: "Opened here", agent: "Opened by an agent" } as const;
/** While the home network reaches a port, how often the card looks whether it still does. */
const WATCH_MS = 15_000;

const clock = (ms: number) => new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });

function PhoneCode({ url }: { url: string }) {
  const code = qrPath(url);
  if (!code) return null;
  return (
    <svg className={styles.code} role="img" aria-label={`QR code for ${url}`} viewBox={`-4 -4 ${code.size + 8} ${code.size + 8}`} shapeRendering="crispEdges">
      <rect x={-4} y={-4} width={code.size + 8} height={code.size + 8} fill="#fff" />
      <path d={code.d} fill="#000" />
    </svg>
  );
}

export default function PortsCard({ api }: { api: PortsCardApi }) {
  const [reply, setReply] = useState<Extract<PortsReply, { ok: true }> | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [copied, setCopied] = useState("");
  const { rowId } = api;

  const run = useCallback(
    async (action: PortAction, port?: number) => {
      const got = await api.call(action, port).catch((e: unknown) => ({ ok: false as const, error: String(e), fix: undefined }));
      if (got.ok) setReply(got);
      setError(got.ok ? "" : [got.error, got.fix].filter(Boolean).join(" "));
    },
    // The adapter may be a new object on each render: the row decides.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [rowId],
  );
  const click = async (action: PortAction, port: number) => {
    setBusy(true);
    await run(action, port);
    setBusy(false);
  };
  const copy = async (text: string) => {
    try {
      await copyTextOrThrow(text);
      setCopied(text);
    } catch {
      setError(`Could not copy ${text}.`);
    }
  };

  useEffect(() => {
    setReply(null);
    void run("list");
  }, [run]);

  const shared = reply?.ports.some((p) => p.lan) ?? false;
  useEffect(() => {
    if (!shared) return;
    return setVisibleInterval(() => void run("list"), WATCH_MS);
  }, [shared, run]);

  return (
    <section aria-label="Ports" className={styles.card}>
      <h3>Ports</h3>
      {error && <p role="alert">{error}</p>}
      {!reply && !error && <p role="status">Loading ports…</p>}
      {reply && !reply.ports.length && <p>{reply.running ? "Nothing listens on a port." : "It isn't running."}</p>}
      <ul>
        {reply?.ports.map((p) => {
          const address = `127.0.0.1:${p.pc_port}`;
          return (
            <li key={p.port} data-testid={`port-${p.port}`}>
              <div className={styles.line}>
                <strong>{p.port}</strong>
                {p.pc_port != null ? <span className={styles.chip}>{address}</span> : <span className={styles.off}>Not open on this PC</span>}
                {p.name && <span className={styles.name}>{p.name}</span>}
                {p.how && <span className={styles.how}>{HOW[p.how]}</span>}
                {p.lan && <span className={styles.home}>Home network</span>}
                <span className={styles.buttons}>
                  {p.pc_port != null && (
                    <>
                      <a href={`http://${address}`} target="_blank" rel="noreferrer">
                        Open
                      </a>
                      <button type="button" onClick={() => void copy(address)}>
                        {copied === address ? "Copied" : "Copy"}
                      </button>
                      {p.how !== "create" && (
                        <button type="button" disabled={busy} onClick={() => void click("close", p.port)}>
                          Close
                        </button>
                      )}
                      {!p.lan && (
                        <button type="button" disabled={busy} onClick={() => void click("lan_open", p.port)}>
                          Open to home network for 1 hour
                        </button>
                      )}
                    </>
                  )}
                  {p.pc_port == null && p.listening && (
                    <button type="button" disabled={busy} onClick={() => void click("open", p.port)}>
                      Open on this PC
                    </button>
                  )}
                </span>
              </div>
              {p.note && <p className={styles.asked}>{p.note}</p>}
              {p.asked && !p.lan && <p className={styles.asked}>An agent asks to open this port to your home network.</p>}
              {p.lan && (
                <div className={styles.lan}>
                  <PhoneCode url={p.lan.url} />
                  <p>
                    {reply.service} on <b>{p.lan.url}</b>, closes at {clock(p.lan.closes_at_ms)}
                  </p>
                  <span className={styles.buttons}>
                    <button type="button" onClick={() => void copy(p.lan!.url)}>
                      {copied === p.lan.url ? "Copied" : "Copy address"}
                    </button>
                    <button type="button" disabled={busy} onClick={() => void click("lan_close", p.port)}>
                      Close to home network
                    </button>
                  </span>
                </div>
              )}
            </li>
          );
        })}
      </ul>
    </section>
  );
}

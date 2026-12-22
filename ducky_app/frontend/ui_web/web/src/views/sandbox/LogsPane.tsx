// Live logs for one sandbox row (an app, a container or a stack's service).
// Loads the end on show, then asks for what is new once a second while the row
// runs, the pane is visible and Follow is on. Text is rendered as text, never HTML.
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Icons } from "../../icons/Icons";
import type { SandboxLogLine } from "../../types/panel";
import styles from "./LogsPane.module.css";

export const MAX_LOG_LINES = 5000;
export const LOG_POLL_MS = 1000;
export const LOG_RESTARTED_TEXT = "log started over";

export type LogsRowKind = "app" | "container" | "service" | "stack";

/** One `sandbox_logs` ask. First ask: `offset: -1` (the end). Later: `next`, or `since` (last line's `at`). */
export interface LogsRequest {
  rowId: string;
  service?: string;
  offset?: -1;
  next?: string;
  since?: number;
}

export interface LogsChunk {
  lines: SandboxLogLine[];
  /** Cursor for the next ask; absent or null = ask with `since`. */
  next?: string | null;
  /** The log file was rotated or the row restarted: the view adds a divider. */
  restarted?: boolean;
}

export type LogsReply = ({ ok: true } & LogsChunk) | { ok: false; error: string };

export interface LogsPaneProps {
  rowId: string;
  kind: LogsRowKind;
  /** The row is running: only then the pane keeps asking. */
  running: boolean;
  /** The Logs pane is on screen (the tab is open). Defaults to true. */
  visible?: boolean;
  /** A stack's services; the first is picked. */
  services?: readonly string[];
  fetchLogs(req: LogsRequest, signal: AbortSignal): Promise<LogsReply>;
}

interface ViewLine {
  key: number;
  text: string;
  stream: SandboxLogLine["stream"] | "divider";
}

/** A line that says it is a warning or an error is drawn as one, whichever stream it came on. */
export function logTone(text: string): "warn" | "error" | undefined {
  const head = text.slice(0, 80);
  if (/\b(error|fatal|panic|critical)\b/i.test(head)) return "error";
  return /\bwarn(ing)?\b/i.test(head) ? "warn" : undefined;
}

const AT_END_SLACK_PX = 4;

function isAtEnd(el: HTMLElement): boolean {
  return el.scrollHeight - el.scrollTop - el.clientHeight <= AT_END_SLACK_PX;
}

export default function LogsPane({ rowId, kind, running, visible = true, services, fetchLogs }: LogsPaneProps) {
  const [lines, setLines] = useState<ViewLine[]>([]);
  const [follow, setFollow] = useState(true);
  const [wrap, setWrap] = useState(false);
  const [filter, setFilter] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [retry, setRetry] = useState(0);
  const [loaded, setLoaded] = useState(false);
  const [service, setService] = useState<string | undefined>(services?.[0]);

  const keyRef = useRef(0);
  const nextRef = useRef<string | null>(null);
  const sinceRef = useRef<number | undefined>(undefined);
  const busyRef = useRef(false);
  const atEndRef = useRef(true);
  const preRef = useRef<HTMLPreElement>(null);
  const fetchRef = useRef(fetchLogs);
  fetchRef.current = fetchLogs;

  // Keep the picked service valid when the stack's services change.
  const serviceKey = services?.join("\u0000") ?? "";
  useEffect(() => {
    setService((cur) => (services && cur !== undefined && services.includes(cur) ? cur : services?.[0]));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [serviceKey]);
  const activeService = kind === "stack" ? service : undefined;

  const append = useCallback((chunk: LogsChunk, replace: boolean) => {
    const add: ViewLine[] = [];
    if (chunk.restarted && !replace) add.push({ key: ++keyRef.current, text: LOG_RESTARTED_TEXT, stream: "divider" });
    for (const l of chunk.lines) add.push({ key: ++keyRef.current, text: l.text, stream: l.stream });
    if (chunk.next) nextRef.current = chunk.next;
    else nextRef.current = null;
    const last = chunk.lines[chunk.lines.length - 1];
    if (last) sinceRef.current = last.at;
    if (replace) {
      setLines(add.slice(-MAX_LOG_LINES));
    } else if (add.length) {
      setLines((cur) => {
        const merged = cur.concat(add);
        return merged.length > MAX_LOG_LINES ? merged.slice(merged.length - MAX_LOG_LINES) : merged;
      });
    }
  }, []);

  // On show (and on Retry, row or service change): load the end.
  useEffect(() => {
    if (!visible) return;
    const ac = new AbortController();
    nextRef.current = null;
    sinceRef.current = undefined;
    atEndRef.current = true;
    setLoaded(false);
    setError(null);
    busyRef.current = true;
    const req: LogsRequest = { rowId, offset: -1 };
    if (activeService !== undefined) req.service = activeService;
    fetchRef.current(req, ac.signal).then(
      (reply) => {
        if (ac.signal.aborted) return;
        busyRef.current = false;
        if (!reply.ok) {
          setError(reply.error);
          return;
        }
        append(reply, true);
        setLoaded(true);
      },
      (e: Error) => {
        if (ac.signal.aborted) return;
        busyRef.current = false;
        setError(e?.message || String(e));
      },
    );
    return () => {
      ac.abort();
      busyRef.current = false;
    };
  }, [rowId, activeService, visible, retry, append]);

  // While running, visible and following: ask for what is new, one ask at a time.
  const polling = visible && running && follow && loaded && error === null;
  useEffect(() => {
    if (!polling) return;
    const ac = new AbortController();
    const tick = () => {
      if (busyRef.current || ac.signal.aborted) return;
      if (typeof document !== "undefined" && document.hidden) return;
      const req: LogsRequest = { rowId };
      if (activeService !== undefined) req.service = activeService;
      if (nextRef.current) req.next = nextRef.current;
      else if (sinceRef.current !== undefined) req.since = sinceRef.current;
      busyRef.current = true;
      fetchRef.current(req, ac.signal).then(
        (reply) => {
          if (ac.signal.aborted) return;
          busyRef.current = false;
          if (!reply.ok) setError(reply.error);
          else append(reply, false);
        },
        (e: Error) => {
          if (ac.signal.aborted) return;
          busyRef.current = false;
          setError(e?.message || String(e));
        },
      );
    };
    const id = setInterval(tick, LOG_POLL_MS);
    return () => {
      clearInterval(id);
      ac.abort();
      busyRef.current = false;
    };
  }, [polling, rowId, activeService, append]);

  const shown = useMemo(() => {
    const q = filter.trim().toLowerCase();
    if (!q) return lines;
    return lines.filter((l) => l.stream === "divider" || l.text.toLowerCase().includes(q));
  }, [lines, filter]);

  // Scroll to the end only when the person is already there.
  useLayoutEffect(() => {
    const el = preRef.current;
    if (el && atEndRef.current) el.scrollTop = el.scrollHeight;
  }, [shown]);

  const onScroll = () => {
    const el = preRef.current;
    if (el) atEndRef.current = isAtEnd(el);
  };

  const onCopy = () => {
    const text = shown.map((l) => l.text).join("\n");
    void navigator.clipboard?.writeText(text);
  };

  return (
    <section className={styles.pane} aria-label="Logs">
      <div className={styles.toolbar} role="toolbar" aria-label="Log controls">
        {kind === "stack" && services && services.length > 0 && (
          <label className={styles.service}>
            <span className={styles.hidden}>Service</span>
            <select value={service ?? ""} onChange={(e) => setService(e.target.value)}>
              {services.map((s) => (
                <option key={s} value={s}>
                  {s}
                </option>
              ))}
            </select>
          </label>
        )}
        <label className={styles.find}>
          <Icons.Search />
          <input
            className={styles.filter}
            type="search"
            placeholder="Filter lines…"
            aria-label="Filter lines"
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
          />
        </label>
        <span className={styles.spacer} />
        {running && (
          <label className={`${styles.toggle} ${styles.follow}`}>
            <input type="checkbox" checked={follow} onChange={(e) => setFollow(e.target.checked)} />
            <i aria-hidden="true" />
            Follow
          </label>
        )}
        <label className={styles.toggle}>
          <input type="checkbox" checked={wrap} onChange={(e) => setWrap(e.target.checked)} />
          Wrap
        </label>
        <button type="button" className={styles.toggle} onClick={onCopy}>
          <Icons.Copy /> Copy
        </button>
        <button type="button" className={styles.toggle} onClick={() => setLines([])}>
          Clear
        </button>
      </div>
      {error !== null ? (
        <div className={styles.error} role="alert">
          <span>{error}</span>
          <button type="button" onClick={() => setRetry((n) => n + 1)}>
            Retry
          </button>
        </div>
      ) : (
        <pre
          ref={preRef}
          className={`${styles.log}${wrap ? ` ${styles.wrap}` : ""}`}
          data-no-translate=""
          data-testid="logs-text"
          onScroll={onScroll}
        >
          {shown.map((l) => (
            <span
              key={l.key}
              className={l.stream === "divider" ? styles.divider : l.stream === "stderr" ? styles.stderr : undefined}
              data-stream={l.stream}
              data-tone={l.stream === "divider" ? undefined : logTone(l.text)}
            >
              {l.text}
              {"\n"}
            </span>
          ))}
        </pre>
      )}
    </section>
  );
}

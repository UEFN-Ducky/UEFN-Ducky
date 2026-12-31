// Live logs for one sandbox row (an app, a container or a stack's service).
// Loads the end on show, then asks for what is new once a second while the row
// runs, the pane is visible and Follow is on. Text is rendered as text, never HTML.
import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type KeyboardEvent, type ReactNode } from "react";
import { getApi } from "../../hooks/usePanelApi";
import { Icons } from "../../icons/Icons";
import type { SandboxLogLine } from "../../types/panel";
import { copyText } from "../../utils/copyText";
import { logRow } from "./plainName";
import styles from "./LogsPane.module.css";

export const MAX_LOG_LINES = 5000;
export const LOG_POLL_MS = 1000;
export const LOG_RESTARTED_TEXT = "log started over";

export type LogsRowKind = "app" | "container" | "service" | "stack";

/** A log line; `timed: false` = the log keeps no time for it (`at` is when Ducky read it). `at` is in seconds. */
export type LogLine = SandboxLogLine & { timed?: boolean };

/** One `sandbox_logs` ask. First ask: `offset: -1` (the end). Later: `next`, or `since` (last line's `at`). */
export interface LogsRequest {
  rowId: string;
  service?: string;
  offset?: -1;
  next?: string;
  since?: number;
  /** The panel call's `since`: a span back from now (`42m`) or a date with time and zone. */
  from?: string;
  /** The panel call's `until`, written the same way. */
  until?: string;
}

export interface LogsChunk {
  lines: LogLine[];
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
  /** Writes the log to a file the person picks. Defaults to `sandbox_log_save`. */
  saveLog?(req: LogSaveRequest, signal: AbortSignal): Promise<LogSaveReply>;
}

export interface ViewLine {
  key: number;
  text: string;
  stream: SandboxLogLine["stream"] | "divider";
  at: number;
  timed?: boolean;
}

// ── Saving to a file ─────────────────────────────────────────────────────────

export interface LogSaveRequest {
  /** Empty when only `lines` are saved. */
  rowId: string;
  service?: string;
  /** The file name the save box suggests. */
  name?: string;
  times: boolean;
  from?: string;
  until?: string;
  /** These lines only, as shown; absent = the whole log. */
  lines?: string[];
}

export type LogSaveReply = { ok: true; cancelled?: boolean; path?: string; lines?: number; bytes?: number } | { ok: false; error: string };

interface SaveJobAnswer {
  ok: boolean;
  error?: string;
  job?: { id: string; state: "running" | "done" | "cancelled" | "failed"; error?: string; path?: string; lines?: number; bytes?: number };
}

/** `sandbox_log_save(row_id, options)` answers a job at once (the save box may stay open for
 *  minutes); this asks for it until it ended. */
export async function followLogSave(
  call: (rowId: string, options: Record<string, unknown>) => Promise<unknown>,
  req: LogSaveRequest,
  signal: AbortSignal,
  waitMs = 500,
): Promise<LogSaveReply> {
  const { rowId, from, ...rest } = req;
  let answer = (await call(rowId, from ? { ...rest, since: from } : rest)) as SaveJobAnswer | null | undefined;
  for (;;) {
    if (!answer?.ok || !answer.job) return { ok: false, error: answer?.error || "The log was not saved." };
    const { id, state, error, path, lines, bytes } = answer.job;
    if (state === "failed") return { ok: false, error: error || "The log was not saved." };
    if (state === "cancelled") return { ok: true, cancelled: true };
    if (state === "done") return { ok: true, path, lines, bytes };
    await new Promise((done) => setTimeout(done, waitMs));
    if (signal.aborted) return { ok: true, cancelled: true };
    answer = (await call(rowId, { job: id })) as SaveJobAnswer | null | undefined;
  }
}

export function panelSaveLog(req: LogSaveRequest, signal: AbortSignal): Promise<LogSaveReply> {
  const save = (getApi() as unknown as { sandbox_log_save?: (rowId: string, options: unknown) => Promise<unknown> } | null)?.sandbox_log_save;
  if (typeof save !== "function") return Promise.resolve({ ok: false, error: "This Ducky can't save logs yet. Update Ducky." });
  const { service, ...rest } = req;
  return followLogSave((rowId, options) => save(rowId, options), { ...rest, rowId: logRow({ rowId: req.rowId, service }) }, signal);
}

/** "Saved 310,000 lines (48 MB) to shop-api.log". */
export function savedText(r: Extract<LogSaveReply, { ok: true }>): string {
  if (r.cancelled) return "";
  const mb = (r.bytes ?? 0) / (1024 * 1024);
  const size = mb >= 1 ? `${Math.round(mb)} MB` : `${Math.ceil((r.bytes ?? 0) / 1024)} KB`;
  const file = (r.path ?? "").split(/[\\/]/).pop() || "the file";
  return `Saved ${(r.lines ?? 0).toLocaleString("en-US")} lines (${size}) to ${file}`;
}

// ── Times ────────────────────────────────────────────────────────────────────

const two = (n: number) => String(n).padStart(2, "0");

/** A line's time in the person's own time zone: `11:02:03`, with the day in front when it isn't today. */
export function lineTime(line: Pick<ViewLine, "at" | "timed">, now = new Date()): string {
  if (line.timed === false || !line.at) return "--:--:--";
  const d = new Date(line.at * 1000);
  const clock = `${two(d.getHours())}:${two(d.getMinutes())}:${two(d.getSeconds())}`;
  return d.toDateString() === now.toDateString() ? clock : `${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())} ${clock}`;
}

export const BAD_WHEN = "Write a span like 42m or 1h30m, or a date with time like 2026-12-24 11:02.";

/** What goes into the request for a From or Until entry: "" for none, null when it is no time.
 *  A date is the person's own time; it is sent with its zone. */
export function parseWhen(entry: string): string | null {
  const text = entry.trim();
  if (!text || /^(\d{1,8}[smhd])+$/.test(text)) return text;
  if (!/^\d{4}-\d\d-\d\d[ T]\d\d:\d\d(:\d\d(\.\d+)?)?(Z|[+-]\d\d:\d\d)?$/.test(text)) return null;
  const at = new Date(text.replace(" ", "T"));
  return Number.isNaN(at.getTime()) ? null : at.toISOString();
}

// ── Searching ────────────────────────────────────────────────────────────────

export interface FindOptions {
  regex: boolean;
  matchCase: boolean;
}

/** Characters of a line that are searched, matches kept, and the time one search may take. */
const SEARCH_CHARS = 2000;
const MAX_MATCHES = 20_000;
const SEARCH_MS = 200;

/** A repeated group that itself repeats or branches, like `(a+)+` or `(a|aa)*`: a browser can
 *  need years for one short line of it, and nothing can stop it once it runs. */
export function runsAway(source: string): boolean {
  const groups: boolean[] = [];
  let inClass = false;
  let closed: boolean | null = null; // the group that ended just before this character
  for (let i = 0; i < source.length; i++) {
    const c = source[i];
    const group = closed;
    closed = null;
    if (c === "\\") i++;
    else if (inClass) inClass = c !== "]";
    else if (c === "[") inClass = true;
    else if (c === "(") groups.push(false);
    else if (c === ")") {
      closed = groups.pop() ?? false;
      if (closed && groups.length) groups[groups.length - 1] = true;
    } else if (c === "*" || c === "+" || (c === "{" && /^\{\d+(,\d*)?\}/.test(source.slice(i)))) {
      if (group) return true;
      if (groups.length) groups[groups.length - 1] = true;
    } else if (c === "|" && groups.length) groups[groups.length - 1] = true;
  }
  return false;
}

/** The search as a RegExp; `error` says what is wrong with a regex that can't run. */
export function compileFind(query: string, opts: FindOptions): { re: RegExp | null; error: string | null } {
  const text = opts.regex ? query : query.trim();
  if (!text) return { re: null, error: null };
  if (opts.regex && runsAway(text)) return { re: null, error: "This regex repeats a group that itself repeats or branches; it could freeze the page. Write it without the outer repeat." };
  try {
    return { re: new RegExp(opts.regex ? text : text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), opts.matchCase ? "g" : "gi"), error: null };
  } catch (e) {
    return { re: null, error: (e as Error).message };
  }
}

export type Span = readonly [start: number, end: number];

/** Each line's matches. Stops after `budgetMs`: `searched` is how many lines it got through. */
export function searchLines(lines: readonly Pick<ViewLine, "text" | "stream">[], re: RegExp, budgetMs = SEARCH_MS): { spans: Span[][]; searched: number } {
  const spans: Span[][] = [];
  const end = performance.now() + budgetMs;
  let kept = 0;
  for (const line of lines) {
    if (kept >= MAX_MATCHES || performance.now() > end) break;
    const found: Span[] = [];
    if (line.stream !== "divider") {
      const text = line.text.slice(0, SEARCH_CHARS);
      re.lastIndex = 0;
      for (let m = re.exec(text); m; m = re.exec(text)) {
        if (m[0]) found.push([m.index, m.index + m[0].length]);
        else re.lastIndex++;
      }
    }
    kept += found.length;
    spans.push(found);
  }
  return { spans, searched: spans.length };
}

// ── One line ─────────────────────────────────────────────────────────────────

const LINK = /https?:\/\/[^\s<>"'`]+/g;

function openLink(url: string) {
  void getApi()?.open_external_url?.(url);
}

function marked(text: string, from: number, marks: readonly Span[], current: number): ReactNode[] {
  const out: ReactNode[] = [];
  let at = 0;
  for (const [start, end] of marks) {
    const [a, b] = [Math.max(start - from, at), Math.min(end - from, text.length)];
    if (b <= a) continue;
    if (a > at) out.push(text.slice(at, a));
    out.push(
      <mark key={from + a} data-current={start === current || undefined}>
        {text.slice(a, b)}
      </mark>,
    );
    at = b;
  }
  if (at < text.length) out.push(text.slice(at));
  return out;
}

const NO_SPANS: readonly Span[] = [];

/** A line's text with its matches marked and its http links clickable. Text only, never HTML. */
export const LineText = memo(function LineText({ text, marks = NO_SPANS, current = -1 }: { text: string; marks?: readonly Span[]; current?: number }) {
  const out: ReactNode[] = [];
  let at = 0;
  for (const m of text.matchAll(LINK)) {
    const url = m[0].replace(/[).,;:!?\]}]+$/, "");
    out.push(...marked(text.slice(at, m.index), at, marks, current));
    out.push(
      <a
        key={`a${m.index}`}
        href={url}
        rel="noreferrer"
        onClick={(e) => {
          e.preventDefault();
          openLink(url);
        }}
      >
        {marked(url, m.index, marks, current)}
      </a>,
    );
    at = m.index + url.length;
  }
  out.push(...marked(text.slice(at), at, marks, current));
  return <>{out}</>;
});

// ── Find, shared with the combined logs page ─────────────────────────────────

export type FindMode = "filter" | "find";

export interface LogFind<L extends ViewLine = ViewLine> {
  mode: FindMode;
  setMode(mode: FindMode): void;
  query: string;
  setQuery(query: string): void;
  regex: boolean;
  setRegex(on: boolean): void;
  matchCase: boolean;
  setMatchCase(on: boolean): void;
  /** What is wrong with the regex, or that the search was cut short. */
  problem: string | null;
  /** The lines to show: all, or in filter mode those that match. */
  shown: L[];
  marksOf(key: number): readonly Span[] | undefined;
  /** Find mode: the picked match (`index` from 0) of `total`. */
  index: number;
  total: number;
  current: { key: number; start: number } | null;
  jump(step: 1 | -1): void;
}

export function useLogFind<L extends ViewLine>(lines: L[]): LogFind<L> {
  const [mode, setMode] = useState<FindMode>("filter");
  const [query, setQuery] = useState("");
  const [regex, setRegex] = useState(false);
  const [matchCase, setMatchCase] = useState(false);
  const [picked, setPicked] = useState<{ key: number; start: number } | null>(null);

  const { re, error } = useMemo(() => compileFind(query, { regex, matchCase }), [query, regex, matchCase]);
  const found = useMemo(() => {
    if (!re) return { shown: lines, marks: new Map<number, readonly Span[]>(), all: [] as { key: number; start: number }[], cut: false };
    const { spans, searched } = searchLines(lines, re);
    const marks = new Map<number, readonly Span[]>();
    const all: { key: number; start: number }[] = [];
    spans.forEach((s, i) => {
      if (!s.length) return;
      marks.set(lines[i].key, s);
      for (const [start] of s) all.push({ key: lines[i].key, start });
    });
    // A line that was not searched stays: hiding it would say it has no match.
    const shown = mode === "find" ? lines : lines.filter((l, i) => l.stream === "divider" || i >= searched || marks.has(l.key));
    return { shown, marks, all, cut: searched < lines.length ? searched : false };
  }, [lines, re, mode]);

  const at = picked ? found.all.findIndex((m) => m.key === picked.key && m.start === picked.start) : -1;
  const index = Math.max(at, 0);
  const total = found.all.length;
  return {
    mode, setMode, query, setQuery, regex, setRegex, matchCase, setMatchCase,
    problem: error ?? (found.cut === false ? null : `This search is slow or finds too much: only the first ${found.cut.toLocaleString("en-US")} lines were searched.`),
    shown: found.shown,
    marksOf: (key) => found.marks.get(key),
    index,
    total,
    current: mode === "find" ? (found.all[index] ?? null) : null,
    jump: (step) => {
      if (total) setPicked(found.all[(index + step + total) % total]);
    },
  };
}

/** The search box with its mode, regex and case switches. */
export function FindBox({ find }: { find: Omit<LogFind, "shown"> }) {
  const finding = find.mode === "find";
  const onKey = (e: KeyboardEvent) => {
    if (!finding || e.key !== "Enter") return;
    e.preventDefault();
    find.jump(e.shiftKey ? -1 : 1);
  };
  return (
    <>
      <label className={styles.find}>
        <Icons.Search />
        <input
          className={styles.filter}
          type="search"
          placeholder={finding ? "Find in the log…" : "Filter lines…"}
          aria-label={finding ? "Find in the log" : "Filter lines"}
          aria-invalid={find.problem !== null || undefined}
          value={find.query}
          onChange={(e) => find.setQuery(e.target.value)}
          onKeyDown={onKey}
        />
        {finding && find.query && (
          <span className={styles.count} role="status">
            {find.total ? `match ${find.index + 1} of ${find.total}` : "no match"}
          </span>
        )}
      </label>
      <label className={styles.toggle} title="Keep every line and jump between matches: Enter, Shift+Enter">
        <input type="checkbox" checked={finding} onChange={(e) => find.setMode(e.target.checked ? "find" : "filter")} />
        Find
      </label>
      <label className={styles.toggle}>
        <input type="checkbox" checked={find.regex} onChange={(e) => find.setRegex(e.target.checked)} />
        Regex
      </label>
      <label className={styles.toggle}>
        <input type="checkbox" checked={find.matchCase} onChange={(e) => find.setMatchCase(e.target.checked)} />
        Match case
      </label>
    </>
  );
}

/** One From or Until entry: sent on Enter or when left, marked and not sent when it is no time. */
export function WhenField({ label, initial = "", onApply }: { label: string; initial?: string; onApply(when: string): void }) {
  const [entry, setEntry] = useState(initial);
  const [bad, setBad] = useState(false);
  const apply = () => {
    const when = parseWhen(entry);
    setBad(when === null);
    if (when !== null) onApply(when);
  };
  return (
    <>
      <label className={styles.when}>
        {label}
        <input
          type="text"
          placeholder="42m"
          aria-invalid={bad || undefined}
          value={entry}
          onChange={(e) => {
            setEntry(e.target.value);
            setBad(false);
          }}
          onBlur={apply}
          onKeyDown={(e) => {
            if (e.key === "Enter") apply();
          }}
        />
      </label>
      {bad && (
        <span className={styles.problem} role="alert">
          {BAD_WHEN}
        </span>
      )}
    </>
  );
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

export default function LogsPane({ rowId, kind, running, visible = true, services, fetchLogs, saveLog = panelSaveLog }: LogsPaneProps) {
  const [lines, setLines] = useState<ViewLine[]>([]);
  const [follow, setFollow] = useState(true);
  const [wrap, setWrap] = useState(false);
  const [times, setTimes] = useState(false);
  const [from, setFrom] = useState("");
  const [until, setUntil] = useState("");
  const [saveOpen, setSaveOpen] = useState(false);
  const [saveTimes, setSaveTimes] = useState(false);
  const [saveShown, setSaveShown] = useState(false);
  const [saving, setSaving] = useState(false);
  const [saveNote, setSaveNote] = useState<{ ok: boolean; text: string } | null>(null);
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
  const saveRef = useRef<AbortController | null>(null);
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
    if (chunk.restarted && !replace) add.push({ key: ++keyRef.current, text: LOG_RESTARTED_TEXT, stream: "divider", at: 0 });
    for (const l of chunk.lines) add.push({ key: ++keyRef.current, text: l.text, stream: l.stream, at: l.at, timed: l.timed });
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

  // An app's log keeps no time per line: nothing to show, and no span to read.
  const hasTimes = kind !== "app";
  const span = useMemo(() => (hasTimes ? { ...(from && { from }), ...(until && { until }) } : {}), [hasTimes, from, until]);

  // On show (and on Retry, row, service or span change): load the end.
  useEffect(() => {
    if (!visible) return;
    const ac = new AbortController();
    nextRef.current = null;
    sinceRef.current = undefined;
    atEndRef.current = true;
    setLoaded(false);
    setError(null);
    busyRef.current = true;
    const req: LogsRequest = { rowId, offset: -1, ...span };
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
  }, [rowId, activeService, visible, retry, span, append]);

  // While running, visible and following: ask for what is new, one ask at a time. A span with
  // an end has nothing new to wait for.
  const polling = visible && running && follow && loaded && error === null && !("until" in span);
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

  const find = useLogFind(lines);
  const { shown, current } = find;
  const showTimes = times && hasTimes;

  // Scroll to the end only when the person is already there.
  useLayoutEffect(() => {
    const el = preRef.current;
    if (el && atEndRef.current) el.scrollTop = el.scrollHeight;
  }, [shown]);

  // Another match picked: bring it into view, and stop sticking to the end.
  const currentId = current ? `${current.key}:${current.start}` : "";
  useEffect(() => {
    if (!currentId) return;
    atEndRef.current = false;
    preRef.current?.querySelector("mark[data-current]")?.scrollIntoView?.({ block: "nearest", inline: "nearest" });
  }, [currentId]);

  // Another row: its own save options, and nothing said about the last one's.
  useEffect(() => {
    setSaveOpen(false);
    setSaveNote(null);
    setSaving(false);
    return () => saveRef.current?.abort();
  }, [rowId, activeService]);

  const onScroll = () => {
    const el = preRef.current;
    if (el) atEndRef.current = isAtEnd(el);
  };

  const linesAsText = (withTimes: boolean) => shown.map((l) => (withTimes && l.stream !== "divider" ? `${lineTime(l)} ${l.text}` : l.text));
  const onCopy = () => void copyText(linesAsText(showTimes).join("\n"));

  const filtered = find.mode === "filter" && find.query !== "" && shown.length < lines.length;
  const onSave = () => {
    const ac = new AbortController();
    saveRef.current = ac;
    const withTimes = saveTimes && hasTimes;
    const req: LogSaveRequest = { rowId, times: withTimes, ...span };
    if (activeService !== undefined) req.service = activeService;
    if (saveShown && filtered) req.lines = linesAsText(withTimes);
    setSaving(true);
    setSaveNote(null);
    const ended = (note: { ok: boolean; text: string } | null) => {
      if (ac.signal.aborted) return;
      setSaving(false);
      setSaveNote(note);
      if (note?.ok) setSaveOpen(false);
    };
    saveLog(req, ac.signal).then(
      (r) => ended(!r.ok ? { ok: false, text: r.error } : r.cancelled ? null : { ok: true, text: savedText(r) }),
      (e: Error) => ended({ ok: false, text: e?.message || String(e) }),
    );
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
        <FindBox find={find} />
        <span className={styles.spacer} />
        {hasTimes && (
          <>
            <WhenField label="From" onApply={setFrom} />
            <WhenField label="Until" onApply={setUntil} />
            <label className={styles.toggle}>
              <input type="checkbox" checked={times} onChange={(e) => setTimes(e.target.checked)} />
              Times
            </label>
          </>
        )}
        {running && !("until" in span) && (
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
        <button type="button" className={styles.toggle} aria-expanded={saveOpen} onClick={() => setSaveOpen((on) => !on)}>
          Save…
        </button>
        <button type="button" className={styles.toggle} onClick={() => setLines([])}>
          Clear
        </button>
      </div>
      {saveOpen && (
        <div className={styles.save} role="group" aria-label="Save the log">
          <span>{saveShown && filtered ? `The ${shown.length.toLocaleString("en-US")} lines shown` : "from" in span || "until" in span ? "The log within From and Until" : "The whole log"}</span>
          {filtered && (
            <label className={styles.toggle}>
              <input type="checkbox" checked={saveShown} onChange={(e) => setSaveShown(e.target.checked)} />
              Shown lines only
            </label>
          )}
          {hasTimes && (
            <label className={styles.toggle}>
              <input type="checkbox" checked={saveTimes} onChange={(e) => setSaveTimes(e.target.checked)} />
              With times
            </label>
          )}
          <button type="button" className={styles.toggle} disabled={saving} onClick={onSave}>
            {saving ? "Saving…" : "Save to a file"}
          </button>
        </div>
      )}
      {saveNote && (
        <p className={saveNote.ok ? styles.note : styles.problem} role={saveNote.ok ? "status" : "alert"}>
          {saveNote.text}
        </p>
      )}
      {find.problem && (
        <p className={styles.problem} role="alert">
          {find.problem}
        </p>
      )}
      {error === null && !lines.length && (
        <p className={styles.note} role="status">
          {loaded ? "No lines yet." : "Loading the log…"}
        </p>
      )}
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
              {showTimes && l.stream !== "divider" && (
                <time className={styles.time} title={l.timed === false || !l.at ? "This log keeps no time for this line" : new Date(l.at * 1000).toString()}>
                  {`${lineTime(l)} `}
                </time>
              )}
              <LineText text={l.text} marks={find.marksOf(l.key)} current={current?.key === l.key ? current.start : -1} />
              {"\n"}
            </span>
          ))}
        </pre>
      )}
    </section>
  );
}

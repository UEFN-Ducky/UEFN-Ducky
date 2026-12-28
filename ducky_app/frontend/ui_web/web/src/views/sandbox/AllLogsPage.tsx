// One view of the logs of containers, stacks, apps and builds: time, source and
// message, with the find, times and save of one row's log (LogsPane).
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
  FindBox,
  LineText,
  WhenField,
  lineTime,
  logTone,
  panelSaveLog,
  savedText,
  useLogFind,
  type FindMode,
  type LogLine,
  type LogSaveReply,
  type LogSaveRequest,
  type ViewLine,
} from "./LogsPane";
import pane from "./LogsPane.module.css";
import styles from "./AllLogsPage.module.css";

export const MAX_ALL_LINES = 100_000;
export const ALL_LOGS_POLL_MS = 2000;
/** Lines asked of each source at first. */
export const LINES_PER_SOURCE = 500;
/** Rows drawn at first, and added by "Show earlier lines". */
export const ROWS_DRAWN = 1000;
export const FILTERS_KEY = "ducky.sandbox.allLogs.filters";

/** Something with a log; `group` is its stack, "" for one on its own. */
export interface LogSource {
  id: string;
  name: string;
  group: string;
  kind: "container" | "app" | "build";
  chat: string;
  running: boolean;
  /** Why its log could not be read just now. */
  error?: string;
}

export interface AllLogsFilter {
  /** Source ids; absent = all of them. */
  sources?: string[];
  since?: string;
  until?: string;
}

export type AllLogsReply =
  | { ok: true; items: (LogLine & { source: string; name: string })[]; sources: LogSource[]; next_cursor: string }
  | { ok: false; error: string };

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface AllLogsPageApi {
  /** `sandbox_all_logs(cursor, limit, filter)`; an empty cursor reads each source's end. */
  read(cursor: string, limit: number, filter: AllLogsFilter): Promise<AllLogsReply>;
  /** Defaults to `sandbox_log_save`. */
  save?(req: LogSaveRequest, signal: AbortSignal): Promise<LogSaveReply>;
}

type Row = ViewLine & { source: string; name: string };

export interface SavedFilter {
  name: string;
  picks: string[];
  mode: FindMode;
  query: string;
  regex: boolean;
  matchCase: boolean;
  times: boolean;
  from: string;
  until: string;
}

function loadFilters(): SavedFilter[] {
  try {
    const all: unknown = JSON.parse(localStorage.getItem(FILTERS_KEY) ?? "[]");
    return Array.isArray(all) ? all.filter((f): f is SavedFilter => typeof f?.name === "string" && Array.isArray(f.picks)) : [];
  } catch {
    return [];
  }
}

function storeFilters(all: readonly SavedFilter[]) {
  try {
    localStorage.setItem(FILTERS_KEY, JSON.stringify(all));
  } catch {
    // No storage: the filters last as long as the page.
  }
}

/** A From entry (`42m`, or a date with its zone) as seconds since 1970. */
export function whenSeconds(when: string, nowMs = Date.now()): number {
  const parts = [...when.matchAll(/(\d+)([smhd])/g)];
  if (/^(\d+[smhd])+$/.test(when)) {
    const unit: Record<string, number> = { s: 1, m: 60, h: 3600, d: 86_400 };
    return nowMs / 1000 - parts.reduce((sum, [, n, u]) => sum + Number(n) * unit[u], 0);
  }
  return new Date(when).getTime() / 1000;
}

interface SourceGroup {
  key: string;
  name: string;
  sources: LogSource[];
}

/** Stacks first, each with its services; then what stands on its own. */
export function groupSources(sources: readonly LogSource[]): { stacks: SourceGroup[]; single: LogSource[] } {
  const stacks = new Map<string, SourceGroup>();
  const single: LogSource[] = [];
  for (const s of sources) {
    if (!s.group) {
      single.push(s);
      continue;
    }
    const key = `${s.chat}/${s.group}`;
    const group = stacks.get(key) ?? { key, name: s.group, sources: [] };
    group.sources.push(s);
    stacks.set(key, group);
  }
  return { stacks: [...stacks.values()], single };
}

export default function AllLogsPage({ api }: { api: AllLogsPageApi }) {
  const [lines, setLines] = useState<Row[]>([]);
  const [sources, setSources] = useState<LogSource[]>([]);
  const [picks, setPicks] = useState<string[]>([]);
  const [from, setFrom] = useState("");
  const [until, setUntil] = useState("");
  const [times, setTimes] = useState(true);
  const [follow, setFollow] = useState(true);
  const [clearedTo, setClearedTo] = useState(0);
  const [drawn, setDrawn] = useState(ROWS_DRAWN);
  const [open, setOpen] = useState<ReadonlySet<number>>(new Set());
  const [loaded, setLoaded] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [retry, setRetry] = useState(0);
  const [filters, setFilters] = useState(loadFilters);
  const [filterName, setFilterName] = useState("");
  /** Counts restored filters: the From and Until boxes start again with the restored text. */
  const [restored, setRestored] = useState(0);
  const [saving, setSaving] = useState(false);
  const [note, setNote] = useState<{ ok: boolean; text: string } | null>(null);

  const keyRef = useRef(0);
  const cursorRef = useRef("");
  const atEndRef = useRef(true);
  const listRef = useRef<HTMLDivElement>(null);
  const saveRef = useRef<AbortController | null>(null);
  useEffect(() => () => saveRef.current?.abort(), []);

  const filter = useMemo<AllLogsFilter>(
    () => ({ ...(picks.length > 0 && { sources: picks }), ...(from && { since: from }), ...(until && { until }) }),
    [picks, from, until],
  );

  const take = useCallback((reply: Extract<AllLogsReply, { ok: true }>, replace: boolean) => {
    cursorRef.current = reply.next_cursor;
    setSources(reply.sources);
    const add = reply.items.map((l): Row => ({ ...l, key: ++keyRef.current }));
    if (!add.length && !replace) return;
    setLines((cur) => {
      const all = replace ? add : cur.concat(add);
      // A slower source's lines belong before those already here.
      const late = !replace && cur.length > 0 && add[0].at < cur[cur.length - 1].at;
      if (late) all.sort((a, b) => a.at - b.at);
      return all.length > MAX_ALL_LINES ? all.slice(all.length - MAX_ALL_LINES) : all;
    });
  }, []);

  // On show, and when what is picked or the span changes: each source's end.
  useEffect(() => {
    let gone = false;
    cursorRef.current = "";
    atEndRef.current = true;
    setLoaded(false);
    setError(null);
    setDrawn(ROWS_DRAWN);
    const failed = (why: string) => {
      if (!gone) setError(why);
    };
    api.read("", LINES_PER_SOURCE, filter).then(
      (reply) => {
        if (gone) return;
        if (!reply.ok) return failed(reply.error);
        take(reply, true);
        setLoaded(true);
      },
      (e: Error) => failed(e?.message || String(e)),
    );
    return () => {
      gone = true;
    };
  }, [api, filter, retry, take]);

  // While following: what is new, one ask at a time. A span with an end has nothing new.
  const polling = loaded && follow && error === null && !until;
  useEffect(() => {
    if (!polling) return;
    let gone = false;
    let busy = false;
    const id = setInterval(() => {
      if (busy || document.hidden) return;
      busy = true;
      api
        .read(cursorRef.current, LINES_PER_SOURCE, filter)
        .then(
          (reply) => {
            if (gone) return;
            if (reply.ok) take(reply, false);
            else setError(reply.error);
          },
          (e: Error) => {
            if (!gone) setError(e?.message || String(e));
          },
        )
        .finally(() => {
          busy = false;
        });
    }, ALL_LOGS_POLL_MS);
    return () => {
      gone = true;
      clearInterval(id);
    };
  }, [polling, api, filter, take]);

  const kept = useMemo(() => (clearedTo ? lines.filter((l) => l.at > clearedTo) : lines), [lines, clearedTo]);
  const find = useLogFind(kept);
  const { shown, current } = find;

  // The picked match may stand above the rows drawn: draw down to it.
  const currentAt = useMemo(() => (current ? shown.findIndex((l) => l.key === current.key) : -1), [shown, current]);
  const rows = Math.max(drawn, currentAt >= 0 ? shown.length - currentAt : 0);
  const visible = shown.slice(-rows);

  useLayoutEffect(() => {
    const el = listRef.current;
    if (el && atEndRef.current) el.scrollTop = el.scrollHeight;
  }, [shown]);
  const currentId = current ? `${current.key}:${current.start}` : "";
  useEffect(() => {
    if (!currentId) return;
    atEndRef.current = false;
    listRef.current?.querySelector("mark[data-current]")?.scrollIntoView?.({ block: "nearest" });
  }, [currentId]);

  const { stacks, single } = useMemo(() => groupSources(sources), [sources]);
  const picked = useMemo(() => new Set(picks), [picks]);
  const toggle = (ids: readonly string[]) =>
    setPicks((cur) => (ids.every((id) => cur.includes(id)) ? cur.filter((id) => !ids.includes(id)) : [...new Set([...cur, ...ids])]));

  // One line per reason, with the sources it holds for.
  const problems = useMemo(() => {
    const by = new Map<string, string[]>();
    for (const s of sources) if (s.error) by.set(s.error, [...(by.get(s.error) ?? []), s.name]);
    return [...by];
  }, [sources]);

  const saveFilter = () => {
    const name = filterName.trim();
    if (!name) return;
    const one: SavedFilter = { name, picks, mode: find.mode, query: find.query, regex: find.regex, matchCase: find.matchCase, times, from, until };
    const all = [...filters.filter((f) => f.name !== name), one];
    setFilters(all);
    storeFilters(all);
    setFilterName("");
  };
  const applyFilter = (f: SavedFilter) => {
    setPicks(f.picks);
    find.setMode(f.mode);
    find.setQuery(f.query);
    find.setRegex(f.regex);
    find.setMatchCase(f.matchCase);
    setTimes(f.times);
    setFrom(f.from);
    setUntil(f.until);
    setRestored((n) => n + 1);
  };
  const forgetFilter = (name: string) => {
    const all = filters.filter((f) => f.name !== name);
    setFilters(all);
    storeFilters(all);
  };

  const onSave = () => {
    const ac = new AbortController();
    saveRef.current = ac;
    setSaving(true);
    setNote(null);
    const ended = (n: typeof note) => {
      if (ac.signal.aborted) return;
      setSaving(false);
      setNote(n);
    };
    const text = shown.map((l) => `${times ? `${lineTime(l)} ` : ""}${l.name}: ${l.text}`);
    (api.save ?? panelSaveLog)({ rowId: "", name: "all-logs", times, lines: text }, ac.signal).then(
      (r) => ended(!r.ok ? { ok: false, text: r.error } : r.cancelled ? null : { ok: true, text: savedText(r) }),
      (e: Error) => ended({ ok: false, text: e?.message || String(e) }),
    );
  };

  const clear = () => setClearedTo(Math.max(Date.now() / 1000, lines.length ? lines[lines.length - 1].at : 0));
  const hidden = lines.length - kept.length;

  const chip = (s: LogSource) => (
    <button
      key={s.id}
      type="button"
      className={pane.toggle}
      aria-pressed={picked.has(s.id)}
      data-running={s.running || undefined}
      title={s.error ?? (s.running ? "running" : "stopped")}
      onClick={() => toggle([s.id])}
    >
      {s.name}
    </button>
  );

  return (
    <section className={styles.page} aria-label="All logs">
      <div className={styles.sources} role="group" aria-label="Sources">
        <button type="button" className={pane.toggle} aria-pressed={!picks.length} onClick={() => setPicks([])}>
          Everything
        </button>
        {stacks.map((g) => (
          <span key={g.key} className={styles.stack} role="group" aria-label={`Stack ${g.name}`}>
            <button
              type="button"
              className={pane.toggle}
              aria-pressed={g.sources.every((s) => picked.has(s.id))}
              title={`All services of ${g.name}`}
              onClick={() => toggle(g.sources.map((s) => s.id))}
            >
              <b>{g.name}</b>
            </button>
            {g.sources.map(chip)}
          </span>
        ))}
        {single.map(chip)}
      </div>

      <div className={pane.toolbar} role="toolbar" aria-label="Log controls">
        <FindBox find={find} />
        <span className={pane.spacer} />
        <WhenField key={`from${restored}`} label="From" initial={from} onApply={setFrom} />
        <WhenField key={`until${restored}`} label="Until" initial={until} onApply={setUntil} />
        <label className={pane.toggle}>
          <input type="checkbox" checked={times} onChange={(e) => setTimes(e.target.checked)} />
          Times
        </label>
        {!until && (
          <label className={`${pane.toggle} ${pane.follow}`}>
            <input type="checkbox" checked={follow} onChange={(e) => setFollow(e.target.checked)} />
            <i aria-hidden="true" />
            Follow
          </label>
        )}
        <button type="button" className={pane.toggle} disabled={saving || !shown.length} onClick={onSave}>
          {saving ? "Saving…" : "Save shown lines"}
        </button>
        <button type="button" className={pane.toggle} title="Hides the lines up to now; nothing is deleted" onClick={clear}>
          Clear
        </button>
        <WhenField label="Clear up to" onApply={(when) => when && setClearedTo(whenSeconds(when))} />
      </div>

      <div className={styles.filters} role="group" aria-label="Saved filters">
        {filters.map((f) => (
          <span key={f.name} className={styles.saved}>
            <button type="button" className={pane.toggle} onClick={() => applyFilter(f)}>
              {f.name}
            </button>
            <button type="button" className={styles.forget} aria-label={`Forget ${f.name}`} onClick={() => forgetFilter(f.name)}>
              ×
            </button>
          </span>
        ))}
        <input
          className={styles.name}
          type="text"
          placeholder="Name this filter…"
          aria-label="Filter name"
          value={filterName}
          onChange={(e) => setFilterName(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter") saveFilter();
          }}
        />
        <button type="button" className={pane.toggle} disabled={!filterName.trim()} onClick={saveFilter}>
          Save filter
        </button>
      </div>

      {find.problem && (
        <p className={pane.problem} role="alert">
          {find.problem}
        </p>
      )}
      {note && (
        <p className={note.ok ? pane.note : pane.problem} role={note.ok ? "status" : "alert"}>
          {note.text}
        </p>
      )}
      {problems.map(([why, names]) => (
        <p key={why} className={pane.note}>
          <b>{names.length > 3 ? `${names.length} sources` : names.join(", ")}</b>: {why}
        </p>
      ))}
      {hidden > 0 && (
        <p className={pane.note}>
          {hidden.toLocaleString("en-US")} cleared lines are hidden.{" "}
          <button type="button" className={styles.link} onClick={() => setClearedTo(0)}>
            Show them
          </button>
        </p>
      )}

      {error === null && (!loaded || !shown.length) && (
        <p className={pane.note} role="status">
          {!loaded ? "Loading the logs…" : lines.length ? "No line to show." : "No logs yet."}
          {loaded && !lines.length ? " What an app, a container or a build writes shows up here." : ""}
        </p>
      )}
      {error !== null ? (
        <div className={pane.error} role="alert">
          <span>{error}</span>
          <button type="button" onClick={() => setRetry((n) => n + 1)}>
            Retry
          </button>
        </div>
      ) : (
        <div
          ref={listRef}
          className={styles.list}
          role="table"
          aria-label="Log lines"
          data-no-translate=""
          data-times={times || undefined}
          onScroll={(e) => {
            const el = e.currentTarget;
            atEndRef.current = el.scrollHeight - el.scrollTop - el.clientHeight <= 4;
          }}
        >
          {visible.length < shown.length && (
            <button type="button" className={styles.link} onClick={() => setDrawn(rows + ROWS_DRAWN)}>
              Show earlier lines ({(shown.length - visible.length).toLocaleString("en-US")})
            </button>
          )}
          {visible.map((l) => (
            <div key={l.key} role="row" className={styles.row} data-open={open.has(l.key) || undefined} data-tone={logTone(l.text)}>
              <button
                type="button"
                className={styles.expand}
                aria-expanded={open.has(l.key)}
                aria-label="Full text"
                onClick={() =>
                  setOpen((cur) => {
                    const next = new Set(cur);
                    if (!next.delete(l.key)) next.add(l.key);
                    return next;
                  })
                }
              >
                ›
              </button>
              {times && (
                <time role="cell" className={pane.time}>
                  {lineTime(l)}
                </time>
              )}
              <span role="cell" className={styles.source} title={l.name}>
                {l.name}
              </span>
              <span role="cell" className={styles.message}>
                <LineText text={l.text} marks={find.marksOf(l.key)} current={current?.key === l.key ? current.start : -1} />
              </span>
            </div>
          ))}
        </div>
      )}
    </section>
  );
}

// Quick search over the whole Sandbox tab: containers, images, volumes, networks, builds, chats
// and settings in one box. Ctrl+K (Cmd+K) opens it while the Sandbox tab has the focus; Ducky's own
// Ctrl+P palette keeps files, chats and commands. It uses that palette's matcher and look.
import { useCallback, useEffect, useMemo, useRef, useState, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { createPortal } from "react-dom";
import { fuzzyScore } from "../../components/quick-open/quickOpenUtils";
import { Icons } from "../../icons/Icons";
import type { SandboxRow, SandboxRowKind } from "../../types/panel";
import { isRun, rowTitle } from "./listModel";
import type { SandboxPageId } from "./pageContract";

export type QuickKind = "app" | "container" | "project" | "cluster" | "image" | "volume" | "network" | "build" | "chat" | "setting";

export interface QuickAction {
  id: string;
  label: string;
}

export interface QuickItem {
  id: string;
  kind: QuickKind;
  name: string;
  /** Said beside the name: its project, its chat, a build's result. */
  sub?: string;
  image?: string;
  chat?: string;
  ports?: readonly number[];
  /** More words it is found by (a setting's own text). */
  words?: readonly string[];
  /** Where Enter goes. */
  page: SandboxPageId | "settings";
  actions?: readonly QuickAction[];
}

/** The calls this component makes; its adapter stands in sandboxApi.ts. */
export interface QuickSearchApi {
  /** Everything to search, asked once per opening. Reads what the tab has saved; never wakes the engine. */
  items(signal: AbortSignal): Promise<readonly QuickItem[]>;
  /** Show the item: its page, with its row selected. */
  open(item: QuickItem): void;
  /** One of the item's `actions`. */
  run(item: QuickItem, actionId: string): void | Promise<void>;
}

const GROUPS: readonly { kind: QuickKind; label: string }[] = [
  { kind: "project", label: "Projects" },
  { kind: "container", label: "Containers" },
  { kind: "app", label: "Apps" },
  { kind: "cluster", label: "Clusters" },
  { kind: "image", label: "Images" },
  { kind: "volume", label: "Volumes" },
  { kind: "network", label: "Networks" },
  { kind: "build", label: "Builds" },
  { kind: "chat", label: "Chats" },
  { kind: "setting", label: "Settings" },
];
const PER_GROUP = 6;

/** The tab's settings by the words a person looks for them with. */
export const QUICK_SETTINGS: readonly QuickItem[] = [
  { id: "setting:budget", kind: "setting", name: "Memory and CPU limits", words: ["ram", "budget", "cores", "processor"], page: "budgets" },
  { id: "setting:idle", kind: "setting", name: "Stop the Linux VM when idle", words: ["sleep", "minutes", "wsl", "timeout"], page: "budgets" },
  { id: "setting:storage", kind: "setting", name: "Disk space and clean up", words: ["storage", "prune", "free", "cache"], page: "storage" },
  { id: "setting:network", kind: "setting", name: "Network rules, proxy and certificates", words: ["firewall", "internet", "tls", "https"], page: "settings" },
  { id: "setting:images", kind: "setting", name: "Allowed images and registries", words: ["signature", "docker hub", "mirror", "sign in"], page: "settings" },
  { id: "setting:notices", kind: "setting", name: "Notices", words: ["notifications", "alerts", "toast"], page: "overview" },
  { id: "setting:tools", kind: "setting", name: "Your own tools on the engine", words: ["docker cli", "ssh", "kubectl", "socket"], page: "settings" },
];

const ROW_KINDS: Partial<Record<SandboxRowKind | "service", { kind: QuickKind; page: SandboxPageId }>> = {
  app: { kind: "app", page: "overview" },
  container: { kind: "container", page: "stacks" },
  service: { kind: "container", page: "stacks" },
  stack: { kind: "project", page: "stacks" },
  cluster: { kind: "cluster", page: "clusters" },
  image: { kind: "image", page: "images" },
  volume: { kind: "volume", page: "volumes" },
  network: { kind: "network", page: "networks" },
};
const RUNS = new Set<QuickKind>(["app", "container", "project"]);

/** The tab's saved rows as items: a container is said with its project, a chat once. */
export function itemsFromRows(rows: readonly SandboxRow[], chatName: (row: SandboxRow) => string | undefined = () => undefined): QuickItem[] {
  const byId = new Map(rows.map((r) => [r.id, r]));
  const chats = new Map<string, QuickItem>();
  const out: QuickItem[] = [];
  for (const r of rows) {
    const chat = chatName(r);
    if (r.conv_id && chat && !chats.has(r.conv_id)) {
      chats.set(r.conv_id, { id: `chat:${r.conv_id}`, kind: "chat", name: chat, page: "overview" });
    }
    const is = ROW_KINDS[r.kind];
    if (!is) continue;
    const parent = r.parent_id ? byId.get(r.parent_id) : undefined;
    const up = r.state === "running" || r.state === "starting";
    // A command run once in an image is never started again.
    const turn = up ? [{ id: "stop", label: "Stop" }] : isRun(r) ? [] : [{ id: "start", label: "Start" }];
    out.push({
      id: r.id,
      kind: is.kind,
      name: parent?.kind === "stack" ? `${parent.name}/${r.name}` : rowTitle(r),
      sub: [RUNS.has(is.kind) ? r.state : "", chat ?? ""].filter(Boolean).join(" · ") || undefined,
      image: r.image,
      chat,
      ports: r.ports,
      page: is.page,
      actions: RUNS.has(is.kind)
        ? [...turn, { id: "logs", label: "Logs" }, { id: "terminal", label: "Terminal" }, { id: "details", label: "Details" }]
        : undefined,
    });
  }
  return [...out, ...chats.values()];
}

/** How well `item` answers `query`; 0 = not at all. A number is a port first: 543 is never spelled out of an id. */
export function quickScore(item: QuickItem, query: string): number {
  const q = query.trim().toLowerCase().replace(/^:/, "");
  if (!q) return 0;
  if (/^\d+$/.test(q)) {
    const ports = (item.ports ?? []).map(String);
    if (ports.includes(q)) return 2000;
    if (ports.some((p) => p.startsWith(q))) return 900;
    return [item.name, item.image].some((t) => t?.toLowerCase().includes(q)) ? 400 : 0;
  }
  const words = [item.image, item.chat, item.sub, ...(item.words ?? [])];
  // The name may match by its letters in order; every other word only as written.
  const other = words.some((w) => w?.toLowerCase().includes(q)) ? 300 : 0;
  return Math.max(fuzzyScore(q, item.name), other);
}

/** Matches grouped by kind, the group with the best match first. */
export function quickGroups(items: readonly QuickItem[], query: string): { label: string; items: QuickItem[] }[] {
  const scored = items.map((item) => ({ item, score: quickScore(item, query) })).filter((s) => s.score > 0);
  return GROUPS.map(({ kind, label }) => {
    const hits = scored.filter((s) => s.item.kind === kind).sort((a, b) => b.score - a.score || a.item.name.localeCompare(b.item.name));
    return { label, best: hits[0]?.score ?? 0, items: hits.slice(0, PER_GROUP).map((h) => h.item) };
  })
    .filter((g) => g.items.length)
    .sort((a, b) => b.best - a.best)
    .map(({ label, items: found }) => ({ label, items: found }));
}

export default function QuickSearch({ api }: { api: QuickSearchApi }) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [items, setItems] = useState<readonly QuickItem[]>(QUICK_SETTINGS);
  /** `loading`, `ready`, or why the list couldn't be read. */
  const [state, setState] = useState("loading");
  const [at, setAt] = useState(0);
  /** The item whose actions are shown, and which one is marked. */
  const [acting, setActing] = useState<{ item: QuickItem; at: number } | null>(null);
  const opener = useRef<HTMLButtonElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const back = useRef<HTMLElement | null>(null);

  const show = useCallback(() => {
    back.current = document.activeElement as HTMLElement | null;
    setQuery("");
    setAt(0);
    setActing(null);
    setOpen(true);
  }, []);
  const close = useCallback((restore = true) => {
    setOpen(false);
    if (restore && back.current?.isConnected) back.current.focus();
  }, []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key.toLowerCase() !== "k" || !(e.ctrlKey || e.metaKey) || e.shiftKey || e.altKey) return;
      // Only for the Sandbox tab: what has the focus sits in it, or nothing has and the tab is on screen.
      const root = opener.current?.closest(".sandbox-root") ?? opener.current?.parentElement;
      const focus = document.activeElement;
      const nowhere = !focus || focus === document.body;
      if (!root || !(root.contains(focus) || (nowhere && !root.closest("[hidden], [inert], [aria-hidden='true']")))) return;
      // A terminal's Ctrl+K belongs to its shell.
      if (focus?.closest(".xterm")) return;
      e.preventDefault();
      e.stopPropagation();
      show();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [show]);

  useEffect(() => {
    if (!open) return;
    input.current?.focus();
    const ac = new AbortController();
    setState("loading");
    api.items(ac.signal).then(
      (got) => {
        if (ac.signal.aborted) return;
        setItems([...got, ...QUICK_SETTINGS]);
        setState("ready");
      },
      (e: Error) => {
        if (ac.signal.aborted) return;
        // Settings are still found: they need no engine.
        setItems(QUICK_SETTINGS);
        setState(e?.message || "The list couldn't be read.");
      },
    );
    return () => ac.abort();
  }, [open, api]);

  const groups = useMemo(() => quickGroups(items, query), [items, query]);
  const flat = useMemo(() => groups.flatMap((g) => g.items), [groups]);
  const marked = flat[Math.min(at, flat.length - 1)];

  const go = (item: QuickItem) => {
    close(false);
    api.open(item);
  };
  const run = (item: QuickItem, action: QuickAction) => {
    close();
    void Promise.resolve(api.run(item, action.id)).catch(() => undefined);
  };

  const onKeyDown = (e: ReactKeyboardEvent) => {
    const step = e.key === "ArrowDown" ? 1 : e.key === "ArrowUp" ? -1 : 0;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      if (acting) setActing(null);
      else close();
    } else if (e.key === "Tab") {
      // The second key: the marked row's actions, and back.
      e.preventDefault();
      if (acting) setActing(null);
      else if (marked?.actions?.length) setActing({ item: marked, at: 0 });
    } else if (step) {
      e.preventDefault();
      if (acting) {
        const n = acting.item.actions!.length;
        setActing({ ...acting, at: (acting.at + step + n) % n });
      } else if (flat.length) setAt((Math.min(at, flat.length - 1) + step + flat.length) % flat.length);
    } else if (e.key === "Enter") {
      e.preventDefault();
      if (acting) run(acting.item, acting.item.actions![acting.at]);
      else if (marked) go(marked);
    }
  };

  let index = -1;
  return (
    <>
      <button ref={opener} type="button" className="icon-btn" title="Search everything here (Ctrl+K)" aria-label="Search everything in the Sandbox tab"
        aria-keyshortcuts="Control+K Meta+K" onClick={show}>
        <Icons.Search />
      </button>
      {open
        ? createPortal(
            <div className="quick-open-overlay no-drag" onMouseDown={(e) => e.target === e.currentTarget && close()}>
              <div className="quick-open-palette" role="dialog" aria-modal="true" aria-label="Search the Sandbox tab" onKeyDown={onKeyDown}>
                <div className="quick-open-palette-input-wrap">
                  <Icons.Search />
                  <input ref={input} type="text" className="quick-open-palette-input" value={query} spellCheck={false} autoComplete="off"
                    role="combobox" aria-expanded="true" aria-controls="sandbox-quick-results" aria-label="Name, port, image, chat or setting"
                    placeholder="Name, port, image, chat or setting…"
                    onChange={(e) => {
                      setQuery(e.target.value);
                      setAt(0);
                      setActing(null);
                    }} />
                </div>
                <div className="quick-open-palette-list" id="sandbox-quick-results" role="listbox" aria-label={acting ? `Actions for ${acting.item.name}` : "Results"}>
                  {acting ? (
                    <>
                      <div className="quick-open-palette-section">{acting.item.name}</div>
                      {acting.item.actions!.map((a, i) => (
                        <button key={a.id} type="button" role="option" aria-selected={i === acting.at}
                          className={`quick-open-palette-row${i === acting.at ? " is-selected" : ""}`} onClick={() => run(acting.item, a)}>
                          <span className="quick-open-palette-row-label">{a.label}</span>
                        </button>
                      ))}
                    </>
                  ) : groups.length ? (
                    groups.map((g) => (
                      <div key={g.label} role="group" aria-label={g.label}>
                        <div className="quick-open-palette-section">{g.label}</div>
                        {g.items.map((item) => {
                          index += 1;
                          const mine = index;
                          const ports = item.ports?.map((p) => `:${p}`).join(" ");
                          const sub = [ports, item.kind === "image" ? "" : item.image, item.sub].filter(Boolean).join(" · ");
                          return (
                            <button key={item.id} type="button" role="option" aria-selected={item === marked}
                              className={`quick-open-palette-row${item === marked ? " is-selected" : ""}`}
                              onMouseEnter={() => setAt(mine)} onClick={() => go(item)}>
                              <span className="quick-open-palette-row-body">
                                <span className="quick-open-palette-row-label">{item.name}</span>
                                {sub ? <span className="quick-open-palette-row-sub">{sub}</span> : null}
                              </span>
                            </button>
                          );
                        })}
                      </div>
                    ))
                  ) : (
                    <div className="quick-open-palette-empty" role="status">
                      {!query.trim() ? "Type to search" : state === "loading" ? "Searching…" : "Nothing matches"}
                    </div>
                  )}
                </div>
                <div className="quick-open-palette-footer">
                  {state !== "loading" && state !== "ready" ? <span role="alert">{state} </span> : null}
                  {acting ? "Enter runs it · Tab goes back" : marked?.actions?.length ? "Enter opens it · Tab shows its actions" : "Enter opens it"}
                </div>
              </div>
            </div>,
            document.body,
          )
        : null}
    </>
  );
}

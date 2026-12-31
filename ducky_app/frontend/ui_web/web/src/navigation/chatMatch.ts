import { useSyncExternalStore } from "react";
import type { ToolCallData } from "../types/panel";
import type { ChatRow } from "../utils/chatMessageGroups";

/** Row ids are message index * this + row (chat_rows.ROW_ID_STEP); a search hit names the index. */
export const ROW_ID_STEP = 2 ** 32;
/** A hit whose message never loaded is dropped, so it can't move the reader much later. */
const EXPIRES_MS = 60_000;
const HIGHLIGHT_NAME = "ducky-chat-match";
const HIGHLIGHT_MS = 4_000;

export type ChatMatchTarget = { seq: number; query: string; preview: string; serial: number; at: number };

const targets = new Map<string, ChatMatchTarget>();
const listeners = new Set<() => void>();
let serial = 0;

const notify = () => { for (const listener of listeners) listener(); };

/** Show this search hit in its chat. A hit on the chat's title has no message: the chat just opens. */
export function requestChatMatch(convId: string, hit: { message_id: number | string; preview: string }, query: string): void {
  if (typeof hit.message_id !== "number") return;
  targets.set(convId, { seq: hit.message_id, query, preview: hit.preview, serial: ++serial, at: Date.now() });
  notify();
}

export function clearChatMatch(convId: string, target: ChatMatchTarget): void {
  if (targets.get(convId) !== target) return;
  targets.delete(convId);
  notify();
}

export function useChatMatchTarget(convId: string): ChatMatchTarget | undefined {
  return useSyncExternalStore((fn) => { listeners.add(fn); return () => { listeners.delete(fn); }; },
    () => targets.get(convId), () => undefined);
}

export function chatMatchExpired(target: ChatMatchTarget): boolean {
  return Date.now() - target.at > EXPIRES_MS;
}

const plain = (text: string) => text.replace(/\s+/g, " ").trim().toLowerCase();

/** The query as a whole phrase, then inside longer words, then any one of its words. */
function patterns(query: string): { phrase: RegExp[]; word: RegExp[] } {
  const words = query.trim().split(/\s+/).filter(Boolean).map((w) => w.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
  if (!words.length) return { phrase: [], word: [] };
  const phrase = words.join("\\s+");
  const whole = (source: string) => new RegExp(`(?<![\\p{L}\\p{N}_])(?:${source})(?![\\p{L}\\p{N}_])`, "iu");
  return { phrase: [whole(phrase), new RegExp(phrase, "iu")], word: words.length > 1 ? [whole(words.join("|"))] : [] };
}

export type ChatMatchPlace = { rowId: string; tool?: ToolCallData };
type Candidate = ChatMatchPlace & { text: string };

/** Where the hit is among the loaded rows; "older" when its message is not loaded yet. */
export function findChatMatch(rows: ChatRow[], target: ChatMatchTarget): ChatMatchPlace | "older" | null {
  const low = target.seq * ROW_ID_STEP;
  let oldest: number | null = null;
  const bubbles: Candidate[] = [];
  const tools: Candidate[] = [];
  const add = (id: string, rowId: string, text: string, tool?: ToolCallData) => {
    const n = /^\d+/.exec(id);
    if (!n) return;
    const at = Number(n[0]);
    oldest ??= at;
    if (at < low || at >= low + ROW_ID_STEP) return;
    (tool ? tools : bubbles).push({ rowId, text, tool });
  };
  for (const row of rows) {
    if (row.kind === "bubble") add(row.id, row.id, row.text ?? "");
    else {
      for (const item of row.kind === "tool" ? [row] : row.items) {
        if (item.kind === "thinking") { add(item.id, row.id, item.text); continue; }
        const tool = item.intent.tool;
        add(item.id, row.id, tool ? `${tool.name} ${JSON.stringify(tool.arguments ?? {})}` : "", tool);
      }
    }
  }
  if (oldest === null) return null;
  const all = [...bubbles, ...tools]; // the search reads a message's words before its tools
  const shown = plain(target.preview.replace(/^…|…$/g, ""));
  const { phrase, word } = patterns(target.query);
  const strong = (shown ? all.find((c) => plain(c.text).includes(shown)) : undefined)
    ?? phrase.map((re) => all.find((c) => re.test(c.text))).find(Boolean);
  if (strong) return { rowId: strong.rowId, tool: strong.tool };
  if (oldest > low) return "older";
  const weak = word.map((re) => all.find((c) => re.test(c.text))).find(Boolean) ?? all[0];
  return weak ? { rowId: weak.rowId, tool: weak.tool } : null;
}

/** The first place the query shows in a drawn message, or null (it may sit in a link's address). */
export function findMatchRange(root: Node, query: string): Range | null {
  const nodes: { node: Node; start: number }[] = [];
  let text = "";
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    nodes.push({ node, start: text.length });
    text += `${node.nodeValue ?? ""}\n`; // table cells and paragraphs have no space between them
  }
  const { phrase, word } = patterns(query);
  for (const re of [...phrase, ...word]) {
    const hit = re.exec(text);
    if (!hit) continue;
    const place = (offset: number) => {
      let i = nodes.length - 1;
      while (i > 0 && nodes[i].start > offset) i--;
      return { node: nodes[i].node, offset: offset - nodes[i].start };
    };
    const from = place(hit.index);
    const last = place(hit.index + hit[0].length - 1);
    const range = document.createRange();
    range.setStart(from.node, from.offset);
    range.setEnd(last.node, last.offset + 1);
    return range;
  }
  return null;
}

type HighlightRegistry = { set: (name: string, value: unknown) => void; delete: (name: string) => void };
let unmarkTimer = 0;

/** Mark the found words for a few seconds (CSS Custom Highlight API: nothing in the page changes). */
export function markChatMatch(range: Range): void {
  const registry = (globalThis.CSS as unknown as { highlights?: HighlightRegistry } | undefined)?.highlights;
  const HighlightCtor = (globalThis as unknown as { Highlight?: new (...ranges: Range[]) => unknown }).Highlight;
  if (!registry || !HighlightCtor) return;
  registry.set(HIGHLIGHT_NAME, new HighlightCtor(range));
  window.clearTimeout(unmarkTimer);
  unmarkTimer = window.setTimeout(() => registry.delete(HIGHLIGHT_NAME), HIGHLIGHT_MS);
}

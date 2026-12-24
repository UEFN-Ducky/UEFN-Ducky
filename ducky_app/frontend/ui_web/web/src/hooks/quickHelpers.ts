import { useCallback, useRef, useSyncExternalStore } from "react";
import { REMOTE_RESYNC } from "../remote/protocol";
import type { AgentEvent, QuickHelperDto } from "../types/panel";
import { installAgentEventBus, subscribeAgentEvents } from "./useAgentEventBus";
import { getApi } from "./usePanelApi";

/**
 * The quick helpers of the turns that run now, by chat: small agents a Claude Code turn sent to
 * look something up. The backend pushes each one's start, steps and end (`helper`), and
 * `list_helpers` gives them all to a page that was not there. They leave with their turn
 * (`agent_stopped`); the chat's own rows keep them.
 */
export type ChatHelpers = { chatId: string; helpers: readonly QuickHelperDto[] };

const NONE: readonly ChatHelpers[] = [];
let byChat: ReadonlyMap<string, readonly QuickHelperDto[]> = new Map();
const subs = new Set<() => void>();
let stopListening: (() => void) | null = null;

function set(next: ReadonlyMap<string, readonly QuickHelperDto[]>): void {
  byChat = next;
  subs.forEach((fn) => fn());
}

/** Take a `helper` event in, or drop a chat's helpers when its turn ended. */
export function applyHelperEvent(event: Pick<AgentEvent, "type" | "conv_id" | "helper">): void {
  const chatId = event.conv_id || "";
  if (event.type === "agent_stopped") {
    if (!byChat.has(chatId)) return;
    const next = new Map(byChat);
    next.delete(chatId);
    set(next);
    return;
  }
  const helper = event.type === "helper" ? event.helper : undefined;
  if (!chatId || !helper?.id) return;
  const had = byChat.get(chatId) ?? [];
  const at = had.findIndex((h) => h.id === helper.id);
  set(new Map(byChat).set(chatId, at < 0 ? [...had, helper] : had.map((h, i) => (i === at ? helper : h))));
}

function load(): void {
  void getApi()?.list_helpers?.()
    .then((all) => set(new Map(Object.entries(all ?? {}).filter(([, helpers]) => Array.isArray(helpers)))))
    .catch(() => undefined);
}

function subscribe(onChange: () => void): () => void {
  if (!stopListening) {
    installAgentEventBus();
    stopListening = subscribeAgentEvents((event) => {
      // The phone's link is back after a drop: what happened meanwhile never arrived.
      if (event.type === REMOTE_RESYNC) load();
      else applyHelperEvent(event);
    });
    load();
  }
  subs.add(onChange);
  return () => subs.delete(onChange);
}

function pick(chats: string | ReadonlySet<string>, last: readonly ChatHelpers[]): readonly ChatHelpers[] {
  const found: ChatHelpers[] = [];
  for (const chatId of typeof chats === "string" ? [chats] : chats) {
    const helpers = byChat.get(chatId);
    if (helpers?.length) found.push({ chatId, helpers });
  }
  if (!found.length) return NONE;
  const same = last.length === found.length && found.every((row, i) => row.chatId === last[i].chatId && row.helpers === last[i].helpers);
  return same ? last : found;
}

/** The helpers of these chats, one entry per chat that has any. Another chat's helper never
 *  redraws the caller (every row of the sidebar asks). */
export function useQuickHelpers(chats: string | ReadonlySet<string>): readonly ChatHelpers[] {
  const last = useRef(NONE);
  const read = useCallback(() => (last.current = pick(chats, last.current)), [chats]);
  return useSyncExternalStore(subscribe, read, read);
}

/** For tests: forget every helper and listen again on the next subscriber. */
export function resetQuickHelpersForTests(): void {
  byChat = new Map();
  stopListening?.();
  stopListening = null;
  subs.clear();
}

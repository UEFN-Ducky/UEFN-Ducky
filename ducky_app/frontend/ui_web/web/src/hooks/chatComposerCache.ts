import type { AgentMode, MessageAttachmentDto } from "../types/panel";
import { boundedGet, boundedSet } from "../utils/boundedMap";
import { subscribeAgentEvents } from "./useAgentEventBus";

export interface CachedChatComposerState {
  inputText: string;
  agentMode: AgentMode;
  selectedModel: string;
  selectedModelDisplayName: string;
  codingAgent?: string;
  attachments?: MessageAttachmentDto[];
}

/** Same cap as the message cache: a session can open any number of chats. */
const MAX_CACHED = 24;
const cache = new Map<string, CachedChatComposerState>();
const pendingDraftByChatId = new Map<string, string>();
const draftListeners = new Map<string, Set<() => void>>();

export function getCachedChatComposer(chatId: string): CachedChatComposerState | undefined {
  return boundedGet(cache, chatId);
}

let following = false;

/** An agent gave a chat another model (`model_adopted`): a closed chat must not come back
 *  with its old pick, which its next message would put on the chat again. */
function followModelChanges(): void {
  if (following) return;
  following = true;
  subscribeAgentEvents((event) => {
    if (event.type !== "model_adopted" || !event.conv_id || !event.model) return;
    const kept = cache.get(event.conv_id);
    if (!kept) return;
    cache.set(event.conv_id, {
      ...kept,
      codingAgent: event.coding_agent || "ducky",
      selectedModel: event.model,
      selectedModelDisplayName: event.model,
    });
  });
}

export function setCachedChatComposer(chatId: string, state: CachedChatComposerState): void {
  followModelChanges();
  boundedSet(cache, chatId, state, MAX_CACHED);
}

export function enqueueComposerDraft(chatId: string, text: string): void {
  // A draft for a chat that is never reopened would otherwise sit here forever.
  boundedSet(pendingDraftByChatId, chatId, text, MAX_CACHED);
  for (const listener of draftListeners.get(chatId) ?? []) listener();
}

export function takeComposerDraft(chatId: string): string | undefined {
  const draft = pendingDraftByChatId.get(chatId);
  if (draft === undefined) return undefined;
  pendingDraftByChatId.delete(chatId);
  return draft;
}

export function subscribeComposerDraft(chatId: string, listener: () => void): () => void {
  let set = draftListeners.get(chatId);
  if (!set) {
    set = new Set();
    draftListeners.set(chatId, set);
  }
  set.add(listener);
  return () => {
    set!.delete(listener);
    if (set!.size === 0) draftListeners.delete(chatId);
  };
}

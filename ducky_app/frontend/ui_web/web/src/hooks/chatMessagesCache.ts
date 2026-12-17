import type { ChatMessage } from "../types/panel";
import type { RunState } from "./chatRun/chatRunReducer";

/**
 * In-memory snapshot of a chat's live view, so switching tabs (or a hidden pane
 * becoming visible) restores instantly without a flash. Cleared on app restart —
 * the backend conversation file is always the source of truth.
 */
export interface CachedChatMessagesState {
  messages: ChatMessage[];
  streamBuffer: string;
  streamThinking: string;
  optimisticRunning: boolean;
  hasNewBelow: boolean;
  isAtBottom: boolean;
  activeRunId: string | null;
  stoppedRun: boolean;
  /** The pane's whole run state. While the tab is not mounted, backgroundRuns keeps
   *  applying the chat's agent events to it, so reopening shows where the run is now. */
  run?: RunState;
}

// Kept chats stay under 8 MB of real memory: the estimate counts payload, and the
// objects around it (V8 headers, hidden classes) can about double it, so 4 MB estimated.
// ponytail: a fixed 2x for overhead; measure with the window report's cached_chat_mb
// against js_heap_mb if this cache shows up again.
const MAX_CACHED_CHATS = 8;
const MAX_IDLE_BYTES = 4 * 1024 * 1024;
const cache = new Map<string, { state: CachedChatMessagesState; bytes: number }>();
// Reducer messages and arrays are immutable. Weak keys avoid making the
// accounting itself retain evicted conversations, or rescanning on each delta.
const messageSizes = new WeakMap<ChatMessage, number>();
const arraySizes = new WeakMap<ChatMessage[], number>();
let idleBytes = 0;

/** Conservative payload estimate, not an exact measurement of the JS heap. */
function estimateBytes(value: unknown, seen = new WeakSet<object>(), depth = 0): number {
  if (typeof value === "string") return value.length * 2;
  if (value === null || typeof value !== "object") return 8;
  if (depth > 32) return MAX_IDLE_BYTES + 1;
  if (seen.has(value)) return 0;
  seen.add(value);
  let bytes = 64;
  for (const key in value) {
    if (!Object.prototype.hasOwnProperty.call(value, key)) continue;
    bytes += key.length * 2 + estimateBytes((value as Record<string, unknown>)[key], seen, depth + 1);
    if (bytes > MAX_IDLE_BYTES) break;
  }
  return bytes;
}

function snapshotBytes(state: CachedChatMessagesState): number {
  let bytes = arraySizes.get(state.messages);
  if (bytes === undefined) {
    bytes = 64;
    for (const message of state.messages) {
      let size = messageSizes.get(message);
      if (size === undefined) {
        size = estimateBytes(message);
        messageSizes.set(message, size);
      }
      bytes += size + 8;
      if (bytes > MAX_IDLE_BYTES) break;
    }
    arraySizes.set(state.messages, bytes);
  }
  return bytes + 256 + (state.streamBuffer.length + state.streamThinking.length) * 2;
}

/** Chats kept here and their estimated size (the memory report's `cached_chats` / `cached_chat_mb`). */
export function cachedChatStats(): { chats: number; bytes: number } {
  let bytes = 0;
  for (const entry of cache.values()) bytes += entry.bytes;
  return { chats: cache.size, bytes };
}

/** The cached chats whose run is still believed to be going. */
export function cachedRunningChatIds(): string[] {
  return [...cache].filter(([, entry]) => entry.state.optimisticRunning).map(([id]) => id);
}

export function getCachedChatMessages(chatId: string): CachedChatMessagesState | undefined {
  const hit = cache.get(chatId);
  if (!hit) return undefined;
  // Refresh LRU order on read.
  cache.delete(chatId);
  cache.set(chatId, hit);
  return hit.state;
}

export function setCachedChatMessages(chatId: string, state: CachedChatMessagesState): void {
  clearCachedChatMessages(chatId);
  const bytes = snapshotBytes(state);
  if (!state.optimisticRunning && bytes > MAX_IDLE_BYTES) return;
  cache.set(chatId, { state, bytes });
  if (!state.optimisticRunning) idleBytes += bytes;
  // Oldest first. A live stream may not yet be persisted, so a running chat is never
  // dropped; completed histories can always be loaded again from the backend.
  for (const [id, entry] of cache) {
    if (cache.size <= MAX_CACHED_CHATS && idleBytes <= MAX_IDLE_BYTES) break;
    if (!entry.state.optimisticRunning) clearCachedChatMessages(id);
  }
}

export function clearCachedChatMessages(chatId: string): void {
  const entry = cache.get(chatId);
  if (entry && !entry.state.optimisticRunning) idleBytes -= entry.bytes;
  cache.delete(chatId);
}

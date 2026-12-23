/**
 * The chats that read their replies aloud now. No imports: the tab code asks too, and
 * loading the voice engine from there made an import loop that broke the page at start.
 */
const live = new Set<string>();
const listeners = new Set<() => void>();

export function getLiveVoiceChatIds(): ReadonlySet<string> {
  return live;
}

export function markLiveVoice(chatId: string, on: boolean): void {
  if (on) live.add(chatId);
  else live.delete(chatId);
  for (const fn of listeners) fn();
}

/** `fn` runs when a chat starts or stops reading aloud. */
export function subscribeLiveVoiceIds(fn: () => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

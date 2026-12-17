import type { AgentMode, MessageAttachmentDto } from "../types/panel";

export interface QueuedPrompt {
  id: string;
  text: string;
  attachments: MessageAttachmentDto[];
  mode: AgentMode;
  model: string;
  codingAgent?: string;
  /** The AI it was written for, as the composer names it ("Claude Code · Fable 5.2"). */
  aiLabel?: string;
  /** The turn that runs is another AI's: this waits for its end, then runs on its own AI. */
  otherAi?: boolean;
}

/** Pure helpers — easy to unit-test without the store. */

export function appendPrompt(items: QueuedPrompt[], item: QueuedPrompt): QueuedPrompt[] {
  return [...items, item];
}

export function removePrompt(items: QueuedPrompt[], id: string): QueuedPrompt[] {
  return items.filter((p) => p.id !== id);
}

export function updatePromptText(items: QueuedPrompt[], id: string, text: string): QueuedPrompt[] {
  const trimmed = text.trim();
  if (!trimmed) {
    const item = items.find((p) => p.id === id);
    // Image/file-only prompts stay queued with empty text; bare text prompts are removed.
    if (!item?.attachments.length) return removePrompt(items, id);
  }
  return items.map((p) => (p.id === id ? { ...p, text: trimmed } : p));
}

/** Move item to index 0 (next to run). No-op if missing or already first. */
export function movePromptToFront(items: QueuedPrompt[], id: string): QueuedPrompt[] {
  const i = items.findIndex((p) => p.id === id);
  if (i <= 0) return items;
  const next = items.slice();
  const [item] = next.splice(i, 1);
  next.unshift(item);
  return next;
}

export function shiftPrompt(items: QueuedPrompt[]): {
  next: QueuedPrompt | null;
  rest: QueuedPrompt[];
} {
  if (items.length === 0) return { next: null, rest: items };
  const [next, ...rest] = items;
  return { next, rest };
}

export function makeQueuedPrompt(
  text: string,
  opts: {
    attachments?: MessageAttachmentDto[];
    mode: AgentMode;
    model: string;
    codingAgent?: string;
    aiLabel?: string;
    id?: string;
  },
): QueuedPrompt | null {
  const trimmed = text.trim();
  const attachments = opts.attachments ?? [];
  if (!trimmed && attachments.length === 0) return null;
  return {
    id: opts.id ?? `q-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`,
    text: trimmed,
    attachments,
    mode: opts.mode,
    model: opts.model,
    codingAgent: opts.codingAgent,
    ...(opts.aiLabel ? { aiLabel: opts.aiLabel } : {}),
  };
}

/* ── per-chat store (session memory, survives pane remount) ── */

const queues = new Map<string, QueuedPrompt[]>();
const listeners = new Map<string, Set<() => void>>();

function notify(chatId: string): void {
  for (const fn of listeners.get(chatId) ?? []) fn();
}

export function getPromptQueue(chatId: string): QueuedPrompt[] {
  return queues.get(chatId) ?? [];
}

export function setPromptQueue(chatId: string, items: QueuedPrompt[]): void {
  if (items.length === 0) queues.delete(chatId);
  else queues.set(chatId, items);
  notify(chatId);
}

export function enqueuePrompt(chatId: string, item: QueuedPrompt): void {
  setPromptQueue(chatId, appendPrompt(getPromptQueue(chatId), item));
}

/** Remove from the live queue before restoring it to the composer for editing. */
export function takePromptForEdit(chatId: string, id: string): QueuedPrompt | null {
  const items = getPromptQueue(chatId);
  const item = items.find((p) => p.id === id);
  if (!item) return null;
  setPromptQueue(chatId, removePrompt(items, id));
  return item;
}

export function takeNextPrompt(chatId: string): QueuedPrompt | null {
  const { next, rest } = shiftPrompt(getPromptQueue(chatId));
  if (!next) return null;
  setPromptQueue(chatId, rest);
  return next;
}

/** Prevents Strict Mode / overlapping idle effects from draining two items at once. */
const drainLocks = new Set<string>();

export function takeNextPromptForDrain(chatId: string): QueuedPrompt | null {
  if (drainLocks.has(chatId)) return null;
  const next = takeNextPrompt(chatId);
  if (next) drainLocks.add(chatId);
  return next;
}

export function releasePromptDrainLock(chatId: string): void {
  drainLocks.delete(chatId);
}

export function isPromptDrainLocked(chatId: string): boolean {
  return drainLocks.has(chatId);
}

/** The api calls {@link queuedPromptStillOwed} and {@link steerQueuedPrompt} need (PanelApi's, narrowed for tests). */
export interface QueuedPromptCheckApi {
  wait_for_agent_idle?(conv_id: string, timeout?: number): Promise<boolean>;
  steer_message?(
    conv_id: string,
    steer_id: string,
    text: string,
    coding_agent?: string,
    model?: string,
  ): Promise<{ ok?: boolean; delivered?: boolean; other_ai?: boolean }>;
}

/**
 * Offer a queued text to the chat's running turn (it goes in at the turn's next tool call),
 * with the AI it was written for. A turn that runs on another AI is never given it: the
 * prompt is marked `otherAi`, stays queued and runs as the next turn on its own AI
 * (Dec 13 2026: a message written with Claude Code picked went into a running Codex turn).
 * Resolves true when it was kept out for that reason.
 */
export async function steerQueuedPrompt(
  api: QueuedPromptCheckApi | null | undefined,
  chatId: string,
  item: QueuedPrompt,
): Promise<boolean> {
  const res = await Promise.resolve(api?.steer_message?.(chatId, item.id, item.text, item.codingAgent ?? "", item.model)).catch(() => null);
  const other = !!res?.other_ai;
  const queue = getPromptQueue(chatId);
  if (queue.some((p) => p.id === item.id && !!p.otherAi !== other)) {
    setPromptQueue(chatId, queue.map((p) => (p.id === item.id ? { ...p, otherAi: other } : p)));
  }
  return other;
}

/**
 * Whether a queued prompt still has to run as its own turn. Text queued mid-turn is also
 * offered to that turn (steer); a tool call may take it in just as Stop ends the turn, and
 * the turn then shows it. So once the old turn is gone, take the offer back and ask the
 * backend: delivered = already in the chat, never send it again (one bubble, one run).
 */
export async function queuedPromptStillOwed(
  api: QueuedPromptCheckApi,
  chatId: string,
  id: string,
): Promise<boolean> {
  try {
    await api.wait_for_agent_idle?.(chatId, 15.0);
  } catch {
    /* ignore: check anyway */
  }
  if (!api.steer_message) return true; // a backend with no such check: send it
  // A failed check is "unknown", not "not delivered": ask once more before sending it again
  // (a prompt the turn already took was sent twice).
  const ask = () => Promise.resolve(api.steer_message?.(chatId, id, "")).catch(() => null);
  let res = await ask();
  if (!res || typeof res.delivered !== "boolean") {
    await new Promise((resolve) => setTimeout(resolve, 1_000));
    res = await ask();
  }
  return !res?.delivered;
}

export function subscribePromptQueue(chatId: string, listener: () => void): () => void {
  let set = listeners.get(chatId);
  if (!set) {
    set = new Set();
    listeners.set(chatId, set);
  }
  set.add(listener);
  return () => {
    set!.delete(listener);
    if (set!.size === 0) listeners.delete(chatId);
  };
}

/** Test helper — wipe all queues. */
export function _resetPromptQueuesForTests(): void {
  queues.clear();
  listeners.clear();
  drainLocks.clear();
}

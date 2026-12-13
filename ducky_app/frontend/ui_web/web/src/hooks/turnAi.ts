/**
 * The AI each chat's turn runs on, from the backend's `turn_ai` event (sent as a turn starts,
 * and again when a window opens the chat mid-turn). The composer shows what the person picked;
 * this is what runs, and the two differ when the pick changed while a turn was going
 * (Dec 13 2026: Claude Code picked, Codex still working, and nothing on screen said so).
 * ponytail: kept in memory; the last turn's AI stays for its "Done" row until the next turn.
 */
import { useSyncExternalStore } from "react";

export interface TurnAi {
  codingAgent: string;
  model: string;
  provider: string;
}

const turns = new Map<string, TurnAi>();
const listeners = new Set<() => void>();

export function setTurnAi(chatId: string, ai: { coding_agent?: string; model?: string; provider?: string }): void {
  const id = (chatId || "").trim();
  if (!id) return;
  const next: TurnAi = {
    codingAgent: (ai.coding_agent || "").trim() || "ducky",
    model: (ai.model || "").trim(),
    provider: (ai.provider || "").trim(),
  };
  const prev = turns.get(id);
  if (prev && prev.codingAgent === next.codingAgent && prev.model === next.model && prev.provider === next.provider) return;
  turns.set(id, next);
  for (const fn of listeners) fn();
}

export function getTurnAi(chatId: string): TurnAi | undefined {
  return turns.get((chatId || "").trim());
}

export function useTurnAi(chatId: string): TurnAi | undefined {
  return useSyncExternalStore(
    (fn) => {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    () => getTurnAi(chatId),
  );
}

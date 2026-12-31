import { useEffect, useMemo, useState } from "react";

import { getApi } from "./usePanelApi";

/** A message the person sent: its saved row id and the start of its text. */
export type SavedTurn = { id: number; text: string };

/** `upTo`: every message below this row id is in `turns`. */
type TurnIndex = { upTo: number; turns: SavedTurn[] };

const NONE: SavedTurn[] = [];
const MAX_KEPT = 20;
const RETRY_MS = 5_000;
const MAX_TRIES = 3;
const kept = new Map<string, TurnIndex>();

function keep(chatId: string, index: TurnIndex): void {
  kept.delete(chatId);
  kept.set(chatId, index);
  for (const id of kept.keys()) {
    if (kept.size <= MAX_KEPT) break;
    kept.delete(id);
  }
}

/**
 * The person's messages above the oldest loaded row, so the chat's dots start at its first
 * message while only the newest page is loaded. Asked for once per chat, and again only when
 * the loaded part starts later than what the last answer covers (a long chat loaded anew).
 */
export function useChatTurnIndex(chatId: string, oldestId: number | undefined, visible: boolean): SavedTurn[] {
  const [index, setIndex] = useState(() => kept.get(chatId));
  const [tries, setTries] = useState(0);
  const missing = visible && oldestId !== undefined && oldestId > (index?.upTo ?? 0);

  useEffect(() => {
    if (!missing || oldestId === undefined || tries >= MAX_TRIES) return;
    let gone = false;
    let timer = 0;
    void (async () => {
      try {
        const turns = await getApi()?.load_chat_turns?.(chatId);
        if (gone) return;
        if (!Array.isArray(turns)) throw new Error("no answer");
        const next = { upTo: Math.max(oldestId, turns[turns.length - 1]?.id ?? 0), turns };
        keep(chatId, next);
        setIndex(next);
        setTries(0);
      } catch {
        if (!gone) timer = window.setTimeout(() => setTries((n) => n + 1), RETRY_MS);
      }
    })();
    return () => {
      gone = true;
      window.clearTimeout(timer);
    };
  }, [chatId, missing, oldestId, tries]);

  return useMemo(
    () => (index && oldestId !== undefined ? index.turns.filter((turn) => turn.id < oldestId) : NONE),
    [index, oldestId],
  );
}

import type { HeaderTerminalItem } from "../contexts/AppHeaderActionsContext";
import type { ChatTab } from "../types/panel";

/** The chat, the chats it links (group members, spawned chats) and every chat under those
 *  by `parentConvId`, nested spawns included. */
export function managedChatIdsFor(chatId: string, allChats: Pick<ChatTab, "id" | "parentConvId">[], linkedIds: string[] = []): Set<string> {
  const ids = new Set([chatId, ...linkedIds].filter(Boolean));
  const queue = [...ids];
  while (queue.length > 0) {
    const parent = queue.pop()!;
    for (const c of allChats) {
      if (c.parentConvId === parent && !ids.has(c.id)) {
        ids.add(c.id);
        queue.push(c.id);
      }
    }
  }
  return ids;
}

/** The terminals those chats own; the person's own (no chat) never show. */
export function terminalsForChat(terminals: HeaderTerminalItem[], managedIds: Set<string>): HeaderTerminalItem[] {
  return terminals.filter((t) => Boolean(t.convId) && managedIds.has(t.convId!));
}

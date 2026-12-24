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

/** A Duckies group's chats: its hub, every chat in it and in its sub-groups, and their
 *  spawned chats (`childrenByParent`, nested spawns included). */
export function chatIdsInFolder(
  folder: { groupHubId?: string; chats: { id: string }[]; children: unknown[] },
  childrenByParent: Map<string, { id: string }[]> = new Map(),
): Set<string> {
  const ids = new Set<string>();
  const queue: string[] = [];
  const add = (id: string) => {
    if (id && !ids.has(id)) {
      ids.add(id);
      queue.push(id);
    }
  };
  const walk = (f: typeof folder) => {
    add((f.groupHubId || "").trim());
    f.chats.forEach((c) => add(c.id));
    (f.children as (typeof folder)[]).forEach(walk);
  };
  walk(folder);
  while (queue.length > 0) (childrenByParent.get(queue.pop()!) ?? []).forEach((c) => add(c.id));
  return ids;
}

/** The name of one of a group's chats ([`chatIdsInFolder`]). */
export function chatNameInFolder(
  folder: { chats: { id: string; name?: string }[]; children: unknown[] },
  childrenByParent: Map<string, { id: string; name?: string }[]>,
  id: string,
): string {
  const inside = (f: typeof folder): string =>
    f.chats.find((c) => c.id === id)?.name || (f.children as (typeof folder)[]).map(inside).find(Boolean) || "";
  const spawned = () => [...childrenByParent.values()].flat().find((c) => c.id === id)?.name || "";
  return inside(folder) || spawned();
}

/** The terminals those chats own; the person's own (no chat) never show. */
export function terminalsForChat(terminals: HeaderTerminalItem[], managedIds: Set<string>): HeaderTerminalItem[] {
  return terminals.filter((t) => Boolean(t.convId) && managedIds.has(t.convId!));
}

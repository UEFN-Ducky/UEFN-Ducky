/** Open a plan editor tab from anywhere (Settings → Plans, etc.). */

export interface OpenPlanRequest {
  chatId: string;
  title?: string;
  /** Explicit project root; "" = app-data. Omit = active project. */
  projectRoot?: string;
  /** Also open the plan's swarm card (`/swarm`). */
  swarm?: boolean;
}

let openPlanTabFn: ((req: OpenPlanRequest) => void) | null = null;
/** Chats whose plan pane should open its swarm card once it can. */
const swarmWanted = new Set<string>();
const swarmListeners = new Set<(chatId: string) => void>();

export function registerOpenPlanTab(fn: (req: OpenPlanRequest) => void): () => void {
  openPlanTabFn = fn;
  return () => {
    if (openPlanTabFn === fn) openPlanTabFn = null;
  };
}

export function requestOpenPlanTab(req: OpenPlanRequest): void {
  const chatId = (req.chatId || "").trim();
  if (!chatId) return;
  if (req.swarm) {
    swarmWanted.add(chatId);
    for (const listener of swarmListeners) listener(chatId);
  }
  openPlanTabFn?.({ ...req, chatId });
}

/** True once per `/swarm` for *chatId*: the plan pane that takes it opens its swarm card. */
export function takeSwarmRequest(chatId: string): boolean {
  return swarmWanted.delete(chatId);
}

/** Called with the chat id each time `/swarm` asks for a chat's swarm card. */
export function onSwarmRequest(listener: (chatId: string) => void): () => void {
  swarmListeners.add(listener);
  return () => swarmListeners.delete(listener);
}

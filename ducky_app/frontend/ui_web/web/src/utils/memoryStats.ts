import { cachedChatStats } from "../hooks/chatMessagesCache";
import { mountedChatPanes } from "../hooks/chatRun/backgroundRuns";
import { panelMemoryStats, type PanelMemoryStats } from "../plugin-ui/panelMemory";

/** What the window's page holds: script heap, page elements, kept chats and, outside the
 *  script heap, what its plugin panels say they hold. */
export type MemoryStats = PanelMemoryStats & {
  /** Chromium's `performance.memory`; null where the browser has none. */
  js_heap_mb: number | null;
  dom_nodes: number;
  cached_chats: number;
  cached_chat_mb: number;
  mounted_chat_panes: number;
};

const MB = 1024 * 1024;
const mb = (bytes: number) => Math.round(bytes / MB);

export function memoryStats(): MemoryStats {
  const heap = (globalThis.performance as Performance & { memory?: { usedJSHeapSize?: number } } | undefined)?.memory
    ?.usedJSHeapSize;
  const cached = cachedChatStats();
  return {
    js_heap_mb: typeof heap === "number" ? mb(heap) : null,
    dom_nodes: typeof document === "undefined" ? 0 : document.getElementsByTagName("*").length,
    cached_chats: cached.chats,
    cached_chat_mb: mb(cached.bytes),
    mounted_chat_panes: mountedChatPanes(),
    ...panelMemoryStats(),
  };
}

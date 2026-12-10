// @vitest-environment jsdom
import { afterEach, describe, expect, it } from "vitest";

import { clearCachedChatMessages, setCachedChatMessages, type CachedChatMessagesState } from "../hooks/chatMessagesCache";
import { markChatMounted } from "../hooks/chatRun/backgroundRuns";
import type { ChatMessage } from "../types/panel";
import { memoryStats } from "./memoryStats";

function chat(text: string): CachedChatMessagesState {
  return {
    messages: [{ role: "assistant", content: text } as unknown as ChatMessage],
    streamBuffer: "",
    streamThinking: "",
    optimisticRunning: false,
    hasNewBelow: false,
    isAtBottom: true,
    activeRunId: null,
    stoppedRun: false,
  };
}

describe("memoryStats", () => {
  afterEach(() => {
    clearCachedChatMessages("a");
    clearCachedChatMessages("b");
  });

  it("counts two cached chats, their size and the mounted panes", () => {
    setCachedChatMessages("a", chat("x".repeat(300_000)));
    setCachedChatMessages("b", chat("y".repeat(300_000)));
    const release = markChatMounted("a");
    const stats = memoryStats();
    release();
    expect(stats.cached_chats).toBe(2);
    // 600k UTF-16 characters, about 1.2 MB.
    expect(stats.cached_chat_mb).toBe(1);
    expect(stats.mounted_chat_panes).toBe(1);
    expect(stats.dom_nodes).toBeGreaterThan(0);
    expect(stats.js_heap_mb === null || stats.js_heap_mb >= 0).toBe(true);
    expect(memoryStats().mounted_chat_panes).toBe(0);
  });
});
